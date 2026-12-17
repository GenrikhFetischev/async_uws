use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use tokio::sync::oneshot::Receiver;
use uwebsockets_rs::app::{Application, NativeApp};
use uwebsockets_rs::http_request::HttpRequest as SyncHttpRequest;
use uwebsockets_rs::http_response::HttpResponseStruct;
use uwebsockets_rs::listen_socket::ListenSocket;
use uwebsockets_rs::us_socket_context_options::UsSocketContextOptions;
use uwebsockets_rs::uws_loop::get_loop;
use uwebsockets_rs::websocket::WebSocketStruct;
use uwebsockets_rs::websocket_behavior::UpgradeContext;

use crate::body_reader::BodyReader;
use crate::data_storage::{DataStorage, SharedDataStorage};
use crate::http_connection::HttpConnection;
use crate::http_request::HttpRequest;
use crate::loop_bridge::{EventLoopBridge, LoopHandleStore};
use crate::send_ptr::SendPtr;
use crate::websocket::Websocket;
use crate::ws_behavior::{WebsocketBehavior, WsPerSocketUserDataStorage, WsRouteSettings};

pub type App = AppStruct<false>;
pub type AppSSL = AppStruct<true>;

pub struct AppStruct<const SSL: bool> {
    data_storage: Option<DataStorage>,
    global_data_storage: Option<SharedDataStorage>,
    loop_bridge: EventLoopBridge,
    native_app: Application<SSL>,
    ws_per_connection_user_data_storage: WsPerSocketUserDataStorage,
    shutdown_stream: Option<Receiver<()>>,
}

impl<const SSL: bool> AppStruct<SSL> {
    pub fn new(
        sockets_config: UsSocketContextOptions,
        shutdown_stream: Option<Receiver<()>>,
    ) -> Self {
        let uws_loop = get_loop();
        let loop_bridge = EventLoopBridge::from_uws_loop(uws_loop);
        let native_app = Application::<SSL>::new(sockets_config);
        AppStruct {
            data_storage: Some(Default::default()),
            global_data_storage: Default::default(),
            loop_bridge,
            native_app,
            ws_per_connection_user_data_storage: Default::default(),
            shutdown_stream,
        }
    }

    pub fn data<T>(&mut self, data: T) -> &mut Self
    where
        T: Sync + Send + Clone + 'static,
    {
        if self.global_data_storage.is_some() {
            panic!("All app.data() methods should be called before routes initialization");
        }
        self.data_storage.as_mut().unwrap().add_data(data);
        self
    }

    fn get_shared_data_storage(&mut self) -> SharedDataStorage {
        if let Some(shared_storage) = self.global_data_storage.as_ref() {
            return shared_storage.clone();
        }

        let data_storage = self.data_storage.take().unwrap();
        self.global_data_storage = Some(data_storage.into());

        self.global_data_storage.as_ref().unwrap().clone()
    }

    pub fn ws<T, W, U>(
        &mut self,
        pattern: &str,
        route_settings: WsRouteSettings,
        connection_handler: T,
        upgrade_hook: U,
    ) -> &mut Self
    where
        T: (Fn(Websocket<SSL>) -> W) + 'static + Send + Sync + Clone,
        W: Future<Output = ()> + 'static + Send,
        U: Fn(HttpRequest, HttpConnection<SSL>) + 'static + Send + Sync + Clone,
    {
        let ws_behavior = WebsocketBehavior::new(
            route_settings,
            self.loop_bridge.clone(),
            self.ws_per_connection_user_data_storage.clone(),
            connection_handler,
            upgrade_hook,
            self.get_shared_data_storage(),
        );
        self.native_app.ws(pattern, ws_behavior.native_ws_behaviour);
        self
    }

    pub fn get<T, W>(&mut self, pattern: &str, handler: T) -> &mut Self
    where
        T: (Fn(HttpConnection<SSL>, HttpRequest) -> W) + 'static + Send + Sync,
        W: Future<Output = ()> + 'static + Send,
    {
        let internal_handler = wrap_http_handler(
            handler,
            self.loop_bridge.clone(),
            self.get_shared_data_storage(),
        );
        self.native_app.get(pattern, internal_handler);
        self
    }

    pub fn post<T, W>(&mut self, pattern: &str, handler: T) -> &mut Self
    where
        T: (Fn(HttpConnection<SSL>, HttpRequest) -> W) + 'static + Send + Sync,
        W: Future<Output = ()> + 'static + Send,
    {
        let internal_handler = wrap_http_handler(
            handler,
            self.loop_bridge.clone(),
            self.get_shared_data_storage(),
        );
        self.native_app.post(pattern, internal_handler);
        self
    }

    pub fn patch<T, W>(&mut self, pattern: &str, handler: T) -> &mut Self
    where
        T: (Fn(HttpConnection<SSL>, HttpRequest) -> W) + 'static + Send + Sync,
        W: Future<Output = ()> + 'static + Send,
    {
        let internal_handler = wrap_http_handler(
            handler,
            self.loop_bridge.clone(),
            self.get_shared_data_storage(),
        );
        self.native_app.patch(pattern, internal_handler);
        self
    }

    pub fn delete<T, W>(&mut self, pattern: &str, handler: T) -> &mut Self
    where
        T: (Fn(HttpConnection<SSL>, HttpRequest) -> W) + 'static + Send + Sync,
        W: Future<Output = ()> + 'static + Send,
    {
        let internal_handler = wrap_http_handler(
            handler,
            self.loop_bridge.clone(),
            self.get_shared_data_storage(),
        );
        self.native_app.delete(pattern, internal_handler);
        self
    }

    pub fn options<T, W>(&mut self, pattern: &str, handler: T) -> &mut Self
    where
        T: (Fn(HttpConnection<SSL>, HttpRequest) -> W) + 'static + Send + Sync,
        W: Future<Output = ()> + 'static + Send,
    {
        let internal_handler = wrap_http_handler(
            handler,
            self.loop_bridge.clone(),
            self.get_shared_data_storage(),
        );
        self.native_app.options(pattern, internal_handler);
        self
    }

    pub fn put<T, W>(&mut self, pattern: &str, handler: T) -> &mut Self
    where
        T: (Fn(HttpConnection<SSL>, HttpRequest) -> W) + 'static + Send + Sync,
        W: Future<Output = ()> + 'static + Send,
    {
        let internal_handler = wrap_http_handler(
            handler,
            self.loop_bridge.clone(),
            self.get_shared_data_storage(),
        );
        self.native_app.put(pattern, internal_handler);
        self
    }

    pub fn trace<T, W>(&mut self, pattern: &str, handler: T) -> &mut Self
    where
        T: (Fn(HttpConnection<SSL>, HttpRequest) -> W) + 'static + Send + Sync,
        W: Future<Output = ()> + 'static + Send,
    {
        let internal_handler = wrap_http_handler(
            handler,
            self.loop_bridge.clone(),
            self.get_shared_data_storage(),
        );
        self.native_app.trace(pattern, internal_handler);
        self
    }

    pub fn connect<T, W>(&mut self, pattern: &str, handler: T) -> &mut Self
    where
        T: (Fn(HttpConnection<SSL>, HttpRequest) -> W) + 'static + Send + Sync,
        W: Future<Output = ()> + 'static + Send,
    {
        let internal_handler = wrap_http_handler(
            handler,
            self.loop_bridge.clone(),
            self.get_shared_data_storage(),
        );
        self.native_app.connect(pattern, internal_handler);
        self
    }

    pub fn any<T, W>(&mut self, pattern: &str, handler: T) -> &mut Self
    where
        T: (Fn(HttpConnection<SSL>, HttpRequest) -> W) + 'static + Send + Sync,
        W: Future<Output = ()> + 'static + Send,
    {
        let internal_handler = wrap_http_handler(
            handler,
            self.loop_bridge.clone(),
            self.get_shared_data_storage(),
        );
        self.native_app.any(pattern, internal_handler);
        self
    }

    pub fn run(&mut self) {
        self.native_app.run();
        self.loop_bridge.mark_closed();
        LoopHandleStore::clear::<NativeApp>();
        LoopHandleStore::clear::<HttpResponseStruct<SSL>>();
        LoopHandleStore::clear::<UpgradeContext>();
        LoopHandleStore::clear::<WebSocketStruct<SSL>>();
    }

    pub fn listen(
        &mut self,
        port: u16,
        handler: Option<impl FnOnce(ListenSocket) + Unpin + 'static>,
    ) -> &mut Self {
        if let Some(shutdown_stream) = self.shutdown_stream.take() {
            let app_token = LoopHandleStore::insert(self.native_app.get_native_app());
            let loop_bridge = self.loop_bridge.clone();
            tokio::spawn(async move {
                let _ = shutdown_stream.await;
                let _ = loop_bridge.defer(move || {
                    if let Some(app) = LoopHandleStore::remove(app_token) {
                        app.close::<SSL>();
                    }
                });
            });
        }
        self.native_app.listen(port as i32, handler);
        self
    }
}

pub(crate) fn wrap_http_handler<T, R, const SSL: bool>(
    handler: T,
    loop_bridge: EventLoopBridge,
    data_storage: SharedDataStorage,
) -> Box<dyn Fn(HttpResponseStruct<SSL>, SyncHttpRequest)>
where
    T: (Fn(HttpConnection<SSL>, HttpRequest) -> R) + 'static + Send + Sync,
    R: Future<Output = ()> + 'static + Send,
{
    let handler = Box::new(handler);
    let handler_wrapper = SendPtr {
        ptr: Box::into_raw(handler),
    };

    let handler = move |mut res: HttpResponseStruct<SSL>, mut req: SyncHttpRequest| {
        let data_storage = data_storage.clone();
        let loop_bridge = loop_bridge.clone();

        let async_http_request = HttpRequest::from(&mut req);
        let does_have_body = async_http_request.get_header("content-length").is_some();

        let body_reader = if does_have_body {
            Some(BodyReader::new(&mut res))
        } else {
            None
        };

        let is_aborted = Arc::new(AtomicBool::new(false));
        let is_aborted_to_move = is_aborted.clone();
        let res_token = LoopHandleStore::insert(res);
        LoopHandleStore::with_mut(res_token, |res| {
            res.on_aborted(move || {
                is_aborted_to_move.store(true, Ordering::Relaxed);
                LoopHandleStore::remove(res_token);
            });
        });

        tokio::spawn(async move {
            let res = HttpConnection::new(
                res_token,
                loop_bridge,
                is_aborted,
                data_storage,
                body_reader,
                None,
                None,
            );
            #[allow(clippy::redundant_locals)]
            let handler_wrapper = handler_wrapper;
            let handler = unsafe { handler_wrapper.ptr.as_ref().unwrap() };
            handler(res, async_http_request).await;
        });
    };
    Box::new(handler)
}
