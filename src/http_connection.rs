use log::debug;
use std::collections::VecDeque;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use tokio::sync::mpsc::{unbounded_channel, Receiver};
use uwebsockets_rs::http_response::HttpResponseStruct;
use uwebsockets_rs::websocket_behavior::UpgradeContext;

use crate::body_reader::{BodyChunk, BodyReader};
use crate::data_storage::SharedDataStorage;
use crate::http_request::HttpRequest;
use crate::loop_bridge::{EventLoopBridge, LoopHandleStore, LoopToken};
use crate::ws_behavior::{WsPerSocketUserData, WsPerSocketUserDataStorage};
use crate::ws_message::{PendingChunks, WsMessage};

pub struct HttpConnection<const SSL: bool> {
    pub(crate) response_token: LoopToken<HttpResponseStruct<SSL>>,
    pub(crate) loop_bridge: EventLoopBridge,
    pub(crate) body_reader: Option<BodyReader<SSL>>,
    pub is_aborted: Arc<AtomicBool>,
    data_storage: SharedDataStorage,
    per_socket_data_storage: Option<WsPerSocketUserDataStorage>,
    upgrade_ctx_token: Option<LoopToken<UpgradeContext>>,
    headers: Option<Vec<(String, String)>>,
    response_status: Option<String>,
}

impl<const SSL: bool> HttpConnection<SSL> {
    pub(crate) fn new(
        response_token: LoopToken<HttpResponseStruct<SSL>>,
        loop_bridge: EventLoopBridge,
        is_aborted: Arc<AtomicBool>,
        data_storage: SharedDataStorage,
        body_reader: Option<BodyReader<SSL>>,
        // Will be not None only for upgrade requests
        per_socket_data_storage: Option<WsPerSocketUserDataStorage>,
        // Will be not None only for upgrade requests
        upgrade_ctx_token: Option<LoopToken<UpgradeContext>>,
    ) -> Self {
        HttpConnection {
            response_token,
            is_aborted,
            loop_bridge,
            data_storage,
            per_socket_data_storage,
            upgrade_ctx_token,
            body_reader,
            headers: None,
            response_status: None,
        }
    }

    // Will be none if there is no "content-length" header presented in request
    pub async fn get_body(&mut self) -> Option<Vec<u8>> {
        if let Some(body) = self.body_reader.take() {
            body.collect().await
        } else {
            None
        }
    }

    // Will be none if there is no "content-length" header presented in request
    pub fn get_body_stream(&mut self) -> Result<Receiver<BodyChunk>, String> {
        match self.body_reader.take() {
            None => Err("Body could be read only once".to_string()),
            Some(body) => Ok(body.take_stream()),
        }
    }

    pub fn data<T: Send + Sync + Clone + 'static>(&self) -> Option<&T> {
        self.data_storage.as_ref().get_data::<T>()
    }

    pub async fn end(self, data: Option<Vec<u8>>, close_connection: bool) {
        let response_token = self.response_token;
        let upgrade_ctx_token = self.upgrade_ctx_token;
        let response_status = self.response_status;
        let headers = self.headers;

        let _ = self
            .loop_bridge
            .call(move || {
                if let Some(ctx_token) = upgrade_ctx_token {
                    LoopHandleStore::remove(ctx_token);
                }
                let Some(connection) = LoopHandleStore::remove(response_token) else {
                    debug!("[async_uws] HTTP response already ended or aborted");
                    return;
                };

                if let Some(status) = response_status.as_ref() {
                    connection.write_status(status);
                }

                if let Some(headers) = headers {
                    for (key, value) in headers.iter() {
                        connection.write_header(key, value);
                    }
                }

                if data.is_some() {
                    let response = data.as_deref();
                    connection.end(response, close_connection);
                } else {
                    connection.end_without_body(close_connection);
                }
            })
            .await;
    }

    pub fn write_status(&mut self, status: String) {
        self.response_status = Some(status);
    }

    pub fn write_header(&mut self, key: String, value: String) {
        if let Some(headers) = self.headers.as_mut() {
            headers.push((key, value))
        } else {
            self.headers = Some(vec![(key, value)])
        }
    }

    pub async fn has_responded(&self) -> bool {
        let response_token = self.response_token;
        self.loop_bridge
            .call(move || {
                LoopHandleStore::with(response_token, |response| response.has_responded())
                    .unwrap_or(true)
            })
            .await
            .unwrap_or(true)
    }

    pub fn upgrade(
        self,
        ws_key_string: String,
        ws_protocol: Option<String>,
        ws_extensions: Option<String>,
        user_data: Option<SharedDataStorage>,
    ) {
        let (sink, stream) = unbounded_channel::<WsMessage>();

        let ws_per_socket_data_storage = self.per_socket_data_storage.clone().unwrap();
        let user_data = WsPerSocketUserData {
            sink,
            id: None,
            stream: Some(stream),
            storage: ws_per_socket_data_storage.clone(),
            is_open: Arc::new(AtomicBool::new(true)),
            shared_data_storage: self.data_storage.clone(),
            custom_user_data: user_data.unwrap_or_default(),
            pending_chunks: Arc::new(Mutex::new(PendingChunks {
                chunks: VecDeque::new(),
                loop_bridge: self.loop_bridge.clone(),
            })),
            ws_token: None,
        };

        let mut user_data = Box::new(user_data);
        let user_data_id = user_data.as_mut() as *mut WsPerSocketUserData as usize;
        user_data.id = Some(user_data_id);

        {
            let mut storage = ws_per_socket_data_storage.lock().unwrap();
            storage.insert(user_data_id, user_data);
        }

        let response_token = self.response_token;
        let upgrade_ctx_token = self.upgrade_ctx_token;
        let is_aborted = self.is_aborted.clone();
        let storage_for_callback = ws_per_socket_data_storage.clone();
        let callback = move || {
            let user_data_ptr = user_data_id as *mut WsPerSocketUserData;
            let mut non_null =
                NonNull::new(user_data_ptr).expect("[async_uws] WsPerSocketUserData is null :(");
            let user_data_ref: &mut WsPerSocketUserData = unsafe { non_null.as_mut() };

            let ws_protocol: Option<&str> = ws_protocol.as_deref();
            let ws_extensions: Option<&str> = ws_extensions.as_deref();

            if is_aborted.load(Ordering::SeqCst) {
                debug!("[async_uws] Upgrade request is aborted");
                LoopHandleStore::remove(response_token);
                if let Some(ctx_token) = upgrade_ctx_token {
                    LoopHandleStore::remove(ctx_token);
                }
                let mut storage = storage_for_callback.lock().unwrap();
                storage.remove(&user_data_id);
                return;
            }

            let (Some(response), Some(ctx)) = (
                LoopHandleStore::remove(response_token),
                upgrade_ctx_token.and_then(LoopHandleStore::remove),
            ) else {
                debug!("[async_uws] Upgrade response or context already invalidated");
                let mut storage = storage_for_callback.lock().unwrap();
                storage.remove(&user_data_id);
                return;
            };

            response.upgrade(
                &ws_key_string,
                ws_protocol,
                ws_extensions,
                ctx,
                Some(user_data_ref),
            );
        };

        if self.loop_bridge.defer(callback).is_err() {
            debug!("[async_uws] Event loop closed before upgrade could be scheduled");
            let mut storage = ws_per_socket_data_storage.lock().unwrap();
            storage.remove(&user_data_id);
        }
    }

    pub fn default_upgrade(req: HttpRequest, res: HttpConnection<SSL>) {
        let ws_key = req
            .get_header("sec-websocket-key")
            .map(String::from)
            .expect("[async_uws]: There is no sec-websocket-key in req headers");
        let ws_protocol = req.get_header("sec-websocket-protocol").map(String::from);
        let ws_extensions = req.get_header("sec-websocket-extensions").map(String::from);

        res.upgrade(ws_key, ws_protocol, ws_extensions, None);
    }
}
