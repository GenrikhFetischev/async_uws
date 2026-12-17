use log::error;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};
use uwebsockets_rs::websocket::{Opcode, SendStatus as NativeSendStatus, WebSocketStruct};

use crate::data_storage::SharedDataStorage;
use crate::loop_bridge::{EventLoopBridge, LoopHandleStore, LoopToken};
use crate::ws_message::{PendingChunks, WsMessage};

pub struct Websocket<const SSL: bool> {
    pub stream: UnboundedReceiver<WsMessage>,
    ws_token: LoopToken<WebSocketStruct<SSL>>,
    loop_bridge: EventLoopBridge,
    is_open: Arc<AtomicBool>,
    global_data_storage: SharedDataStorage,
    per_connection_data_storage: SharedDataStorage,
    pending_chunks: Arc<Mutex<PendingChunks>>,
}

impl<const SSL: bool> Websocket<SSL> {
    pub(crate) fn new(
        ws_token: LoopToken<WebSocketStruct<SSL>>,
        loop_bridge: EventLoopBridge,
        from_native_stream: UnboundedReceiver<WsMessage>,
        is_open: Arc<AtomicBool>,
        global_data_storage: SharedDataStorage,
        per_connection_data_storage: SharedDataStorage,
        pending_chunks: Arc<Mutex<PendingChunks>>,
    ) -> Self {
        Websocket {
            stream: from_native_stream,
            ws_token,
            loop_bridge,
            is_open,
            global_data_storage,
            per_connection_data_storage,
            pending_chunks,
        }
    }

    /***
     * Returns sink & stream. Sink accepts (WsMessage, bool, bool) where fist bool is 'compress' param and second 'fin' (Like in 'send_with_option' method)
     ***/
    pub fn split(
        self,
    ) -> (
        UnboundedSender<(WsMessage, bool, bool)>,
        UnboundedReceiver<WsMessage>,
    ) {
        let (to_client_sink, mut to_client_stream) = unbounded_channel::<(WsMessage, bool, bool)>();

        let ws_token = self.ws_token;
        let loop_bridge = self.loop_bridge;
        let is_open = self.is_open;
        let pending_chunks = self.pending_chunks;
        tokio::spawn(async move {
            while let Some((message, compress, fin)) = to_client_stream.recv().await {
                let status = send_to_socket(
                    message.clone(),
                    compress,
                    fin,
                    ws_token,
                    loop_bridge.clone(),
                    is_open.clone(),
                    pending_chunks.clone(),
                )
                .await;

                if let Err(e) = status {
                    error!("[async_uws] Error sending message to client: {e:#?}");
                    break;
                }

                let status = status.unwrap();
                match status {
                    SendStatus::Success => {}
                    SendStatus::Backpressure => {
                        todo!("Must not be here");
                    }
                    SendStatus::Dropped | SendStatus::WsDisconnected => {
                        error!(
                        "[async_uws] Non Success status in attempt to send message to client: {status:#?}"
                    );
                        break;
                    }
                }
            }
        });

        (to_client_sink, self.stream)
    }

    pub fn data<T: Send + Sync + Clone + 'static>(&self) -> Option<&T> {
        self.global_data_storage.as_ref().get_data::<T>()
    }

    pub fn connection_data<T: Send + Sync + Clone + 'static>(&self) -> Option<&T> {
        self.per_connection_data_storage.as_ref().get_data::<T>()
    }

    pub fn is_open(&self) -> bool {
        self.is_open.load(Ordering::SeqCst)
    }

    pub async fn send(&mut self, message: WsMessage) -> Result<SendStatus, String> {
        send_to_socket(
            message,
            false,
            true,
            self.ws_token,
            self.loop_bridge.clone(),
            self.is_open.clone(),
            self.pending_chunks.clone(),
        )
        .await
    }

    pub async fn send_with_options(
        &mut self,
        message: WsMessage,
        compress: bool,
        fin: bool,
    ) -> Result<SendStatus, String> {
        let is_open = self.is_open.load(Ordering::SeqCst);
        if !is_open {
            return Err("WebSocket is closed!".to_string());
        }
        send_to_socket(
            message,
            compress,
            fin,
            self.ws_token,
            self.loop_bridge.clone(),
            self.is_open.clone(),
            self.pending_chunks.clone(),
        )
        .await
    }
}

#[derive(Debug, Eq, PartialEq, Clone)]
pub enum SendStatus {
    Backpressure,
    Success,
    Dropped,
    WsDisconnected,
}

impl From<NativeSendStatus> for SendStatus {
    fn from(value: NativeSendStatus) -> Self {
        match value {
            NativeSendStatus::Backpressure => SendStatus::Backpressure,
            NativeSendStatus::Success => SendStatus::Success,
            NativeSendStatus::Dropped => SendStatus::Dropped,
        }
    }
}

async fn send_to_socket<const SSL: bool>(
    message: WsMessage,
    compress: bool,
    fin: bool,
    ws_token: LoopToken<WebSocketStruct<SSL>>,
    loop_bridge: EventLoopBridge,
    is_open: Arc<AtomicBool>,
    pending_chunks: Arc<Mutex<PendingChunks>>,
) -> Result<SendStatus, String> {
    let result = match message {
        WsMessage::Message(msg, opcode) => {
            loop_bridge
                .call(move || {
                    if !is_open.load(Ordering::Relaxed) {
                        return SendStatus::WsDisconnected;
                    }
                    LoopHandleStore::with(ws_token, |websocket| {
                        websocket
                            .send_with_options(&msg, opcode, compress, fin)
                            .into()
                    })
                    .unwrap_or(SendStatus::WsDisconnected)
                })
                .await
        }
        WsMessage::Fragmented(msg, opcode, chunk_size) => {
            let mut chunks = split_into_chunks(msg, chunk_size, opcode.clone(), compress);
            let loop_bridge_for_chunks = loop_bridge.clone();
            loop_bridge
                .call(move || {
                    if !is_open.load(Ordering::Relaxed) {
                        return SendStatus::WsDisconnected;
                    }

                    LoopHandleStore::with(ws_token, |websocket| {
                        while let Some((chunk, opcode, compress, is_last)) = chunks.pop_front() {
                            let status = websocket.send_with_options(
                                &chunk,
                                opcode.clone(),
                                compress,
                                is_last,
                            );
                            if status == NativeSendStatus::Backpressure {
                                let mut pending_chunks = pending_chunks.lock().unwrap();
                                *pending_chunks = PendingChunks {
                                    chunks,
                                    loop_bridge: loop_bridge_for_chunks,
                                };
                                break;
                            }
                        }

                        SendStatus::Success
                    })
                    .unwrap_or(SendStatus::WsDisconnected)
                })
                .await
        }

        WsMessage::Ping(msg) => {
            loop_bridge
                .call(move || {
                    if !is_open.load(Ordering::Relaxed) {
                        return SendStatus::WsDisconnected;
                    }
                    LoopHandleStore::with(ws_token, |websocket| {
                        websocket
                            .send_with_options(&msg.unwrap_or_default(), Opcode::Ping, false, true)
                            .into()
                    })
                    .unwrap_or(SendStatus::WsDisconnected)
                })
                .await
        }
        WsMessage::Pong(msg) => {
            loop_bridge
                .call(move || {
                    if !is_open.load(Ordering::Relaxed) {
                        return SendStatus::WsDisconnected;
                    }
                    LoopHandleStore::with(ws_token, |websocket| {
                        websocket
                            .send_with_options(&msg.unwrap_or_default(), Opcode::Pong, false, true)
                            .into()
                    })
                    .unwrap_or(SendStatus::WsDisconnected)
                })
                .await
        }
        WsMessage::Close(code, reason) => {
            loop_bridge
                .call(move || {
                    if !is_open.load(Ordering::Relaxed) {
                        return SendStatus::WsDisconnected;
                    }
                    LoopHandleStore::with(ws_token, |websocket| {
                        websocket.end(code, reason.as_deref());
                        SendStatus::Success
                    })
                    .unwrap_or(SendStatus::WsDisconnected)
                })
                .await
        }
    };
    result.map_err(|err| err.to_string())
}

fn split_into_chunks(
    payload: Vec<u8>,
    chunk_size: usize,
    opcode: Opcode,
    compress: bool,
) -> VecDeque<(Vec<u8>, Opcode, bool, bool)> {
    let payload_chunks: Vec<Vec<u8>> = split_into_chunks_utf8_safely(payload, chunk_size);

    let len = payload_chunks.len();
    payload_chunks
      .into_iter()
      .enumerate()
      .map(|(index, chunk)| {
          let is_last = index == len - 1;
          let is_first = index == 0;
          let opcode = if is_first {
              opcode.clone()
          } else {
              Opcode::Continuation
          };

          (chunk, opcode, compress, is_last)
      })
      .collect()
}

pub fn split_into_chunks_utf8_safely(payload: Vec<u8>, chunk_size: usize) -> Vec<Vec<u8>> {
    let mut chunks = Vec::new();
    let mut start = 0;
    let payload_len = payload.len();

    while start < payload_len {
        let mut end = std::cmp::min(start + chunk_size, payload_len);

        while end > start && std::str::from_utf8(&payload[start..end]).is_err() {
            end -= 1;
        }

        if end == start {
            panic!("Chunk size too small to hold single UTF-8 character");
        }

        chunks.push(payload[start..end].to_vec());
        start = end;
    }

    chunks
}