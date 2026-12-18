//! Deep WebSocket session module (`WebSocketSession`, `WsSender`, `WsReceiver`,
//! `WsRouteSettings`), lazy frame segmentation, unified FIFO outbound
//! backpressure engine (`OutboundQueue`), typed [`WsError`], and the
//! `SocketTransport` seam.
//!
//! This module contains zero `unsafe` code. Loop-side per-socket state
//! (`WsLoopState`) is stored directly in `uwebsockets_rs`'s typed
//! `WebSocketStruct<SSL, WsLoopState<SSL>>` slot, and outbound/close
//! operations dispatch onto the owning Event Loop thread via
//! `EventLoopBridge` + `LoopHandleStore`.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::fmt;
use std::future::Future;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use tokio::sync::mpsc::{self, error::TrySendError};
use tokio::sync::Notify;
use uwebsockets_rs::http_request::HttpRequest as SyncHttpRequest;
use uwebsockets_rs::http_response::HttpResponseStruct;
use uwebsockets_rs::websocket::{Opcode, SendStatus as NativeSendStatus, WebSocketStruct};
use uwebsockets_rs::websocket_behavior::{
    CompressOptions, UpgradeContext, WebSocketBehavior as NativeWebSocketBehavior,
};
use uwebsockets_rs::UwsError;

use crate::data_storage::SharedDataStorage;
use crate::http_request::HttpRequest;
use crate::loop_bridge::{
    EventLoopBridge, LoopError, LoopExecutor, LoopHandleStore, LoopToken, UwsLoopAdapter,
};
use crate::ws_message::WsMessage;
use crate::ws_upgrade::WsUpgrade;

/// Default maximum outbound backpressure budget per WebSocket session (1 MiB).
pub const DEFAULT_WS_MAX_BACKPRESSURE: usize = 1024 * 1024;

/// Default bounded inbound message channel capacity per WebSocket session.
pub const DEFAULT_WS_INBOUND_CAPACITY: usize = 256;

/// Typed error for WebSocket session operations in `async_uws`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WsError {
    Dispatch(LoopError),
    /// The WebSocket connection is closed (or closed while awaiting drain).
    Closed,
    /// A single message or outbound send exceeded the configured backpressure limit.
    BackpressureLimit {
        limit: usize,
    },
    /// A fragmentation request specified `chunk_size == 0`.
    InvalidChunkSize,
    /// A text frame payload contained invalid UTF-8.
    InvalidUtf8,
    /// The message payload exceeded the maximum allowed size.
    PayloadTooLarge,
    /// The owning Event Loop has been closed or shut down.
    LoopClosed,
    /// Sending a frame on the underlying transport failed.
    SendFailed(String),
}

impl fmt::Display for WsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Dispatch(error) => error.fmt(f),
            WsError::Closed => write!(f, "WebSocket connection is closed"),
            WsError::BackpressureLimit { limit } => {
                write!(f, "WebSocket backpressure limit of {limit} bytes exceeded")
            }
            WsError::InvalidChunkSize => write!(f, "WebSocket fragment chunk_size must be > 0"),
            WsError::InvalidUtf8 => write!(f, "WebSocket text payload contains invalid UTF-8"),
            WsError::PayloadTooLarge => write!(f, "WebSocket payload is too large"),
            WsError::LoopClosed => write!(f, "event loop is closed"),
            WsError::SendFailed(reason) => write!(f, "WebSocket send failed: {reason}"),
        }
    }
}

impl std::error::Error for WsError {}

impl From<LoopError> for WsError {
    fn from(err: LoopError) -> Self {
        match err {
            LoopError::Saturated | LoopError::TimedOut => Self::Dispatch(err),
            LoopError::Closed => WsError::LoopClosed,
            LoopError::Panicked => WsError::SendFailed("event loop callback panicked".to_string()),
        }
    }
}

// ---------------------------------------------------------------------------
// OutboundFrame & Fragmenter
// ---------------------------------------------------------------------------

/// A single WebSocket frame (or fragment) ready for `OutboundQueue`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OutboundFrame {
    pub(crate) payload: bytes::Bytes,
    split: Option<(usize, bool)>,
    pub(crate) opcode: Opcode,
    pub(crate) compress: bool,
    pub(crate) fin: bool,
}

// A queued fragmented message retains one shared buffer. Only advance it
// after the transport accepts a fragment, including Backpressure.
impl OutboundFrame {
    fn fragmented(
        payload: Vec<u8>,
        opcode: Opcode,
        size: usize,
        compress: bool,
    ) -> Result<Self, WsError> {
        if size == 0 {
            return Err(WsError::InvalidChunkSize);
        }
        let text = opcode == Opcode::Text;
        if text {
            std::str::from_utf8(&payload).map_err(|_| WsError::InvalidUtf8)?;
        }
        Ok(Self {
            payload: payload.into(),
            opcode,
            compress,
            fin: true,
            split: Some((size, text)),
        })
    }

    fn next_len(&self) -> usize {
        let bytes = &self.payload;
        let Some((size, text)) = self.split else {
            return bytes.len();
        };
        let mut end = size.min(bytes.len());
        if text && end < bytes.len() {
            while end > 0 && bytes[end] & 0xc0 == 0x80 {
                end -= 1;
            }
            if end == 0 {
                end = 1;
                while end < bytes.len() && bytes[end] & 0xc0 == 0x80 {
                    end += 1;
                }
            }
        }
        end
    }

    fn advance(&mut self, len: usize) {
        bytes::Buf::advance(&mut self.payload, len);
        self.opcode = Opcode::Continuation;
    }
}

#[cfg(test)]
struct Fragmenter;
#[cfg(test)]
impl Fragmenter {
    // Collect the production cursor for tests that assert each frame.
    fn fragment(
        payload: Vec<u8>,
        opcode: Opcode,
        size: usize,
        compress: bool,
    ) -> Result<VecDeque<OutboundFrame>, WsError> {
        let mut cursor = OutboundFrame::fragmented(payload, opcode, size, compress)?;
        let mut frames = VecDeque::new();
        loop {
            let len = cursor.next_len();
            let fin = len == cursor.payload.len();
            frames.push_back(OutboundFrame {
                payload: cursor.payload.slice(..len),
                split: None,
                opcode: cursor.opcode,
                compress,
                fin,
            });
            if fin {
                return Ok(frames);
            }
            cursor.advance(len);
        }
    }
}

// ---------------------------------------------------------------------------
// SocketTransport seam
// ---------------------------------------------------------------------------

/// Seam inside `WebSocketSession` for writing frames and querying buffered
/// bytes on the owning Event Loop thread.
///
/// Satisfied by the native `uWebSockets` adapter in production and by a fake
/// adapter in unit tests.
pub(crate) trait SocketTransport {
    /// Attempts to write a single WebSocket frame to the underlying socket.
    fn send_frame(
        &mut self,
        data: &[u8],
        opcode: Opcode,
        compress: bool,
        fin: bool,
    ) -> Result<NativeSendStatus, UwsError>;

    /// Returns the number of bytes currently buffered inside the transport's
    /// internal send buffer.
    fn buffered_amount(&self) -> usize;

    /// Initiates a WebSocket close handshake with `code` and optional `reason`.
    fn end(&mut self, code: i32, reason: Option<&str>);
}

// ---------------------------------------------------------------------------
// OutboundQueue
// ---------------------------------------------------------------------------

/// Unified bounded FIFO outbound frame queue for both fragmented and
/// non-fragmented WebSocket sends.
///
/// Driven directly on the owning Event Loop thread during sends and `drain`
/// callbacks.
pub(crate) struct OutboundQueue {
    queue: VecDeque<OutboundFrame>,
    queued_bytes: usize,
    max_backpressure: usize,
    closed: bool,
    drain_notify: Arc<Notify>,
}

impl OutboundQueue {
    /// Creates an empty `OutboundQueue` with the given `max_backpressure`
    /// byte budget.
    pub(crate) fn new(max_backpressure: usize) -> Self {
        Self {
            queue: VecDeque::new(),
            queued_bytes: 0,
            max_backpressure,
            closed: false,
            drain_notify: Arc::new(Notify::new()),
        }
    }

    /// Returns the [`Notify`] handle signaled whenever buffered bytes drop
    /// below `max_backpressure` or when the session is marked closed.
    pub(crate) fn drain_notify(&self) -> Arc<Notify> {
        Arc::clone(&self.drain_notify)
    }

    /// Returns the total payload bytes currently queued in this FIFO buffer.
    #[cfg(test)]
    pub(crate) fn queued_bytes(&self) -> usize {
        self.queued_bytes
    }

    /// Returns the number of pending frames in the queue.
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.queue.len()
    }

    /// Returns `true` if there are no pending frames in the queue.
    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }

    /// Returns `true` if the queue has been marked closed.
    pub(crate) fn is_closed(&self) -> bool {
        self.closed
    }

    /// Returns the configured maximum backpressure budget in bytes.
    pub(crate) fn max_backpressure(&self) -> usize {
        self.max_backpressure
    }

    /// Rejects a single message whose total size exceeds `max_backpressure`
    /// immediately so senders never deadlock waiting for headroom that can
    /// never exist.
    #[cfg(test)]
    pub(crate) fn check_single_message_size(&self, total_bytes: usize) -> Result<(), WsError> {
        if total_bytes > self.max_backpressure {
            return Err(WsError::BackpressureLimit {
                limit: self.max_backpressure,
            });
        }
        Ok(())
    }

    /// Returns `true` if a message of `total_bytes` can be accepted right now
    /// given the transport's current `transport_buffered` byte count.
    pub(crate) fn can_accept(&self, total_bytes: usize, transport_buffered: usize) -> bool {
        if self.closed || total_bytes > self.max_backpressure {
            return false;
        }
        if self.queue.is_empty() && transport_buffered == 0 {
            return true;
        }
        self.queued_bytes
            .saturating_add(transport_buffered)
            .saturating_add(total_bytes)
            <= self.max_backpressure
    }

    /// Appends `frames` to the back of the FIFO queue (never overwriting
    /// previously queued frames) and attempts to flush via `transport`.
    pub(crate) fn enqueue_and_flush(
        &mut self,
        frames: impl IntoIterator<Item = OutboundFrame>,
        transport: &mut impl SocketTransport,
    ) -> Result<(), WsError> {
        if self.closed {
            return Err(WsError::Closed);
        }

        for frame in frames {
            self.queued_bytes = self.queued_bytes.saturating_add(frame.payload.len());
            self.queue.push_back(frame);
        }

        self.flush(transport)
    }

    /// Flushes queued frames directly onto `transport` on the Event Loop thread.
    ///
    /// Per `uWebSockets` (`WebSocket.h` `WebSocket::send`):
    /// - [`NativeSendStatus::Success`]: frame was accepted and written with no
    ///   user-space backpressure; pop it and continue flushing.
    /// - [`NativeSendStatus::Backpressure`]: frame **was** accepted and buffered
    ///   in `uWebSockets`' internal send buffer (`getBufferedAmount() > 0`);
    ///   pop it (so `drain` never duplicates it) and stop flushing immediately
    ///   until the next `drain` event.
    /// - [`NativeSendStatus::Dropped`]: frame was **not** accepted (uWS
    ///   `maxBackpressure` exceeded); leave it at the front and return
    ///   [`WsError::BackpressureLimit`].
    pub(crate) fn flush(&mut self, transport: &mut impl SocketTransport) -> Result<(), WsError> {
        if self.closed {
            return Err(WsError::Closed);
        }

        while let Some(front) = self.queue.front() {
            // Do not push additional frames into uWS while its internal send
            // buffer is still draining backpressure from an earlier frame.
            if transport.buffered_amount() > 0 {
                break;
            }

            let len = front.next_len();
            let last = len == front.payload.len();
            match transport.send_frame(
                &front.payload[..len],
                front.opcode,
                front.compress,
                last && front.fin,
            ) {
                Ok(status @ (NativeSendStatus::Success | NativeSendStatus::Backpressure)) => {
                    self.queued_bytes -= len;
                    if last {
                        self.queue.pop_front();
                    } else if let Some(frame) = self.queue.front_mut() {
                        frame.advance(len);
                    }
                    if status == NativeSendStatus::Backpressure {
                        break;
                    }
                }
                Ok(NativeSendStatus::Dropped) => {
                    return Err(WsError::BackpressureLimit {
                        limit: self.max_backpressure,
                    });
                }
                Err(err) => {
                    return Err(WsError::SendFailed(err.to_string()));
                }
            }
        }

        let total_buffered = self
            .queued_bytes
            .saturating_add(transport.buffered_amount());
        if total_buffered < self.max_backpressure
            || (self.queue.is_empty() && transport.buffered_amount() == 0)
        {
            self.drain_notify.notify_waiters();
        }

        Ok(())
    }

    /// Marks the queue closed, drops all pending frames, and wakes any
    /// awaiting async senders so they immediately observe [`WsError::Closed`].
    pub(crate) fn mark_closed(&mut self) {
        self.closed = true;
        self.queue.clear();
        self.queued_bytes = 0;
        self.drain_notify.notify_waiters();
    }
}

// ---------------------------------------------------------------------------
// WsRouteSettings
// ---------------------------------------------------------------------------

/// Configuration for a WebSocket route registered via `App::ws`.
#[derive(Debug, Clone)]
pub struct WsRouteSettings {
    pub compression: u32,
    pub max_payload_length: u32,
    pub idle_timeout: u16,
    pub max_backpressure: u32,
    pub close_on_backpressure_limit: bool,
    pub reset_idle_timeout_on_send: bool,
    pub send_pings_automatically: bool,
    pub max_lifetime: u16,
    pub inbound_channel_capacity: usize,
    pub max_inbound_bytes: usize,
    pub fragment_size: Option<usize>,
}

impl Default for WsRouteSettings {
    fn default() -> Self {
        let compressor: u32 = CompressOptions::SharedCompressor.into();
        let decompressor: u32 = CompressOptions::SharedDecompressor.into();
        WsRouteSettings {
            compression: compressor | decompressor,
            max_payload_length: 1024 * 1024,
            idle_timeout: 120,
            max_backpressure: DEFAULT_WS_MAX_BACKPRESSURE as u32,
            close_on_backpressure_limit: false,
            reset_idle_timeout_on_send: true,
            send_pings_automatically: true,
            max_lifetime: 0,
            inbound_channel_capacity: DEFAULT_WS_INBOUND_CAPACITY,
            max_inbound_bytes: 4 * 1024 * 1024,
            fragment_size: Some(64 * 1024),
        }
    }
}

// ---------------------------------------------------------------------------
// WsLoopState & NativeSocketTransport
// ---------------------------------------------------------------------------

/// Loop-thread-only per-socket state stored directly in `uwebsockets_rs`'s
/// typed `WebSocketStruct<SSL, WsLoopState<SSL>>` user-data slot.
pub(crate) struct WsLoopState<const SSL: bool> {
    reservation: Option<Arc<crate::builder::Reservation>>,
    pub(crate) inbound_tx: mpsc::Sender<WsMessage>,
    inbound_bytes: Arc<AtomicUsize>,
    inbound_limit: usize,
    pub(crate) inbound_rx: Option<mpsc::Receiver<WsMessage>>,
    pub(crate) is_open: Arc<AtomicBool>,
    pub(crate) outbound: Rc<RefCell<OutboundQueue>>,
    pub(crate) drain_notify: Arc<Notify>,
    pub(crate) shared_data_storage: SharedDataStorage,
    pub(crate) custom_user_data: SharedDataStorage,
    pub(crate) ws_token: Option<LoopToken<WebSocketStruct<SSL, WsLoopState<SSL>>>>,
}

impl<const SSL: bool> WsLoopState<SSL> {
    pub(crate) fn new(
        max_backpressure: usize,
        inbound_channel_capacity: usize,
        shared_data_storage: SharedDataStorage,
        custom_user_data: SharedDataStorage,
    ) -> Self {
        let (inbound_tx, inbound_rx) = mpsc::channel(inbound_channel_capacity.max(1));
        let queue = OutboundQueue::new(max_backpressure);
        let drain_notify = queue.drain_notify();
        Self {
            inbound_tx,
            inbound_rx: Some(inbound_rx),
            reservation: None,
            inbound_bytes: Arc::default(),
            inbound_limit: 4 * 1024 * 1024,
            is_open: Arc::new(AtomicBool::new(true)),
            outbound: Rc::new(RefCell::new(queue)),
            drain_notify,
            shared_data_storage,
            custom_user_data,
            ws_token: None,
        }
    }
}

/// Native Event Loop adapter implementing `SocketTransport` over
/// [`WebSocketStruct`].
struct NativeSocketTransport<'a, const SSL: bool>(&'a mut WebSocketStruct<SSL, WsLoopState<SSL>>);

impl<const SSL: bool> SocketTransport for NativeSocketTransport<'_, SSL> {
    fn send_frame(
        &mut self,
        data: &[u8],
        opcode: Opcode,
        compress: bool,
        fin: bool,
    ) -> Result<NativeSendStatus, UwsError> {
        self.0.send_with_options(data, opcode, compress, fin)
    }

    fn buffered_amount(&self) -> usize {
        self.0.get_buffered_amount() as usize
    }

    fn end(&mut self, code: i32, reason: Option<&str>) {
        self.0.end(code, reason);
    }
}

/// Delivers an inbound WebSocket message to the session's bounded channel.
///
/// If the channel is full (slow consumer), logs a warning and closes the
/// socket cleanly with WebSocket code `1013` ("Try Again Later").
pub(crate) fn dispatch_inbound_message(
    inbound_tx: &mpsc::Sender<WsMessage>,
    transport: &mut impl SocketTransport,
    msg: WsMessage,
) {
    match inbound_tx.try_send(msg) {
        Ok(()) => {}
        Err(TrySendError::Full(_)) => {
            tracing::warn!(
                "[async_uws] Inbound WebSocket queue full; closing slow consumer with 1013"
            );
            transport.end(1013, Some("Try Again Later"));
        }
        Err(TrySendError::Closed(_)) => {
            transport.end(1001, Some("Receiver closed"));
        }
    }
}

// ---------------------------------------------------------------------------
// WsSessionOps seam (production NativeWsSessionOps + test fakes)
// ---------------------------------------------------------------------------

/// Result of attempting to enqueue and flush frames on the Event Loop thread.
pub(crate) enum TryEnqueueResult {
    /// Frames were enqueued (and flushed as far as transport allowed).
    Sent,
    /// Outbound queue or transport is temporarily at its backpressure limit;
    /// caller should await `drain_notify` and retry with the returned frames.
    Backpressured(VecDeque<OutboundFrame>),
}

/// Seam for loop-thread WebSocket outbound and close operations.
///
/// Every method is invoked strictly on the owning Event Loop thread inside an
/// `EventLoopBridge` closure.
pub(crate) trait WsSessionOps: Send + Sync + 'static {
    fn try_enqueue_and_flush(
        &self,
        frames: VecDeque<OutboundFrame>,
        total_bytes: usize,
    ) -> Result<TryEnqueueResult, WsError>;

    fn close_socket(&self, code: i32, reason: Option<String>) -> Result<(), WsError>;
}

struct NativeWsSessionOps<const SSL: bool> {
    ws_token: LoopToken<WebSocketStruct<SSL, WsLoopState<SSL>>>,
    is_open: Arc<AtomicBool>,
}

impl<const SSL: bool> WsSessionOps for NativeWsSessionOps<SSL> {
    fn try_enqueue_and_flush(
        &self,
        frames: VecDeque<OutboundFrame>,
        total_bytes: usize,
    ) -> Result<TryEnqueueResult, WsError> {
        if !self.is_open.load(Ordering::Acquire) {
            return Err(WsError::Closed);
        }

        LoopHandleStore::with_mut(self.ws_token, |ws| {
            let Some(outbound) = ws.with_user_data(|s| Rc::clone(&s.outbound)).ok().flatten()
            else {
                return Err(WsError::Closed);
            };
            let mut transport = NativeSocketTransport(ws);
            let mut queue = outbound.borrow_mut();
            if queue.is_closed() {
                return Err(WsError::Closed);
            }
            if frames.is_empty() {
                return Ok(
                    if queue.queue.is_empty() && transport.buffered_amount() == 0 {
                        TryEnqueueResult::Sent
                    } else {
                        TryEnqueueResult::Backpressured(frames)
                    },
                );
            }
            if !queue.can_accept(total_bytes, transport.buffered_amount()) {
                return Ok(TryEnqueueResult::Backpressured(frames));
            }
            queue.enqueue_and_flush(frames, &mut transport)?;
            Ok(TryEnqueueResult::Sent)
        })
        .unwrap_or(Err(WsError::Closed))
    }

    fn close_socket(&self, code: i32, reason: Option<String>) -> Result<(), WsError> {
        if !self.is_open.load(Ordering::Acquire) {
            return Err(WsError::Closed);
        }

        // Remove the handle before `end()` so a synchronous `close` callback
        // calling `LoopHandleStore::remove` does not re-entrantly borrow the slab.
        let Some(ws) = LoopHandleStore::remove(self.ws_token) else {
            return Err(WsError::Closed);
        };
        ws.end(code, reason.as_deref());
        Ok(())
    }
}

fn build_outbound_frames(
    message: WsMessage,
    compress: bool,
    fin: bool,
) -> Result<(VecDeque<OutboundFrame>, usize), WsError> {
    match message {
        WsMessage::Message(payload, opcode) => {
            if fin && opcode == Opcode::Text && std::str::from_utf8(&payload).is_err() {
                return Err(WsError::InvalidUtf8);
            }
            let total_bytes = payload.len();
            let mut frames = VecDeque::with_capacity(1);
            frames.push_back(OutboundFrame {
                payload: payload.into(),
                split: None,
                opcode,
                compress,
                fin,
            });
            Ok((frames, total_bytes))
        }
        WsMessage::Fragmented(payload, opcode, chunk_size) => {
            let total_bytes = payload.len();
            let frames = VecDeque::from([OutboundFrame::fragmented(
                payload, opcode, chunk_size, compress,
            )?]);
            Ok((frames, total_bytes))
        }
        WsMessage::Ping(payload) => {
            let payload = payload.unwrap_or_default();
            let total_bytes = payload.len();
            let mut frames = VecDeque::with_capacity(1);
            frames.push_back(OutboundFrame {
                payload: payload.into(),
                split: None,
                opcode: Opcode::Ping,
                compress: false,
                fin: true,
            });
            Ok((frames, total_bytes))
        }
        WsMessage::Pong(payload) => {
            let payload = payload.unwrap_or_default();
            let total_bytes = payload.len();
            let mut frames = VecDeque::with_capacity(1);
            frames.push_back(OutboundFrame {
                payload: payload.into(),
                split: None,
                opcode: Opcode::Pong,
                compress: false,
                fin: true,
            });
            Ok((frames, total_bytes))
        }
        WsMessage::Close(..) => unreachable!("Close is handled before build_outbound_frames"),
    }
}

// ---------------------------------------------------------------------------
// WsSender, WsReceiver, WebSocketSession
// ---------------------------------------------------------------------------

/// Cloneable async sender half of a [`WebSocketSession`].
///
/// Dispatches directly through `EventLoopBridge` and `OutboundQueue` with
/// zero background `tokio::spawn` tasks.
pub struct WsSender<const SSL: bool, E: LoopExecutor = UwsLoopAdapter> {
    loop_bridge: EventLoopBridge<E>,
    is_open: Arc<AtomicBool>,
    drain_notify: Arc<Notify>,
    max_backpressure: usize,
    ops: Arc<dyn WsSessionOps>,
    admission: Arc<tokio::sync::Mutex<()>>,
    fragment_size: Option<usize>,
}

impl<const SSL: bool, E: LoopExecutor> Clone for WsSender<SSL, E> {
    fn clone(&self) -> Self {
        Self {
            loop_bridge: self.loop_bridge.clone(),
            is_open: Arc::clone(&self.is_open),
            drain_notify: Arc::clone(&self.drain_notify),
            max_backpressure: self.max_backpressure,
            ops: Arc::clone(&self.ops),
            admission: self.admission.clone(),
            fragment_size: self.fragment_size,
        }
    }
}

impl<const SSL: bool, E: LoopExecutor> fmt::Debug for WsSender<SSL, E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WsSender")
            .field("is_open", &self.is_open())
            .field("max_backpressure", &self.max_backpressure)
            .finish()
    }
}

impl<const SSL: bool, E: LoopExecutor> WsSender<SSL, E> {
    /// Sends a WebSocket message with default options (`compress = false`, `fin = true`).
    pub async fn send(&self, message: WsMessage) -> Result<(), WsError> {
        self.send_with_options(message, false, true).await
    }

    /// Sends a WebSocket message with explicit `compress` and `fin` flags.
    ///
    /// - Rejects single messages larger than `max_backpressure` immediately
    ///   with [`WsError::BackpressureLimit`].
    /// - Suspends cleanly on transient backpressure until `drain` frees room,
    ///   or returns [`WsError::Closed`] if the peer disconnects while waiting.
    pub async fn send_with_options(
        &self,
        message: WsMessage,
        compress: bool,
        fin: bool,
    ) -> Result<(), WsError> {
        if !self.is_open() {
            return Err(WsError::Closed);
        }

        if let WsMessage::Close(code, reason) = message {
            return self.close(code, reason.as_deref()).await;
        }

        // Reject before UTF-8 validation or any per-fragment allocation.
        let len = message.payload_len();
        if len > self.max_backpressure {
            return Err(WsError::BackpressureLimit {
                limit: self.max_backpressure,
            });
        }

        let _admission = self.admission.lock().await;
        self.send_inner(message, compress, fin, true).await
    }

    async fn send_inner(
        &self,
        message: WsMessage,
        compress: bool,
        fin: bool,
        wait: bool,
    ) -> Result<(), WsError> {
        let message = match (message, self.fragment_size) {
            (WsMessage::Message(data, opcode @ (Opcode::Text | Opcode::Binary)), Some(size))
                if fin && data.len() > size =>
            {
                WsMessage::Fragmented(data, opcode, size)
            }
            (message, _) => message,
        };
        let (frames, total_bytes) = build_outbound_frames(message, compress, fin)?;
        self.dispatch(frames, total_bytes, wait, None).await
    }

    /// Wait for both the Rust FIFO and native buffer to empty.
    pub async fn flush(&self) -> Result<(), WsError> {
        let _admission = self.admission.lock().await;
        self.dispatch(VecDeque::new(), 0, true, None).await
    }

    /// One loop round trip, without waiting for capacity.
    pub async fn try_send(&self, message: WsMessage) -> Result<(), WsError> {
        let limit = self.max_backpressure;
        let _admission = self
            .admission
            .try_lock()
            .map_err(|_| WsError::BackpressureLimit { limit })?;
        if let WsMessage::Close(code, reason) = message {
            return self.close(code, reason.as_deref()).await;
        }
        if message.payload_len() > limit {
            return Err(WsError::BackpressureLimit { limit });
        }
        self.send_inner(message, false, true, false).await
    }

    /// Stream binary chunks, preserving exclusive message order through FIN.
    pub async fn send_stream(
        &self,
        mut chunks: mpsc::Receiver<bytes::Bytes>,
    ) -> Result<(), WsError> {
        let _admission = self.admission.lock().await;
        let mut guard = StreamGuard {
            sender: self,
            incomplete: Arc::default(),
            finished: false,
        };
        loop {
            let notification = self.drain_notify.notified();
            tokio::pin!(notification);
            notification.as_mut().enable();
            if !self.is_open() {
                return Err(WsError::Closed);
            }
            let chunk = tokio::select! {
                chunk = chunks.recv() => match chunk { Some(chunk) => chunk, None => break },
                _ = notification => continue,
            };
            if chunk.is_empty() {
                continue;
            }
            if chunk.len() > self.max_backpressure {
                return Err(WsError::BackpressureLimit {
                    limit: self.max_backpressure,
                });
            }
            let opcode = if guard.incomplete.load(Ordering::Acquire) {
                Opcode::Continuation
            } else {
                Opcode::Binary
            };
            let len = chunk.len();
            let frame = OutboundFrame {
                payload: bytes::Bytes::copy_from_slice(&chunk),
                split: None,
                opcode,
                compress: false,
                fin: false,
            };
            self.dispatch(
                VecDeque::from([frame]),
                len,
                true,
                Some((&guard.incomplete, true)),
            )
            .await?;
        }
        let opcode = if guard.incomplete.load(Ordering::Acquire) {
            Opcode::Continuation
        } else {
            Opcode::Binary
        };
        let (frames, len) =
            build_outbound_frames(WsMessage::Message(Vec::new(), opcode), false, true)?;
        self.dispatch(frames, len, true, Some((&guard.incomplete, false)))
            .await?;
        guard.finished = true;
        Ok(())
    }

    async fn dispatch(
        &self,
        mut frames: VecDeque<OutboundFrame>,
        total_bytes: usize,
        wait: bool,
        stream: Option<(&Arc<AtomicBool>, bool)>,
    ) -> Result<(), WsError> {
        loop {
            if !self.is_open() {
                return Err(WsError::Closed);
            }

            // Register the waiter BEFORE checking/enqueuing on the Event Loop
            // so a concurrent `drain` or `close` notification cannot be lost.
            let notified = self.drain_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            let ops = Arc::clone(&self.ops);
            let transition = stream.map(|(flag, next)| (flag.clone(), next));
            let enqueue = move || {
                let outcome = ops.try_enqueue_and_flush(frames, total_bytes);
                if matches!(outcome, Ok(TryEnqueueResult::Sent)) {
                    if let Some((flag, next)) = transition {
                        flag.store(next, Ordering::Release);
                    }
                }
                outcome
            };
            let outcome = if wait {
                self.loop_bridge.cancellable(enqueue).await
            } else {
                self.loop_bridge.try_call(enqueue).await
            }??;

            match outcome {
                TryEnqueueResult::Sent => return Ok(()),
                TryEnqueueResult::Backpressured(returned_frames) => {
                    if !wait {
                        return Err(WsError::BackpressureLimit {
                            limit: self.max_backpressure,
                        });
                    }
                    frames = returned_frames;
                    if !self.is_open() {
                        return Err(WsError::Closed);
                    }
                    notified.await;
                }
            }
        }
    }

    /// Initiates a clean WebSocket close handshake with `code` and optional `reason`.
    pub async fn close(&self, code: i32, reason: Option<&str>) -> Result<(), WsError> {
        if !self.is_open() {
            return Err(WsError::Closed);
        }

        let reason = reason.map(str::to_owned);
        let ops = Arc::clone(&self.ops);
        self.loop_bridge
            .call(move || ops.close_socket(code, reason))
            .await?
    }

    /// Returns `true` if the WebSocket connection is currently open.
    pub fn is_open(&self) -> bool {
        self.is_open.load(Ordering::Acquire)
    }
}

struct StreamGuard<'a, const SSL: bool, E: LoopExecutor> {
    sender: &'a WsSender<SSL, E>,
    incomplete: Arc<AtomicBool>,
    finished: bool,
}
impl<const SSL: bool, E: LoopExecutor> Drop for StreamGuard<'_, SSL, E> {
    fn drop(&mut self) {
        if !self.finished {
            // Check on the loop, after any in-flight admission and before
            // subsequent messages. A cancelled waiter may never have sent data.
            let incomplete = self.incomplete.clone();
            let ops = self.sender.ops.clone();
            let _ = self.sender.loop_bridge.defer(move || {
                if incomplete.load(Ordering::Acquire) {
                    let _ = ops.close_socket(1011, None);
                }
            });
        }
    }
}

/// Async receiver half of a [`WebSocketSession`].
#[derive(Debug)]
pub struct WsReceiver {
    inbound_bytes: Option<Arc<AtomicUsize>>,
    inbound_rx: mpsc::Receiver<WsMessage>,
}

impl WsReceiver {
    /// Receives the next inbound [`WsMessage`], or `None` once the session has
    /// closed and all buffered messages have been consumed.
    pub async fn recv(&mut self) -> Option<WsMessage> {
        let message = self.inbound_rx.recv().await?;
        if let Some(bytes) = &self.inbound_bytes {
            if !message.is_close() {
                bytes.fetch_sub(message.payload_len(), Ordering::AcqRel);
            }
        }
        Some(message)
    }
}

/// Async handle to an active WebSocket session.
///
/// Combines a bounded inbound [`WsReceiver`] and a backpressure-aware
/// [`WsSender`], plus access to shared application data and per-connection
/// upgrade data.
pub struct WebSocketSession<const SSL: bool, E: LoopExecutor = UwsLoopAdapter> {
    pub(crate) sender: WsSender<SSL, E>,
    receiver: WsReceiver,
    global_data_storage: SharedDataStorage,
    per_connection_data_storage: SharedDataStorage,
}

impl<const SSL: bool, E: LoopExecutor> fmt::Debug for WebSocketSession<SSL, E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WebSocketSession")
            .field("is_open", &self.is_open())
            .finish()
    }
}

pub(crate) struct SessionInit {
    inbound_bytes: Option<Arc<AtomicUsize>>,
    fragment_size: Option<usize>,
    inbound_rx: mpsc::Receiver<WsMessage>,
    is_open: Arc<AtomicBool>,
    drain_notify: Arc<Notify>,
    max_backpressure: usize,
    global_data_storage: SharedDataStorage,
    per_connection_data_storage: SharedDataStorage,
}

impl<const SSL: bool> WebSocketSession<SSL, UwsLoopAdapter> {
    pub(crate) fn from_native(
        ws_token: LoopToken<WebSocketStruct<SSL, WsLoopState<SSL>>>,
        loop_bridge: EventLoopBridge<UwsLoopAdapter>,
        init: SessionInit,
    ) -> Self {
        let ops: Arc<dyn WsSessionOps> = Arc::new(NativeWsSessionOps {
            ws_token,
            is_open: Arc::clone(&init.is_open),
        });
        Self {
            sender: WsSender {
                loop_bridge,
                is_open: init.is_open,
                drain_notify: init.drain_notify,
                max_backpressure: init.max_backpressure,
                admission: Arc::default(),
                fragment_size: init.fragment_size,
                ops,
            },
            receiver: WsReceiver {
                inbound_rx: init.inbound_rx,
                inbound_bytes: init.inbound_bytes,
            },
            global_data_storage: init.global_data_storage,
            per_connection_data_storage: init.per_connection_data_storage,
        }
    }
}

impl<const SSL: bool, E: LoopExecutor> WebSocketSession<SSL, E> {
    #[cfg(test)]
    pub(crate) fn with_ops(
        loop_bridge: EventLoopBridge<E>,
        init: SessionInit,
        ops: Arc<dyn WsSessionOps>,
    ) -> Self {
        Self {
            sender: WsSender {
                loop_bridge,
                is_open: init.is_open,
                drain_notify: init.drain_notify,
                max_backpressure: init.max_backpressure,
                admission: Arc::default(),
                fragment_size: init.fragment_size,
                ops,
            },
            receiver: WsReceiver {
                inbound_rx: init.inbound_rx,
                inbound_bytes: init.inbound_bytes,
            },
            global_data_storage: init.global_data_storage,
            per_connection_data_storage: init.per_connection_data_storage,
        }
    }

    /// Receives the next inbound [`WsMessage`], or `None` once the session has
    /// closed and all buffered messages have been consumed.
    pub async fn recv(&mut self) -> Option<WsMessage> {
        self.receiver.recv().await
    }

    /// Sends a WebSocket message with default options (`compress = false`, `fin = true`).
    pub async fn send(&self, message: WsMessage) -> Result<(), WsError> {
        self.sender.send(message).await
    }

    /// Sends a WebSocket message with explicit `compress` and `fin` flags.
    pub async fn send_with_options(
        &self,
        message: WsMessage,
        compress: bool,
        fin: bool,
    ) -> Result<(), WsError> {
        self.sender.send_with_options(message, compress, fin).await
    }

    /// Initiates a clean WebSocket close handshake with `code` and optional `reason`.
    pub async fn close(&self, code: i32, reason: Option<&str>) -> Result<(), WsError> {
        self.sender.close(code, reason).await
    }

    /// Splits the session into a cloneable [`WsSender`] and [`WsReceiver`]
    /// without spawning any background Tokio task.
    pub fn split(self) -> (WsSender<SSL, E>, WsReceiver) {
        (self.sender, self.receiver)
    }

    /// Looks up shared application state registered via `App::data`.
    pub fn data<T: Send + Sync + 'static>(&self) -> Option<&T> {
        self.global_data_storage.as_ref().get_data::<T>()
    }

    /// Looks up per-connection state attached during `WsUpgrade::upgrade`.
    pub fn connection_data<T: Send + Sync + 'static>(&self) -> Option<&T> {
        self.per_connection_data_storage.as_ref().get_data::<T>()
    }

    /// Returns `true` if the WebSocket connection is currently open.
    pub fn is_open(&self) -> bool {
        self.sender.is_open()
    }
}

// ---------------------------------------------------------------------------
// Native WebSocketBehavior builder & Event Loop callbacks
// ---------------------------------------------------------------------------

pub(crate) fn build_ws_behavior<const SSL: bool, H, R, U>(
    settings: WsRouteSettings,
    loop_bridge: EventLoopBridge<UwsLoopAdapter>,
    handler: H,
    upgrade_hook: U,
    runtime: Option<Arc<crate::builder::Runtime>>,
    global_data_storage: SharedDataStorage,
) -> NativeWebSocketBehavior<SSL, WsLoopState<SSL>>
where
    H: (Fn(WebSocketSession<SSL>) -> R) + 'static + Send + Sync + Clone,
    U: Fn(WsUpgrade<SSL>) + 'static + Send + Sync + Clone,
    R: Future<Output = ()> + 'static + Send,
{
    let max_backpressure = settings.max_backpressure as usize;
    let inbound_limit = settings.max_inbound_bytes;
    let fragment_size = settings.fragment_size;
    let inbound_channel_capacity = settings.inbound_channel_capacity.max(1);
    let loop_bridge_upgrade = loop_bridge.clone();
    let loop_bridge_open = loop_bridge;

    NativeWebSocketBehavior {
        compression: settings.compression,
        max_payload_length: settings.max_payload_length,
        idle_timeout: settings.idle_timeout,
        max_backpressure: settings.max_backpressure,
        close_on_backpressure_limit: settings.close_on_backpressure_limit,
        reset_idle_timeout_on_send: settings.reset_idle_timeout_on_send,
        send_pings_automatically: settings.send_pings_automatically,
        max_lifetime: settings.max_lifetime,
        upgrade: Some(Box::new(
            move |res: HttpResponseStruct<SSL>,
                  mut req: SyncHttpRequest,
                  ctx: UpgradeContext<SSL, WsLoopState<SSL>>| {
                let req = HttpRequest::from(&mut req);
                let upgrade = WsUpgrade::<SSL>::from_native(
                    res,
                    req,
                    ctx,
                    global_data_storage.clone(),
                    loop_bridge_upgrade.clone(),
                    max_backpressure,
                    inbound_channel_capacity,
                );
                upgrade_hook(upgrade);
            },
        )),
        open: Some(Box::new(
            move |ws: &mut WebSocketStruct<SSL, WsLoopState<SSL>>| {
                let admission = if let Some(rt) = &runtime {
                    let Some(permit) = rt
                        .admit_ws(inbound_limit.saturating_add(max_backpressure.saturating_mul(2)))
                    else {
                        ws.end(1013, Some("Server busy"));
                        return;
                    };
                    Some(permit)
                } else {
                    None
                };
                let handler = handler.clone();
                let loop_bridge = loop_bridge_open.clone();
                let Ok(handle) = ws.handle() else {
                    return;
                };
                let ws_token = LoopHandleStore::insert(handle);

                let session_init = LoopHandleStore::with_mut(ws_token, |ws| {
                    ws.with_user_data_mut(|state| {
                        state.reservation = admission.as_ref().map(|(slot, _)| slot.clone());
                        state.ws_token = Some(ws_token);
                        state.inbound_limit = inbound_limit;
                        let inbound_rx = state.inbound_rx.take()?;
                        Some(SessionInit {
                            inbound_bytes: Some(state.inbound_bytes.clone()),
                            fragment_size,
                            inbound_rx,
                            is_open: Arc::clone(&state.is_open),
                            drain_notify: Arc::clone(&state.drain_notify),
                            max_backpressure: state.outbound.borrow().max_backpressure(),
                            global_data_storage: Arc::clone(&state.shared_data_storage),
                            per_connection_data_storage: Arc::clone(&state.custom_user_data),
                        })
                    })
                    .ok()
                    .flatten()
                    .flatten()
                })
                .flatten();

                let Some(session_init) = session_init else {
                    tracing::error!(
                        "[async_uws] Missing WsLoopState on WebSocket open; closing session"
                    );
                    if let Some(ws) = LoopHandleStore::remove(ws_token) {
                        ws.end(1011, Some("Internal Server Error"));
                    }
                    return;
                };

                let session = WebSocketSession::from_native(ws_token, loop_bridge, session_init);

                tokio::spawn(async move {
                    let _admission = admission;
                    handler(session).await;
                });
            },
        )),
        message: Some(Box::new(on_message::<SSL>)),
        ping: Some(Box::new(on_ping::<SSL>)),
        pong: Some(Box::new(on_pong::<SSL>)),
        close: Some(Box::new(on_close::<SSL>)),
        drain: Some(Box::new(on_drain::<SSL>)),
        subscription: Some(Box::new(on_subscription::<SSL>)),
    }
}

fn dispatch_native_inbound<const SSL: bool>(
    ws: &mut WebSocketStruct<SSL, WsLoopState<SSL>>,
    msg: WsMessage,
) {
    let Some((inbound_tx, bytes, limit)) = ws
        .with_user_data(|s| {
            (
                s.inbound_tx.clone(),
                s.inbound_bytes.clone(),
                s.inbound_limit,
            )
        })
        .ok()
        .flatten()
    else {
        return;
    };
    let len = msg.payload_len();
    if bytes
        .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
            n.checked_add(len).filter(|v| *v <= limit)
        })
        .is_err()
    {
        ws.end(1013, Some("Inbound byte limit"));
        return;
    }
    let mut transport = NativeSocketTransport(ws);
    dispatch_inbound_message(&inbound_tx, &mut transport, msg);
}

fn on_message<const SSL: bool>(
    ws: &mut WebSocketStruct<SSL, WsLoopState<SSL>>,
    message: &[u8],
    opcode: Opcode,
) {
    dispatch_native_inbound(ws, WsMessage::Message(message.to_vec(), opcode));
}

fn on_ping<const SSL: bool>(
    ws: &mut WebSocketStruct<SSL, WsLoopState<SSL>>,
    message: Option<&[u8]>,
) {
    dispatch_native_inbound(ws, WsMessage::Ping(message.map(Vec::from)));
}

fn on_pong<const SSL: bool>(
    ws: &mut WebSocketStruct<SSL, WsLoopState<SSL>>,
    message: Option<&[u8]>,
) {
    dispatch_native_inbound(ws, WsMessage::Pong(message.map(Vec::from)));
}

fn on_drain<const SSL: bool>(ws: &mut WebSocketStruct<SSL, WsLoopState<SSL>>) {
    let Some(outbound) = ws
        .with_user_data(|s| {
            if let Some(r) = &s.reservation {
                r.counters.drains.fetch_add(1, Ordering::Relaxed);
            }
            Rc::clone(&s.outbound)
        })
        .ok()
        .flatten()
    else {
        return;
    };
    let mut transport = NativeSocketTransport(ws);
    let result = outbound.borrow_mut().flush(&mut transport);
    if let Err(err) = result {
        tracing::debug!("[async_uws] Error flushing WebSocket outbound queue on drain: {err}");
    }
}

fn on_close<const SSL: bool>(
    ws: &mut WebSocketStruct<SSL, WsLoopState<SSL>>,
    code: i32,
    reason: Option<&str>,
) {
    let _ = ws.with_user_data_mut(|state| {
        if let Some(r) = &state.reservation {
            r.counters.closed.fetch_add(1, Ordering::Relaxed);
        }
        state.is_open.store(false, Ordering::Release);
        // Native send can synchronously close while flush owns the queue.
        // The outstanding Rc drops its buffers when that send returns.
        if let Ok(mut queue) = state.outbound.try_borrow_mut() {
            queue.mark_closed();
        } else {
            state.drain_notify.notify_waiters();
        }
        if let Some(ws_token) = state.ws_token.take() {
            let _ = LoopHandleStore::remove(ws_token);
        }
        let _ = state
            .inbound_tx
            .try_send(WsMessage::Close(code, reason.map(String::from)));
    });
}

fn on_subscription<const SSL: bool>(
    _ws: &mut WebSocketStruct<SSL, WsLoopState<SSL>>,
    _topic: &str,
    new_count: i32,
    old_count: i32,
) {
    tracing::debug!("[async_uws] WebSocket subscription changed: {old_count} -> {new_count}");
}

// ---------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::loop_bridge::TestLoopExecutor;
    use std::sync::Mutex;

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct RecordedFrame {
        payload: Vec<u8>,
        opcode: Opcode,
        compress: bool,
        fin: bool,
    }

    /// In-process fake `SocketTransport` modeling `uWebSockets` `SendStatus`
    /// semantics without any C++ sockets.
    struct FakeSocketTransport {
        sent: Vec<RecordedFrame>,
        buffered_bytes: usize,
        /// Optional scripted results for successive `send_frame` calls.
        /// When empty, defaults to `Ok(NativeSendStatus::Success)`.
        scripted: VecDeque<Result<NativeSendStatus, UwsError>>,
        ended: Option<(i32, Option<String>)>,
    }

    impl FakeSocketTransport {
        fn new() -> Self {
            Self {
                sent: Vec::new(),
                buffered_bytes: 0,
                scripted: VecDeque::new(),
                ended: None,
            }
        }

        fn with_script(
            scripted: impl IntoIterator<Item = Result<NativeSendStatus, UwsError>>,
        ) -> Self {
            Self {
                sent: Vec::new(),
                buffered_bytes: 0,
                scripted: scripted.into_iter().collect(),
                ended: None,
            }
        }

        /// Simulates uWebSockets draining its internal socket buffer completely.
        fn drain_all(&mut self) {
            self.buffered_bytes = 0;
        }

        /// Simulates uWebSockets draining `bytes` from its internal socket buffer.
        fn drain_bytes(&mut self, bytes: usize) {
            self.buffered_bytes = self.buffered_bytes.saturating_sub(bytes);
        }
    }

    impl SocketTransport for FakeSocketTransport {
        fn send_frame(
            &mut self,
            data: &[u8],
            opcode: Opcode,
            compress: bool,
            fin: bool,
        ) -> Result<NativeSendStatus, UwsError> {
            let status = self
                .scripted
                .pop_front()
                .unwrap_or(Ok(NativeSendStatus::Success));

            match &status {
                Ok(NativeSendStatus::Success) => {
                    self.sent.push(RecordedFrame {
                        payload: data.to_vec(),
                        opcode,
                        compress,
                        fin,
                    });
                }
                Ok(NativeSendStatus::Backpressure) => {
                    // Matches uWebSockets WebSocket::send: frame is accepted into
                    // uWS's internal send buffer and buffered_amount increases.
                    self.sent.push(RecordedFrame {
                        payload: data.to_vec(),
                        opcode,
                        compress,
                        fin,
                    });
                    self.buffered_bytes = self.buffered_bytes.saturating_add(data.len().max(1));
                }
                Ok(NativeSendStatus::Dropped) | Err(_) => {
                    // Frame was not accepted by uWS.
                }
            }

            status
        }

        fn buffered_amount(&self) -> usize {
            self.buffered_bytes
        }

        fn end(&mut self, code: i32, reason: Option<&str>) {
            self.ended = Some((code, reason.map(str::to_string)));
        }
    }

    // ---- WsError tests ----

    #[test]
    fn ws_error_from_loop_error_and_display() {
        assert_eq!(WsError::from(LoopError::Closed), WsError::LoopClosed);
        assert!(matches!(
            WsError::from(LoopError::Panicked),
            WsError::SendFailed(_)
        ));
        assert!(WsError::BackpressureLimit { limit: 1024 }
            .to_string()
            .contains("1024"));
        assert!(!WsError::Closed.to_string().is_empty());
        assert!(!WsError::InvalidChunkSize.to_string().is_empty());
        assert!(!WsError::InvalidUtf8.to_string().is_empty());
        assert!(!WsError::PayloadTooLarge.to_string().is_empty());
        assert!(!WsError::LoopClosed.to_string().is_empty());
    }

    // ---- Fragmenter tests ----

    #[test]
    fn lazy_cursor_preserves_arbitrary_utf8() {
        use proptest::prelude::*;
        proptest!(|(s in ".{0,120}", size in 1usize..32)| {
            let mut cursor = OutboundFrame::fragmented(s.as_bytes().to_vec(), Opcode::Text, size, false).unwrap();
            let mut actual = Vec::new();
            while !cursor.payload.is_empty() {
                let len = cursor.next_len();
                prop_assert!(len > 0 && len <= size.max(4));
                prop_assert!(std::str::from_utf8(&cursor.payload[..len]).is_ok());
                actual.extend_from_slice(&cursor.payload[..len]);
                cursor.advance(len);
            }
            prop_assert_eq!(actual, s.as_bytes());
        });
    }

    #[test]
    fn fragmenter_rejects_zero_chunk_size() {
        assert_eq!(
            Fragmenter::fragment(b"hello".to_vec(), Opcode::Text, 0, false),
            Err(WsError::InvalidChunkSize)
        );
        assert_eq!(
            Fragmenter::fragment(vec![], Opcode::Binary, 0, false),
            Err(WsError::InvalidChunkSize)
        );
    }

    #[test]
    fn fragmenter_empty_payload_produces_single_fin_frame() {
        let frames = Fragmenter::fragment(vec![], Opcode::Text, 4, true).unwrap();
        assert_eq!(frames.len(), 1);
        assert_eq!(
            frames[0],
            OutboundFrame {
                payload: (vec![]).into(),
                split: None,
                opcode: Opcode::Text,
                compress: true,
                fin: true,
            }
        );

        let bin_frames = Fragmenter::fragment(vec![], Opcode::Binary, 4, false).unwrap();
        assert_eq!(bin_frames.len(), 1);
        assert_eq!(bin_frames[0].opcode, Opcode::Binary);
        assert!(bin_frames[0].fin);
    }

    #[test]
    fn fragmenter_ascii_text_opcodes_and_fin_flags() {
        let frames = Fragmenter::fragment(b"abcdefgh".to_vec(), Opcode::Text, 3, false).unwrap();
        assert_eq!(frames.len(), 3);

        assert_eq!(frames[0].payload.as_ref(), b"abc");
        assert_eq!(frames[0].opcode, Opcode::Text);
        assert!(!frames[0].fin);

        assert_eq!(frames[1].payload.as_ref(), b"def");
        assert_eq!(frames[1].opcode, Opcode::Continuation);
        assert!(!frames[1].fin);

        assert_eq!(frames[2].payload.as_ref(), b"gh");
        assert_eq!(frames[2].opcode, Opcode::Continuation);
        assert!(frames[2].fin);
    }

    #[test]
    fn fragmenter_multibyte_utf8_emoji_and_cjk_all_edge_chunk_sizes() {
        // Mix of 1-byte ASCII, 2-byte Latin, 3-byte CJK, and 4-byte emoji.
        let text = "aé中🚀b日本語🎉!";
        for chunk_size in [1usize, 2, 3, 4, 7] {
            let frames =
                Fragmenter::fragment(text.as_bytes().to_vec(), Opcode::Text, chunk_size, true)
                    .unwrap();
            assert!(!frames.is_empty());

            let mut reassembled = Vec::new();
            for (i, frame) in frames.iter().enumerate() {
                // Every individual fragment must be valid UTF-8 (never split mid-codepoint).
                assert!(
                    std::str::from_utf8(&frame.payload).is_ok(),
                    "chunk {i} with chunk_size={chunk_size} was not valid UTF-8"
                );
                assert!(!frame.payload.is_empty());
                assert!(frame.compress);

                if i == 0 {
                    assert_eq!(frame.opcode, Opcode::Text);
                } else {
                    assert_eq!(frame.opcode, Opcode::Continuation);
                }
                assert_eq!(frame.fin, i + 1 == frames.len());
                reassembled.extend_from_slice(&frame.payload);
            }

            assert_eq!(
                std::str::from_utf8(&reassembled).unwrap(),
                text,
                "reassembled text mismatch for chunk_size={chunk_size}"
            );
        }
    }

    #[test]
    fn fragmenter_rejects_invalid_utf8_for_text() {
        let invalid = vec![0x66, 0x6F, 0x80, 0xFF];
        assert_eq!(
            Fragmenter::fragment(invalid, Opcode::Text, 2, false),
            Err(WsError::InvalidUtf8)
        );
    }

    #[test]
    fn fragmenter_binary_accepts_arbitrary_non_utf8_bytes() {
        let raw = vec![0xFF, 0x80, 0x00, 0xFE, 0xC0, 0xAF, 0x7F, 0xED, 0xA0, 0x80];
        for chunk_size in [1usize, 2, 3, 4, 7, 64] {
            let frames =
                Fragmenter::fragment(raw.clone(), Opcode::Binary, chunk_size, false).unwrap();

            let mut reassembled = Vec::new();
            for (i, frame) in frames.iter().enumerate() {
                assert!(frame.payload.len() <= chunk_size);
                if i == 0 {
                    assert_eq!(frame.opcode, Opcode::Binary);
                } else {
                    assert_eq!(frame.opcode, Opcode::Continuation);
                }
                assert_eq!(frame.fin, i + 1 == frames.len());
                reassembled.extend_from_slice(&frame.payload);
            }
            assert_eq!(reassembled, raw);
        }
    }

    // ---- OutboundQueue tests ----

    #[test]
    fn outbound_queue_immediate_flush_and_transport_end() {
        let mut queue = OutboundQueue::new(DEFAULT_WS_MAX_BACKPRESSURE);
        let mut transport = FakeSocketTransport::new();

        let frames = Fragmenter::fragment(b"hello world".to_vec(), Opcode::Text, 5, false).unwrap();
        queue.enqueue_and_flush(frames, &mut transport).unwrap();

        assert!(queue.is_empty());
        assert_eq!(queue.queued_bytes(), 0);
        assert_eq!(queue.max_backpressure(), DEFAULT_WS_MAX_BACKPRESSURE);
        assert_eq!(transport.sent.len(), 3);
        assert_eq!(transport.sent[0].payload, b"hello");
        assert_eq!(transport.sent[1].payload, b" worl");
        assert_eq!(transport.sent[2].payload, b"d");

        transport.end(1000, Some("normal closure"));
        assert_eq!(transport.ended, Some((1000, Some("normal closure".into()))));
    }

    #[test]
    fn outbound_queue_multi_frame_backpressure_preserves_fifo_without_duplicates_or_loss() {
        let mut queue = OutboundQueue::new(1024);
        let mut transport = FakeSocketTransport::with_script([
            // First message's 1st chunk triggers backpressure.
            Ok(NativeSendStatus::Backpressure),
            // On 1st drain: 2nd chunk succeeds, 3rd chunk triggers backpressure.
            Ok(NativeSendStatus::Success),
            Ok(NativeSendStatus::Backpressure),
            // On 2nd drain: remaining chunks from 2nd message succeed.
            Ok(NativeSendStatus::Success),
            Ok(NativeSendStatus::Success),
        ]);

        let msg1 = Fragmenter::fragment(b"aaabbbccc".to_vec(), Opcode::Text, 3, false).unwrap();
        queue.enqueue_and_flush(msg1, &mut transport).unwrap();

        // Only chunk 1 was handed to transport (which buffered it); chunks 2 & 3 remain queued.
        assert_eq!(transport.sent.len(), 1);
        assert_eq!(transport.sent[0].payload, b"aaa");
        assert_eq!(queue.len(), 2);
        assert_eq!(queue.queued_bytes(), 6);

        // Enqueue a second message while backpressured: MUST append, never overwrite!
        let msg2 = Fragmenter::fragment(b"dddeee".to_vec(), Opcode::Binary, 3, false).unwrap();
        queue.enqueue_and_flush(msg2, &mut transport).unwrap();

        // Still paused while transport has buffered bytes; all 4 remaining chunks are queued.
        assert_eq!(transport.sent.len(), 1);
        assert_eq!(queue.len(), 4);
        assert_eq!(queue.queued_bytes(), 12);

        // First drain: sends "bbb" (Success) and "ccc" (Backpressure), leaving "ddd", "eee".
        transport.drain_all();
        queue.flush(&mut transport).unwrap();

        assert_eq!(transport.sent.len(), 3);
        assert_eq!(queue.len(), 2);
        assert_eq!(queue.queued_bytes(), 6);

        // Second drain: sends "ddd" and "eee", emptying the queue.
        transport.drain_all();
        queue.flush(&mut transport).unwrap();

        assert!(queue.is_empty());
        assert_eq!(queue.queued_bytes(), 0);

        // Verify exact FIFO order, zero duplicates, zero lost chunks.
        let payloads: Vec<&[u8]> = transport
            .sent
            .iter()
            .map(|f| f.payload.as_slice())
            .collect();
        assert_eq!(
            payloads,
            vec![
                b"aaa".as_slice(),
                b"bbb".as_slice(),
                b"ccc".as_slice(),
                b"ddd".as_slice(),
                b"eee".as_slice(),
            ]
        );
        assert_eq!(transport.sent[0].opcode, Opcode::Text);
        assert!(!transport.sent[0].fin);
        assert_eq!(transport.sent[1].opcode, Opcode::Continuation);
        assert!(!transport.sent[1].fin);
        assert_eq!(transport.sent[2].opcode, Opcode::Continuation);
        assert!(transport.sent[2].fin);
        assert_eq!(transport.sent[3].opcode, Opcode::Binary);
        assert!(!transport.sent[3].fin);
        assert_eq!(transport.sent[4].opcode, Opcode::Continuation);
        assert!(transport.sent[4].fin);
    }

    #[test]
    fn outbound_queue_non_fragmented_backpressure_queues_subsequent_frames_cleanly() {
        let mut queue = OutboundQueue::new(1024);
        let mut transport = FakeSocketTransport::with_script([
            Ok(NativeSendStatus::Backpressure),
            Ok(NativeSendStatus::Success),
            Ok(NativeSendStatus::Success),
        ]);

        let f1 = OutboundFrame {
            payload: (b"first".to_vec()).into(),
            split: None,
            opcode: Opcode::Text,
            compress: false,
            fin: true,
        };
        let f2 = OutboundFrame {
            payload: (b"second".to_vec()).into(),
            split: None,
            opcode: Opcode::Text,
            compress: false,
            fin: true,
        };
        let f3 = OutboundFrame {
            payload: (b"third".to_vec()).into(),
            split: None,
            opcode: Opcode::Binary,
            compress: false,
            fin: true,
        };

        queue.enqueue_and_flush([f1], &mut transport).unwrap();
        assert_eq!(transport.sent.len(), 1);
        assert!(queue.is_empty());
        assert!(transport.buffered_amount() > 0);

        // Subsequent non-fragmented frames arrive while transport is backpressured.
        queue.enqueue_and_flush([f2], &mut transport).unwrap();
        queue.enqueue_and_flush([f3], &mut transport).unwrap();
        assert_eq!(transport.sent.len(), 1);
        assert_eq!(queue.len(), 2);

        // Drain flushes f2 and f3 in exact order.
        transport.drain_all();
        queue.flush(&mut transport).unwrap();

        assert!(queue.is_empty());
        let payloads: Vec<&[u8]> = transport
            .sent
            .iter()
            .map(|f| f.payload.as_slice())
            .collect();
        assert_eq!(
            payloads,
            vec![
                b"first".as_slice(),
                b"second".as_slice(),
                b"third".as_slice()
            ]
        );
    }

    #[test]
    fn outbound_queue_rejects_oversized_single_message_immediately() {
        let queue = OutboundQueue::new(64);
        assert_eq!(queue.check_single_message_size(64), Ok(()));
        assert_eq!(
            queue.check_single_message_size(65),
            Err(WsError::BackpressureLimit { limit: 64 })
        );
        assert!(!queue.can_accept(65, 0));
    }

    #[test]
    fn outbound_queue_handles_dropped_and_transport_error() {
        let mut queue = OutboundQueue::new(128);
        let mut transport = FakeSocketTransport::with_script([
            Ok(NativeSendStatus::Dropped),
            Err(UwsError::UnknownSendStatus(42)),
        ]);

        let frame = OutboundFrame {
            payload: (b"hello".to_vec()).into(),
            split: None,
            opcode: Opcode::Text,
            compress: false,
            fin: true,
        };

        // Dropped frame must NOT be popped and returns BackpressureLimit.
        let err = queue
            .enqueue_and_flush([frame], &mut transport)
            .unwrap_err();
        assert_eq!(err, WsError::BackpressureLimit { limit: 128 });
        assert_eq!(queue.len(), 1);
        assert!(transport.sent.is_empty());

        // Transport error leaves frame in queue and returns SendFailed.
        let err = queue.flush(&mut transport).unwrap_err();
        assert!(matches!(err, WsError::SendFailed(_)));
        assert_eq!(queue.len(), 1);
    }

    #[tokio::test]
    async fn outbound_queue_async_waiter_wakes_on_drain() {
        let shared = Arc::new(Mutex::new((
            OutboundQueue::new(10),
            FakeSocketTransport::with_script([
                Ok(NativeSendStatus::Backpressure),
                Ok(NativeSendStatus::Success),
            ]),
        )));

        // Fill up to the 10-byte limit with a backpressured frame.
        {
            let mut guard = shared.lock().unwrap();
            let (queue, transport) = &mut *guard;
            let f1 = OutboundFrame {
                payload: (vec![b'x'; 10]).into(),
                split: None,
                opcode: Opcode::Binary,
                compress: false,
                fin: true,
            };
            queue.enqueue_and_flush([f1], transport).unwrap();
            assert!(!queue.can_accept(5, transport.buffered_amount()));
        }

        // Spawn an async sender that waits on `drain_notify` until headroom opens.
        let sender_shared = Arc::clone(&shared);
        let sender = tokio::spawn(async move {
            loop {
                let notify = {
                    let mut guard = sender_shared.lock().unwrap();
                    let (queue, transport) = &mut *guard;
                    if queue.is_closed() {
                        return Err(WsError::Closed);
                    }
                    if queue.can_accept(5, transport.buffered_amount()) {
                        let f2 = OutboundFrame {
                            payload: (vec![b'y'; 5]).into(),
                            split: None,
                            opcode: Opcode::Binary,
                            compress: false,
                            fin: true,
                        };
                        return queue.enqueue_and_flush([f2], transport);
                    }
                    queue.drain_notify()
                };
                notify.notified().await;
            }
        });

        // Give the waiter a chance to suspend on `notified().await`.
        tokio::task::yield_now().await;
        assert!(!sender.is_finished());

        // Simulate partial drain (not enough for 5 bytes yet? 6 drained -> 4 left, 4+5=9 <= 10!).
        // Actually drain all to trigger flush & notify.
        {
            let mut guard = shared.lock().unwrap();
            let (queue, transport) = &mut *guard;
            transport.drain_bytes(10);
            queue.flush(transport).unwrap();
        }

        let result = sender.await.unwrap();
        assert_eq!(result, Ok(()));

        let guard = shared.lock().unwrap();
        assert_eq!(guard.1.sent.len(), 2);
        assert_eq!(guard.1.sent[0].payload, vec![b'x'; 10]);
        assert_eq!(guard.1.sent[1].payload, vec![b'y'; 5]);
    }

    #[tokio::test]
    async fn outbound_queue_async_waiter_wakes_with_closed_on_mark_closed() {
        let shared = Arc::new(Mutex::new((
            OutboundQueue::new(10),
            FakeSocketTransport::with_script([Ok(NativeSendStatus::Backpressure)]),
        )));

        {
            let mut guard = shared.lock().unwrap();
            let (queue, transport) = &mut *guard;
            let f1 = OutboundFrame {
                payload: (vec![b'a'; 10]).into(),
                split: None,
                opcode: Opcode::Binary,
                compress: false,
                fin: true,
            };
            queue.enqueue_and_flush([f1], transport).unwrap();
            assert!(!queue.can_accept(4, transport.buffered_amount()));
        }

        let sender_shared = Arc::clone(&shared);
        let sender = tokio::spawn(async move {
            loop {
                let notify = {
                    let mut guard = sender_shared.lock().unwrap();
                    let (queue, transport) = &mut *guard;
                    if queue.is_closed() {
                        return Err(WsError::Closed);
                    }
                    if queue.can_accept(4, transport.buffered_amount()) {
                        let f2 = OutboundFrame {
                            payload: (vec![b'b'; 4]).into(),
                            split: None,
                            opcode: Opcode::Binary,
                            compress: false,
                            fin: true,
                        };
                        return queue.enqueue_and_flush([f2], transport);
                    }
                    queue.drain_notify()
                };
                notify.notified().await;
            }
        });

        tokio::task::yield_now().await;
        assert!(!sender.is_finished());

        {
            let mut guard = shared.lock().unwrap();
            guard.0.mark_closed();
        }

        let result = sender.await.unwrap();
        assert_eq!(result, Err(WsError::Closed));

        // Subsequent operations also return Closed.
        let mut guard = shared.lock().unwrap();
        let (queue, transport) = &mut *guard;
        assert!(queue.is_closed());
        assert_eq!(queue.flush(transport), Err(WsError::Closed));
    }

    // ---- WebSocketSession, WsSender, WsReceiver & 1013 inbound policy tests ----

    struct FakeWsSessionOps {
        state: Arc<Mutex<(OutboundQueue, FakeSocketTransport)>>,
        is_open: Arc<AtomicBool>,
    }

    impl WsSessionOps for FakeWsSessionOps {
        fn try_enqueue_and_flush(
            &self,
            frames: VecDeque<OutboundFrame>,
            total_bytes: usize,
        ) -> Result<TryEnqueueResult, WsError> {
            if !self.is_open.load(Ordering::Acquire) {
                return Err(WsError::Closed);
            }
            let mut guard = self.state.lock().unwrap();
            let (queue, transport) = &mut *guard;
            if queue.is_closed() {
                return Err(WsError::Closed);
            }
            if frames.is_empty() {
                return Ok(
                    if queue.queue.is_empty() && transport.buffered_amount() == 0 {
                        TryEnqueueResult::Sent
                    } else {
                        TryEnqueueResult::Backpressured(frames)
                    },
                );
            }
            if !queue.can_accept(total_bytes, transport.buffered_amount()) {
                return Ok(TryEnqueueResult::Backpressured(frames));
            }
            queue.enqueue_and_flush(frames, transport)?;
            Ok(TryEnqueueResult::Sent)
        }

        fn close_socket(&self, code: i32, reason: Option<String>) -> Result<(), WsError> {
            if !self.is_open.load(Ordering::Acquire) {
                return Err(WsError::Closed);
            }
            let mut guard = self.state.lock().unwrap();
            let (queue, transport) = &mut *guard;
            transport.end(code, reason.as_deref());
            self.is_open.store(false, Ordering::Release);
            queue.mark_closed();
            Ok(())
        }
    }

    struct SessionTestFixture {
        session: WebSocketSession<false, TestLoopExecutor>,
        inbound_tx: mpsc::Sender<WsMessage>,
        is_open: Arc<AtomicBool>,
        state: Arc<Mutex<(OutboundQueue, FakeSocketTransport)>>,
    }

    fn make_session_fixture(
        executor: Arc<TestLoopExecutor>,
        max_backpressure: usize,
        inbound_capacity: usize,
        transport: FakeSocketTransport,
    ) -> SessionTestFixture {
        use crate::data_storage::DataStorage;

        let queue = OutboundQueue::new(max_backpressure);
        let drain_notify = queue.drain_notify();
        let is_open = Arc::new(AtomicBool::new(true));
        let state = Arc::new(Mutex::new((queue, transport)));
        let (inbound_tx, inbound_rx) = mpsc::channel(inbound_capacity);

        let ops: Arc<dyn WsSessionOps> = Arc::new(FakeWsSessionOps {
            state: Arc::clone(&state),
            is_open: Arc::clone(&is_open),
        });

        let mut global = DataStorage::new();
        global.add_data("global-cfg".to_string());
        let mut conn = DataStorage::new();
        conn.add_data(42u32);

        let session = WebSocketSession::with_ops(
            EventLoopBridge::from_arc(executor),
            SessionInit {
                inbound_bytes: None,
                fragment_size: None,
                inbound_rx,
                is_open: Arc::clone(&is_open),
                drain_notify,
                max_backpressure,
                global_data_storage: global.into(),
                per_connection_data_storage: conn.into(),
            },
            ops,
        );

        SessionTestFixture {
            session,
            inbound_tx,
            is_open,
            state,
        }
    }

    #[tokio::test]
    async fn web_socket_session_send_recv_data_and_zero_spawn_split() {
        let executor = Arc::new(TestLoopExecutor::eager());
        let mut fixture =
            make_session_fixture(Arc::clone(&executor), 1024, 8, FakeSocketTransport::new());

        assert!(fixture.session.is_open());
        assert_eq!(
            fixture.session.data::<String>().map(String::as_str),
            Some("global-cfg")
        );
        assert_eq!(fixture.session.connection_data::<u32>().copied(), Some(42));

        // Send directly on WebSocketSession before splitting.
        fixture.session.send("hello".into()).await.unwrap();
        fixture
            .session
            .send_with_options(WsMessage::Ping(Some(b"p".to_vec())), false, true)
            .await
            .unwrap();

        // Deliver an inbound message and receive it on WebSocketSession.
        fixture.inbound_tx.try_send("from-peer".into()).unwrap();
        assert_eq!(fixture.session.recv().await, Some("from-peer".into()));

        // Zero-spawn split into cloneable WsSender + WsReceiver.
        let (sender, mut receiver) = fixture.session.split();
        let sender_clone = sender.clone();

        sender
            .send(WsMessage::new_fragmented(
                b"abcdef".to_vec(),
                Opcode::Binary,
                3,
            ))
            .await
            .unwrap();
        sender_clone.send(WsMessage::Pong(None)).await.unwrap();

        fixture
            .inbound_tx
            .try_send(WsMessage::Message(vec![1, 2, 3], Opcode::Binary))
            .unwrap();
        assert_eq!(
            receiver.recv().await,
            Some(WsMessage::Message(vec![1, 2, 3], Opcode::Binary))
        );

        // Close via WsSender.
        sender.close(1000, Some("normal")).await.unwrap();
        assert!(!sender.is_open());
        assert_eq!(
            sender_clone.send("after-close".into()).await,
            Err(WsError::Closed)
        );

        let guard = fixture.state.lock().unwrap();
        let payloads: Vec<(&[u8], Opcode, bool)> = guard
            .1
            .sent
            .iter()
            .map(|f| (f.payload.as_slice(), f.opcode, f.fin))
            .collect();
        assert_eq!(
            payloads,
            vec![
                (b"hello".as_slice(), Opcode::Text, true),
                (b"p".as_slice(), Opcode::Ping, true),
                (b"abc".as_slice(), Opcode::Binary, false),
                (b"def".as_slice(), Opcode::Continuation, true),
                (b"".as_slice(), Opcode::Pong, true),
            ]
        );
        assert_eq!(guard.1.ended, Some((1000, Some("normal".to_string()))));
    }

    #[tokio::test]
    async fn ws_sender_suspends_on_backpressure_and_wakes_on_drain() {
        let executor = Arc::new(TestLoopExecutor::eager());
        let transport = FakeSocketTransport::with_script([
            Ok(NativeSendStatus::Backpressure),
            Ok(NativeSendStatus::Success),
        ]);
        let fixture = make_session_fixture(Arc::clone(&executor), 10, 8, transport);
        let (sender, _receiver) = fixture.session.split();

        // First 10-byte message hits Backpressure and fills the 10-byte budget.
        sender.send(vec![b'a'; 10].into()).await.unwrap();

        // Second 5-byte message must suspend until `drain` frees room.
        let sender_task = {
            let sender = sender.clone();
            tokio::spawn(async move { sender.send(vec![b'b'; 5].into()).await })
        };

        tokio::task::yield_now().await;
        assert!(!sender_task.is_finished());

        // Simulate Event Loop `drain` event.
        {
            let mut guard = fixture.state.lock().unwrap();
            let (queue, transport) = &mut *guard;
            transport.drain_all();
            queue.flush(transport).unwrap();
        }

        assert_eq!(sender_task.await.unwrap(), Ok(()));

        let guard = fixture.state.lock().unwrap();
        assert_eq!(guard.1.sent.len(), 2);
        assert_eq!(guard.1.sent[0].payload, vec![b'a'; 10]);
        assert_eq!(guard.1.sent[1].payload, vec![b'b'; 5]);
    }

    #[tokio::test]
    async fn ws_sender_wakes_with_closed_when_socket_closes_while_waiting() {
        let executor = Arc::new(TestLoopExecutor::eager());
        let transport = FakeSocketTransport::with_script([Ok(NativeSendStatus::Backpressure)]);
        let fixture = make_session_fixture(Arc::clone(&executor), 10, 8, transport);
        let (sender, _receiver) = fixture.session.split();

        // Fill the 10-byte backpressure budget.
        sender.send(vec![b'x'; 10].into()).await.unwrap();

        let sender_task = {
            let sender = sender.clone();
            tokio::spawn(async move { sender.send(vec![b'y'; 4].into()).await })
        };

        tokio::task::yield_now().await;
        assert!(!sender_task.is_finished());

        // Simulate peer disconnect (`on_close`).
        fixture.is_open.store(false, Ordering::Release);
        {
            let mut guard = fixture.state.lock().unwrap();
            guard.0.mark_closed();
        }

        assert_eq!(sender_task.await.unwrap(), Err(WsError::Closed));
    }

    #[tokio::test]
    async fn cancel_queued_stream_before_admission_does_not_close() {
        let executor = Arc::new(TestLoopExecutor::queued());
        let fixture = make_session_fixture(executor.clone(), 16, 8, FakeSocketTransport::new());
        let (sender, _) = fixture.session.split();
        let (tx, rx) = mpsc::channel(1);
        tx.send(bytes::Bytes::from_static(b"queued")).await.unwrap();
        let mut future = Box::pin(sender.send_stream(rx));
        assert!(futures_util::poll!(&mut future).is_pending());
        assert_eq!(executor.pending_count(), 1);
        drop(future);
        executor.run_all();
        assert!(sender.is_open());
        let state = fixture.state.lock().unwrap();
        assert!(state.1.sent.is_empty());
        assert_eq!(state.1.ended, None);
    }

    #[tokio::test]
    async fn ws_sender_rejects_oversized_single_message_immediately() {
        let executor = Arc::new(TestLoopExecutor::eager());
        let fixture =
            make_session_fixture(Arc::clone(&executor), 16, 8, FakeSocketTransport::new());
        let (sender, _receiver) = fixture.session.split();

        // A zero fragment size would fail in the fragmenter if admission ran too late.
        assert_eq!(
            sender
                .send(WsMessage::Fragmented(vec![0; 17], Opcode::Binary, 0))
                .await,
            Err(WsError::BackpressureLimit { limit: 16 })
        );
        let err = sender.send(vec![b'z'; 17].into()).await.unwrap_err();
        assert_eq!(err, WsError::BackpressureLimit { limit: 16 });
        assert!(fixture.state.lock().unwrap().1.sent.is_empty());
    }

    #[tokio::test]
    async fn bounded_inbound_channel_closes_slow_consumer_with_1013() {
        let (inbound_tx, inbound_rx) = mpsc::channel::<WsMessage>(2);
        let mut transport = FakeSocketTransport::new();

        // Fill the bounded inbound channel to capacity (2).
        dispatch_inbound_message(&inbound_tx, &mut transport, "msg-1".into());
        dispatch_inbound_message(&inbound_tx, &mut transport, "msg-2".into());
        assert_eq!(transport.ended, None);

        // Third message overflows the slow consumer -> must close with 1013.
        dispatch_inbound_message(&inbound_tx, &mut transport, "msg-3".into());
        assert_eq!(
            transport.ended,
            Some((1013, Some("Try Again Later".to_string())))
        );

        // Already-buffered messages remain intact in FIFO order.
        let mut receiver = WsReceiver {
            inbound_rx,
            inbound_bytes: None,
        };
        assert_eq!(receiver.recv().await, Some("msg-1".into()));
        assert_eq!(receiver.recv().await, Some("msg-2".into()));
        drop(inbound_tx);
        assert_eq!(receiver.recv().await, None);
    }
}
