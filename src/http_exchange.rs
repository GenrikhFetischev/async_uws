#![forbid(unsafe_code)]

//! Single-owner HTTP request/response lifecycle (`HttpExchange`), ordered
//! backpressure-aware [`BodyStream`], and typed [`HttpError`].
//!
//! This module contains zero `unsafe` code. Thread-affine native handles
//! (`HttpResponseStruct<SSL>`) live exclusively inside `LoopHandleStore` on
//! the owning Event Loop thread and are accessed through `EventLoopBridge`
//! via copyable `LoopToken`s.

use std::collections::VecDeque;
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use tokio::sync::mpsc;
use uwebsockets_rs::http_response::HttpResponseStruct;

use crate::data_storage::SharedDataStorage;
use crate::http_request::HttpRequest;
use crate::loop_bridge::{
    EventLoopBridge, LoopError, LoopExecutor, LoopHandleStore, LoopToken, UwsLoopAdapter,
};

/// Default maximum request body size accepted by [`BodyStream`] (10 MiB).
pub const DEFAULT_MAX_BODY_SIZE: usize = 10 * 1024 * 1024;

/// Default bounded channel capacity (in chunks) between the Event Loop
/// `on_data` callback and [`BodyStream`].
pub const DEFAULT_BODY_CHANNEL_CAPACITY: usize = 16;
// Pause threshold plus one LIBUS_RECV_BUFFER_LENGTH read.
pub(crate) const MAX_BUFFERED_UPLOAD: usize = (256 + 512) * 1024;

/// Typed error for HTTP request/response operations in `async_uws`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HttpError {
    Dispatch(LoopError),
    /// The client disconnected / aborted the request before completion.
    Aborted,
    /// A response has already been sent for this exchange.
    AlreadyResponded,
    /// The incoming request body exceeded the configured `max_body_size`.
    PayloadTooLarge {
        limit: usize,
    },
    /// A WebSocket upgrade request was missing the `sec-websocket-key` header.
    MissingWebSocketKey,
    InvalidWebSocketKey,
    /// The request body stream was already taken or consumed.
    BodyAlreadyTaken,
    /// A string field contained invalid UTF-8.
    InvalidUtf8,
    /// The owning Event Loop has been closed or shut down.
    LoopClosed,
    /// Writing the HTTP response on the Event Loop failed unexpectedly.
    ResponseWriteFailed,
}

impl fmt::Display for HttpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Dispatch(error) => error.fmt(f),
            HttpError::Aborted => write!(f, "HTTP request was aborted by the client"),
            HttpError::AlreadyResponded => write!(f, "HTTP response has already been sent"),
            HttpError::PayloadTooLarge { limit } => {
                write!(f, "HTTP request body exceeded limit of {limit} bytes")
            }
            HttpError::InvalidWebSocketKey => write!(f, "invalid WebSocket nonce"),
            HttpError::MissingWebSocketKey => {
                write!(f, "missing required sec-websocket-key header")
            }
            HttpError::BodyAlreadyTaken => write!(f, "HTTP request body stream was already taken"),
            HttpError::InvalidUtf8 => write!(f, "invalid UTF-8 sequence"),
            HttpError::LoopClosed => write!(f, "event loop is closed"),
            HttpError::ResponseWriteFailed => write!(f, "failed to write HTTP response"),
        }
    }
}

impl std::error::Error for HttpError {}

impl From<LoopError> for HttpError {
    fn from(err: LoopError) -> Self {
        match err {
            LoopError::Saturated | LoopError::TimedOut => Self::Dispatch(err),
            LoopError::Closed => HttpError::LoopClosed,
            LoopError::Panicked => HttpError::ResponseWriteFailed,
        }
    }
}

// ---------------------------------------------------------------------------
// ResponseOps seam (production NativeResponseOps + test fakes)
// ---------------------------------------------------------------------------

pub(crate) struct Progress {
    accepted: usize,
    done: bool,
    ready: Option<tokio::sync::oneshot::Receiver<()>>,
}

/// Seam for loop-thread HTTP response operations.
///
/// Every method on `ResponseOps` is invoked strictly on the owning Event Loop
/// thread (inside an `EventLoopBridge` closure or native callback).
pub(crate) trait ResponseOps: Send + Sync + 'static {
    /// Writes status, headers, and optional body and terminates the response.
    fn send_response(
        &self,
        status: Option<String>,
        headers: Vec<(String, Vec<u8>)>,
        body: Option<Vec<u8>>,
        close_connection: bool,
    ) -> Result<(), HttpError>;

    fn write_chunk(
        &self,
        status: Option<String>,
        headers: Vec<(String, Vec<u8>)>,
        chunk: bytes::Bytes,
        total: Option<u64>,
    ) -> Result<Progress, HttpError>;

    fn abort_stream(&self);

    /// Pauses reading further request body chunks from the underlying socket.
    fn pause(&self);

    /// Resumes reading request body chunks from the underlying socket.
    fn resume(&self);
}

struct NativeResponseOps<const SSL: bool> {
    reservation: Option<Arc<crate::builder::Reservation>>,
    token: LoopToken<HttpResponseStruct<SSL>>,
    is_aborted: Arc<AtomicBool>,
}

impl<const SSL: bool> ResponseOps for NativeResponseOps<SSL> {
    fn send_response(
        &self,
        status: Option<String>,
        headers: Vec<(String, Vec<u8>)>,
        body: Option<Vec<u8>>,
        close_connection: bool,
    ) -> Result<(), HttpError> {
        if self.is_aborted.load(Ordering::Acquire) {
            let _ = LoopHandleStore::remove(self.token);
            return Err(HttpError::Aborted);
        }

        let Some(res) = LoopHandleStore::remove(self.token) else {
            return Err(HttpError::AlreadyResponded);
        };

        if res.has_responded() {
            return Err(HttpError::AlreadyResponded);
        }

        if let Some(status) = status.as_deref() {
            res.write_status(status);
        }
        for (key, value) in &headers {
            res.write_header_bytes(key, value);
        }
        match body {
            Some(bytes) => res.end(Some(&bytes), close_connection),
            None => res.end_without_body(close_connection),
        }
        Ok(())
    }

    fn write_chunk(
        &self,
        status: Option<String>,
        headers: Vec<(String, Vec<u8>)>,
        chunk: bytes::Bytes,
        total: Option<u64>,
    ) -> Result<Progress, HttpError> {
        if self.is_aborted.load(Ordering::Acquire) {
            return Err(HttpError::Aborted);
        }
        LoopHandleStore::with_mut(self.token, |res| {
            if let Some(status) = status {
                res.write_status(&status);
            }
            for (key, value) in headers {
                res.write_header_bytes(&key, &value);
            }
            let (accepted, done, blocked) = if let Some(total) = total {
                let (accepted, done) = res
                    .write_part(&chunk, total)
                    .map_err(|_| HttpError::ResponseWriteFailed)?;
                (accepted, done, accepted < chunk.len())
            } else {
                (chunk.len(), false, !res.write(&chunk))
            };
            let ready = if blocked {
                // write() buffers the whole chunk. Wait for writability before
                // polling the next chunk and never retransmit the previous one.
                let (tx, rx) = tokio::sync::oneshot::channel();
                let mut tx = Some(tx);
                res.on_writable(move |_| {
                    if let Some(sender) = tx.take() {
                        let _ = sender.send(());
                    }
                    true
                });
                Some(rx)
            } else {
                None
            };
            if done {
                LoopHandleStore::remove(self.token);
            }
            Ok(Progress {
                accepted,
                done,
                ready,
            })
        })
        .ok_or(HttpError::AlreadyResponded)?
    }

    fn abort_stream(&self) {
        if let Some(res) = LoopHandleStore::remove(self.token) {
            res.abort();
        }
    }

    fn pause(&self) {
        if !self.is_aborted.load(Ordering::Acquire) {
            if let Some(r) = &self.reservation {
                r.counters.pauses.fetch_add(1, Ordering::Relaxed);
            }
            let _ = LoopHandleStore::with(self.token, HttpResponseStruct::pause);
        }
    }

    fn resume(&self) {
        if !self.is_aborted.load(Ordering::Acquire) {
            if let Some(r) = &self.reservation {
                r.counters.resumes.fetch_add(1, Ordering::Relaxed);
            }
            let _ = LoopHandleStore::with(self.token, HttpResponseStruct::resume);
        }
    }
}

// ---------------------------------------------------------------------------
// Ordered, backpressure-aware BodyStream + loop-side BodyIngestor
// ---------------------------------------------------------------------------

struct BodyIngestorState {
    tx: Option<mpsc::Sender<Result<Vec<u8>, HttpError>>>,
    overflow: VecDeque<Result<Vec<u8>, HttpError>>,
    bytes_received: usize,
    max_body_size: usize,
    eof_received: bool,
    terminated: bool,
    /// Shared flag telling the async consumer to notify the Event Loop on drain.
    is_paused: Arc<AtomicBool>,
    buffered: Arc<AtomicUsize>,
    /// Event-loop-only flag tracking whether `response_ops.pause()` is active.
    socket_paused: bool,
    response_ops: Arc<dyn ResponseOps>,
}

impl BodyIngestorState {
    fn on_chunk(&mut self, chunk: &[u8], is_end: bool) {
        if self.terminated || self.eof_received {
            return;
        }

        let next_total = self.bytes_received.checked_add(chunk.len());
        let within_limit = match next_total {
            Some(total) => total <= self.max_body_size,
            None => false,
        };
        if !within_limit {
            self.terminated = true;
            let _ = self.response_ops.send_response(
                Some("413 Payload Too Large".into()),
                Vec::new(),
                None,
                true,
            );
            self.overflow.push_back(Err(HttpError::PayloadTooLarge {
                limit: self.max_body_size,
            }));
            self.sync_backpressure_and_flush();
            return;
        }
        self.bytes_received = next_total.expect("checked_add succeeded");

        if !chunk.is_empty() {
            if self
                .buffered
                .load(Ordering::SeqCst)
                .saturating_add(chunk.len())
                > MAX_BUFFERED_UPLOAD
            {
                self.terminated = true;
                let _ = self.response_ops.send_response(
                    Some("503 Service Unavailable".into()),
                    Vec::new(),
                    None,
                    true,
                );
                self.overflow
                    .push_back(Err(HttpError::Dispatch(LoopError::Saturated)));
                self.sync_backpressure_and_flush();
                return;
            }
            self.buffered.fetch_add(chunk.len(), Ordering::SeqCst);
            let item = Ok(chunk.to_vec());
            if self.overflow.is_empty() {
                let Some(tx) = self.tx.as_ref() else {
                    self.terminated = true;
                    return;
                };
                match tx.try_send(item) {
                    Ok(()) => {
                        if tx.capacity() == 0 || self.buffered.load(Ordering::SeqCst) >= 256 * 1024
                        {
                            self.sync_backpressure_and_flush();
                        }
                    }
                    Err(mpsc::error::TrySendError::Full(item)) => {
                        self.overflow.push_back(item);
                        self.sync_backpressure_and_flush();
                    }
                    Err(mpsc::error::TrySendError::Closed(_)) => {
                        self.terminated = true;
                        self.tx = None;
                        self.overflow.clear();
                        return;
                    }
                }
            } else {
                self.overflow.push_back(item);
                self.sync_backpressure_and_flush();
            }
        }

        if is_end {
            self.eof_received = true;
            self.sync_backpressure_and_flush();
        }
    }

    fn on_abort(&mut self) {
        if self.eof_received || self.terminated {
            return;
        }
        self.terminated = true;
        self.overflow.push_back(Err(HttpError::Aborted));
        self.sync_backpressure_and_flush();
    }

    /// Synchronizes `is_paused` and `socket_paused` with the bounded channel
    /// using a Dekker-style publish-then-recheck sequence so a concurrent
    /// consumer drain can never leave the socket permanently paused.
    fn sync_backpressure_and_flush(&mut self) {
        self.is_paused.store(true, Ordering::SeqCst);
        self.drain_overflow();

        if self.overflow.is_empty() && (self.eof_received || self.terminated) {
            self.tx = None;
        }
        let pause = self.tx.as_ref().is_some_and(|tx| {
            !self.overflow.is_empty()
                || tx.capacity() == 0
                || self.buffered.load(Ordering::SeqCst)
                    >= if self.socket_paused {
                        128 * 1024 + 1
                    } else {
                        256 * 1024
                    }
        });
        if pause != self.socket_paused {
            self.socket_paused = pause;
            if pause {
                self.response_ops.pause();
            } else {
                self.response_ops.resume();
            }
        }
        self.is_paused.store(pause, Ordering::SeqCst);
    }

    fn drain_overflow(&mut self) {
        while let Some(item) = self.overflow.pop_front() {
            let Some(tx) = self.tx.as_ref() else {
                self.overflow.clear();
                return;
            };
            match tx.try_send(item) {
                Ok(()) => {}
                Err(mpsc::error::TrySendError::Full(item)) => {
                    self.overflow.push_front(item);
                    return;
                }
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    self.terminated = true;
                    self.tx = None;
                    self.overflow.clear();
                    return;
                }
            }
        }
    }
}

/// Loop-side producer handle invoked synchronously from `on_data` / `on_aborted`.
#[derive(Clone, Copy)]
pub(crate) struct BodyIngestor {
    token: LoopToken<BodyIngestorState>,
}

impl BodyIngestor {
    /// Feeds a raw chunk delivered by the Event Loop `on_data` callback.
    pub(crate) fn on_chunk(&self, chunk: &[u8], is_end: bool) {
        let _ = LoopHandleStore::with_mut(self.token, |state| {
            state.on_chunk(chunk, is_end);
        });
    }

    /// Notifies the stream that the client aborted before the body completed.
    pub(crate) fn on_abort(&self) {
        let _ = LoopHandleStore::with_mut(self.token, |state| {
            state.on_abort();
        });
    }
}

/// Ordered, backpressure-aware stream of incoming HTTP request body chunks.
///
/// Chunks are pushed directly from the Event Loop `on_data` callback via
/// `try_send` (with zero `tokio::spawn` per chunk), guaranteeing strict arrival
/// order. When the bounded channel fills, the underlying socket is paused and
/// automatically resumed once the async consumer drains chunks.
pub struct BodyStream<E: LoopExecutor = UwsLoopAdapter> {
    rx: mpsc::Receiver<Result<Vec<u8>, HttpError>>,
    is_paused: Arc<AtomicBool>,
    buffered: Arc<AtomicUsize>,
    ingestor_token: LoopToken<BodyIngestorState>,
    loop_bridge: EventLoopBridge<E>,
}

impl<E: LoopExecutor> fmt::Debug for BodyStream<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BodyStream")
            .field("is_paused", &self.is_paused.load(Ordering::Relaxed))
            .finish()
    }
}

impl<E: LoopExecutor> BodyStream<E> {
    pub(crate) fn create_pair(
        response_ops: Arc<dyn ResponseOps>,
        loop_bridge: EventLoopBridge<E>,
        max_body_size: usize,
        channel_capacity: usize,
    ) -> (BodyIngestor, Self) {
        let capacity = channel_capacity.max(1);
        let (tx, rx) = mpsc::channel(capacity);
        let is_paused = Arc::new(AtomicBool::new(false));
        let buffered = Arc::new(AtomicUsize::new(0));
        let ingestor_token = LoopHandleStore::insert(BodyIngestorState {
            buffered: buffered.clone(),
            tx: Some(tx),
            overflow: VecDeque::new(),
            bytes_received: 0,
            max_body_size,
            eof_received: false,
            terminated: false,
            is_paused: Arc::clone(&is_paused),
            socket_paused: false,
            response_ops,
        });

        let ingestor = BodyIngestor {
            token: ingestor_token,
        };
        let stream = BodyStream {
            buffered,
            rx,
            is_paused,
            ingestor_token,
            loop_bridge,
        };
        (ingestor, stream)
    }

    /// Receives the next body chunk in strict arrival order.
    ///
    /// Returns `None` once the request body has ended cleanly, or
    /// `Some(Err(HttpError::PayloadTooLarge { .. } | HttpError::Aborted))` on
    /// error.
    pub async fn next_chunk(&mut self) -> Option<Result<Vec<u8>, HttpError>> {
        let item = self.rx.recv().await;
        if let Some(Ok(chunk)) = &item {
            self.buffered.fetch_sub(chunk.len(), Ordering::SeqCst);
        }
        if item.is_some() && self.is_paused.load(Ordering::SeqCst) {
            let token = self.ingestor_token;
            let _ = self.loop_bridge.defer(move || {
                let _ = LoopHandleStore::with_mut(token, |state| {
                    state.sync_backpressure_and_flush();
                });
            });
        }
        item
    }

    /// Collects all remaining body chunks into a single `Vec<u8>`.
    pub async fn collect(mut self) -> Result<Vec<u8>, HttpError> {
        let mut buf = Vec::new();
        while let Some(chunk) = self.next_chunk().await {
            buf.extend_from_slice(&chunk?);
        }
        Ok(buf)
    }
}

impl<E: LoopExecutor> Drop for BodyStream<E> {
    fn drop(&mut self) {
        let token = self.ingestor_token;
        let _ = self.loop_bridge.defer(move || {
            if let Some(state) = LoopHandleStore::remove(token) {
                if state.socket_paused {
                    state.response_ops.resume();
                }
            }
        });
    }
}

// ---------------------------------------------------------------------------
// HttpExchange
// ---------------------------------------------------------------------------

/// Single-owner lifecycle of one HTTP request and its corresponding response.
///
/// Owns the [`HttpRequest`] snapshot, shared app data, optional [`BodyStream`],
/// client abort flag, staged status/headers, and Event Loop `LoopToken`.
///
/// Dropping an unresponded, non-aborted `HttpExchange` logs a warning and
/// automatically defers a `500 Internal Server Error` response so clients never
/// hang and native handles never leak.
pub struct HttpExchange<const SSL: bool, E: LoopExecutor = UwsLoopAdapter> {
    request: HttpRequest,
    pub(crate) data_storage: SharedDataStorage,
    body_stream: Option<BodyStream<E>>,
    body_taken: bool,
    pub(crate) disconnect: tokio_util::sync::CancellationToken,
    is_aborted: Arc<AtomicBool>,
    streaming: bool,
    responded: bool,
    status: Option<String>,
    headers: Vec<(String, Vec<u8>)>,
    loop_bridge: EventLoopBridge<E>,
    response_ops: Arc<dyn ResponseOps>,
}

impl<const SSL: bool, E: LoopExecutor> fmt::Debug for HttpExchange<SSL, E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpExchange")
            .field("method", &self.request.method)
            .field("has_body_stream", &self.body_stream.is_some())
            .field("body_taken", &self.body_taken)
            .field("is_aborted", &self.is_aborted())
            .field("responded", &self.responded)
            .field("status", &self.status)
            .field("header_count", &self.headers.len())
            .finish()
    }
}

impl<const SSL: bool> HttpExchange<SSL, UwsLoopAdapter> {
    /// Constructs a production [`HttpExchange`] on the Event Loop thread from a
    /// single-owner `uwebsockets_rs::HttpResponseStruct<SSL>`.
    ///
    /// Registers `on_aborted` (and `on_data` when `request.expects_body()`)
    /// directly on the native response and stores it in `LoopHandleStore`.
    pub(crate) fn from_native(
        native_res: HttpResponseStruct<SSL>,
        request: HttpRequest,
        data_storage: SharedDataStorage,
        loop_bridge: EventLoopBridge<UwsLoopAdapter>,
        max_body_size: usize,
        reservation: Option<Arc<crate::builder::Reservation>>,
    ) -> Self {
        let counters = reservation.as_ref().map(|r| r.counters.clone());
        let is_aborted = Arc::new(AtomicBool::new(false));
        let res_token = LoopHandleStore::insert(native_res);
        let response_ops: Arc<dyn ResponseOps> = Arc::new(NativeResponseOps {
            reservation,
            token: res_token,
            is_aborted: Arc::clone(&is_aborted),
        });

        let (ingestor, body_stream) = if request.expects_body() {
            let (ingestor, stream) = BodyStream::create_pair(
                Arc::clone(&response_ops),
                loop_bridge.clone(),
                max_body_size,
                DEFAULT_BODY_CHANNEL_CAPACITY,
            );
            (Some(ingestor), Some(stream))
        } else {
            (None, None)
        };

        let disconnect = tokio_util::sync::CancellationToken::new();
        let cancelled = disconnect.clone();
        let abort_flag = Arc::clone(&is_aborted);
        let _ = LoopHandleStore::with_mut(res_token, |res| {
            res.on_aborted(move || {
                if let Some(stats) = counters {
                    stats.aborted.fetch_add(1, Ordering::Relaxed);
                }
                abort_flag.store(true, Ordering::Release);
                cancelled.cancel();
                let _ = LoopHandleStore::remove(res_token);
                if let Some(ingestor) = ingestor {
                    ingestor.on_abort();
                }
            });

            if let Some(ingestor) = ingestor {
                res.on_data(move |chunk, is_end| {
                    ingestor.on_chunk(chunk, is_end);
                });
            }
        });

        Self {
            request,
            data_storage,
            body_stream,
            disconnect,
            body_taken: false,
            is_aborted,
            streaming: false,
            responded: false,
            status: None,
            headers: Vec::new(),
            loop_bridge,
            response_ops,
        }
    }
}

impl<const SSL: bool, E: LoopExecutor> HttpExchange<SSL, E> {
    #[cfg(test)]
    pub(crate) fn with_ops(
        request: HttpRequest,
        data_storage: SharedDataStorage,
        body_stream: Option<BodyStream<E>>,
        is_aborted: Arc<AtomicBool>,
        loop_bridge: EventLoopBridge<E>,
        response_ops: Arc<dyn ResponseOps>,
    ) -> Self {
        Self {
            request,
            data_storage,
            body_stream,
            disconnect: Default::default(),
            body_taken: false,
            is_aborted,
            streaming: false,
            responded: false,
            status: None,
            headers: Vec::new(),
            loop_bridge,
            response_ops,
        }
    }

    /// Returns a reference to the immutable incoming [`HttpRequest`] snapshot.
    pub fn request(&self) -> &HttpRequest {
        &self.request
    }

    /// Looks up shared application state registered via `App::data`.
    pub fn data<T: Send + Sync + 'static>(&self) -> Option<&T> {
        self.data_storage.get_data::<T>()
    }

    /// Returns `true` if the client has already aborted this request.
    pub fn is_aborted(&self) -> bool {
        self.is_aborted.load(Ordering::Acquire)
    }

    /// Takes ownership of the request's [`BodyStream`].
    ///
    /// - Returns `Ok(Some(stream))` on the first call when the request has a body.
    /// - Returns `Ok(None)` on the first call when the request has no body.
    /// - Returns `Err(HttpError::BodyAlreadyTaken)` if called more than once.
    pub fn take_body_stream(&mut self) -> Result<Option<BodyStream<E>>, HttpError> {
        if self.body_taken {
            return Err(HttpError::BodyAlreadyTaken);
        }
        self.body_taken = true;
        Ok(self.body_stream.take())
    }

    /// Reads and collects the entire request body into memory.
    ///
    /// Returns `Ok(None)` if the request had no body, `Err(HttpError::BodyAlreadyTaken)`
    /// if the body was already taken, or `Err(HttpError::PayloadTooLarge { limit })`
    /// if the body exceeded `max_body_size`.
    pub async fn read_body(&mut self) -> Result<Option<Vec<u8>>, HttpError> {
        match self.take_body_stream()? {
            Some(stream) => stream.collect().await.map(Some),
            None => Ok(None),
        }
    }

    /// Stages the HTTP status line (e.g. `"200 OK"`, `"404 Not Found"`).
    pub fn status(&mut self, status: impl Into<String>) -> &mut Self {
        self.status = Some(status.into());
        self
    }

    /// Appends a response header to be written when [`respond`](Self::respond)
    /// is called.
    pub fn header(&mut self, key: impl Into<String>, value: impl Into<String>) -> &mut Self {
        self.header_bytes(key.into(), value.into().into_bytes())
    }

    pub(crate) fn header_bytes(&mut self, key: String, value: Vec<u8>) -> &mut Self {
        self.headers.push((key, value));
        self
    }

    /// Consumes this exchange and writes the staged status, headers, and
    /// optional response body on the Event Loop thread.
    pub async fn respond(
        self,
        body: Option<Vec<u8>>,
        close_connection: bool,
    ) -> Result<(), HttpError> {
        if let Some(bytes) = body.as_ref() {
            if !close_connection && bytes.len() > 64 * 1024 {
                let total = bytes.len() as u64;
                let data = bytes::Bytes::from(body.unwrap());
                return self
                    .stream_body(futures_util::stream::iter([data]), Some(total))
                    .await;
            }
        }
        self.finish(body, close_connection).await
    }

    async fn finish(
        mut self,
        body: Option<Vec<u8>>,
        close_connection: bool,
    ) -> Result<(), HttpError> {
        if self.responded {
            return Err(HttpError::AlreadyResponded);
        }
        if self.is_aborted.load(Ordering::Acquire) {
            return Err(HttpError::Aborted);
        }

        let status = self.status.take();
        let headers = std::mem::take(&mut self.headers);
        let ops = Arc::clone(&self.response_ops);

        let result = self
            .loop_bridge
            .call(move || ops.send_response(status, headers, body, close_connection))
            .await;
        if !self.streaming && matches!(result, Err(LoopError::Saturated | LoopError::TimedOut)) {
            let ops = self.response_ops.clone();
            self.loop_bridge.defer(move || {
                let _ = ops.send_response(
                    Some("503 Service Unavailable".into()),
                    Vec::new(),
                    None,
                    true,
                );
            })?;
        } else if result.is_err() {
            return result?;
        }
        self.responded = true;
        result?
    }

    pub async fn respond_stream<S>(self, stream: S) -> Result<(), HttpError>
    where
        S: futures_util::Stream<Item = bytes::Bytes> + Send,
    {
        self.stream_body(stream, None).await
    }

    pub(crate) async fn stream_body<S>(
        mut self,
        stream: S,
        total: Option<u64>,
    ) -> Result<(), HttpError>
    where
        S: futures_util::Stream<Item = bytes::Bytes> + Send,
    {
        use futures_util::StreamExt;
        if total == Some(0) {
            return self.finish(Some(Vec::new()), false).await;
        }
        let mut written = 0u64;
        tokio::pin!(stream);
        loop {
            let item = tokio::select! {
                biased;
                _=self.disconnect.cancelled()=>return Err(HttpError::Aborted),
                next=stream.next()=>next,
            };
            let Some(mut chunk) = item else { break };
            while !chunk.is_empty() {
                self.streaming = true;
                let part = chunk.slice(..chunk.len().min(64 * 1024));
                let status = self.status.take();
                let headers = std::mem::take(&mut self.headers);
                let ops = self.response_ops.clone();
                let progress = self
                    .loop_bridge
                    .call(move || ops.write_chunk(status, headers, part, total))
                    .await??;
                written += progress.accepted as u64;
                let _ = chunk.split_to(progress.accepted);
                if progress.done {
                    self.responded = true;
                    return if Some(written) == total && chunk.is_empty() {
                        Ok(())
                    } else {
                        Err(HttpError::ResponseWriteFailed)
                    };
                }
                if let Some(ready) = progress.ready {
                    tokio::select! {
                        _=self.disconnect.cancelled()=>return Err(HttpError::Aborted),
                        result=ready=>result.map_err(|_|HttpError::ResponseWriteFailed)?,
                    }
                }
            }
        }
        if total.is_some() {
            return Err(HttpError::ResponseWriteFailed);
        }
        self.finish(Some(Vec::new()), false).await
    }

    /// Convenience wrapper around [`respond`](Self::respond) for UTF-8 text bodies.
    pub async fn send_text(self, text: impl Into<String>) -> Result<(), HttpError> {
        self.respond(Some(text.into().into_bytes()), false).await
    }

    /// Convenience wrapper around [`respond`](Self::respond) for raw byte bodies.
    pub async fn send_bytes(self, bytes: impl Into<Vec<u8>>) -> Result<(), HttpError> {
        self.respond(Some(bytes.into()), false).await
    }
}

impl<const SSL: bool, E: LoopExecutor> Drop for HttpExchange<SSL, E> {
    fn drop(&mut self) {
        if self.responded || self.is_aborted.load(Ordering::Acquire) {
            return;
        }
        self.responded = true;
        if self.streaming {
            let ops = self.response_ops.clone();
            let _ = self.loop_bridge.defer(move || ops.abort_stream());
            return;
        }
        tracing::warn!("HTTP exchange dropped without a response");
        let ops = Arc::clone(&self.response_ops);
        let _ = self.loop_bridge.defer(move || {
            let _ = ops.send_response(
                Some("500 Internal Server Error".to_string()),
                Vec::new(),
                None,
                true,
            );
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    use crate::data_storage::DataStorage;
    use crate::loop_bridge::TestLoopExecutor;

    #[derive(Debug, Default, Clone, PartialEq, Eq)]
    struct RecordedResponse {
        status: Option<String>,
        headers: Vec<(String, Vec<u8>)>,
        body: Option<Vec<u8>>,
        close_connection: bool,
        send_count: usize,
        pause_count: usize,
        resume_count: usize,
    }

    /// Fake loop-thread response stored in `LoopHandleStore` so tests exercise
    /// the real generational slab (`LoopToken` + `LoopHandleStore::remove`)
    /// without needing C++ `uws_res_t` sockets.
    struct FakeNativeResponse {
        recorded: Arc<Mutex<RecordedResponse>>,
        has_responded: bool,
    }

    struct FakeResponseOps {
        token: LoopToken<FakeNativeResponse>,
        is_aborted: Arc<AtomicBool>,
    }

    impl ResponseOps for FakeResponseOps {
        fn send_response(
            &self,
            status: Option<String>,
            headers: Vec<(String, Vec<u8>)>,
            body: Option<Vec<u8>>,
            close_connection: bool,
        ) -> Result<(), HttpError> {
            if self.is_aborted.load(Ordering::Acquire) {
                let _ = LoopHandleStore::remove(self.token);
                return Err(HttpError::Aborted);
            }
            let Some(mut res) = LoopHandleStore::remove(self.token) else {
                return Err(HttpError::AlreadyResponded);
            };
            if res.has_responded {
                return Err(HttpError::AlreadyResponded);
            }
            res.has_responded = true;
            let mut rec = res.recorded.lock().unwrap();
            rec.status = status;
            rec.headers = headers;
            rec.body = body;
            rec.close_connection = close_connection;
            rec.send_count += 1;
            Ok(())
        }

        fn write_chunk(
            &self,
            _: Option<String>,
            _: Vec<(String, Vec<u8>)>,
            _: bytes::Bytes,
            _: Option<u64>,
        ) -> Result<Progress, HttpError> {
            Err(HttpError::ResponseWriteFailed)
        }
        fn abort_stream(&self) {}
        fn pause(&self) {
            if !self.is_aborted.load(Ordering::Acquire) {
                let _ = LoopHandleStore::with(self.token, |res| {
                    res.recorded.lock().unwrap().pause_count += 1;
                });
            }
        }

        fn resume(&self) {
            if !self.is_aborted.load(Ordering::Acquire) {
                let _ = LoopHandleStore::with(self.token, |res| {
                    res.recorded.lock().unwrap().resume_count += 1;
                });
            }
        }
    }

    struct TestFixture {
        exchange: HttpExchange<false, TestLoopExecutor>,
        ingestor: Option<BodyIngestor>,
        recorded: Arc<Mutex<RecordedResponse>>,
        is_aborted: Arc<AtomicBool>,
        res_token: LoopToken<FakeNativeResponse>,
        response_ops: Arc<dyn ResponseOps>,
    }

    impl TestFixture {
        fn abort_on_loop(&self) {
            self.is_aborted.store(true, Ordering::Release);
            let _ = LoopHandleStore::remove(self.res_token);
            if let Some(ingestor) = self.ingestor {
                ingestor.on_abort();
            }
        }
    }

    fn make_request(method: &str, url: &str, headers: &[(&str, &str)]) -> HttpRequest {
        HttpRequest {
            headers: headers
                .iter()
                .map(|(k, v)| ((*k).to_string(), v.as_bytes().to_vec()))
                .collect(),
            full_url: url.to_string(),
            url: url.to_string(),
            method: method.to_string(),
            case_sensitive_method: method.to_uppercase(),
            parameters: Vec::new(),
        }
    }

    fn make_fixture(
        request: HttpRequest,
        executor: Arc<TestLoopExecutor>,
        max_body_size: usize,
        channel_capacity: usize,
        data: Option<DataStorage>,
    ) -> TestFixture {
        let recorded = Arc::new(Mutex::new(RecordedResponse::default()));
        let is_aborted = Arc::new(AtomicBool::new(false));
        let res_token = LoopHandleStore::insert(FakeNativeResponse {
            recorded: Arc::clone(&recorded),
            has_responded: false,
        });
        let response_ops: Arc<dyn ResponseOps> = Arc::new(FakeResponseOps {
            token: res_token,
            is_aborted: Arc::clone(&is_aborted),
        });
        let bridge = EventLoopBridge::from_arc(Arc::clone(&executor));

        let (ingestor, body_stream) = if request.expects_body() {
            let (ingestor, stream) = BodyStream::create_pair(
                Arc::clone(&response_ops),
                bridge.clone(),
                max_body_size,
                channel_capacity,
            );
            (Some(ingestor), Some(stream))
        } else {
            (None, None)
        };

        let exchange = HttpExchange::with_ops(
            request,
            Arc::new(data.unwrap_or_default()),
            body_stream,
            Arc::clone(&is_aborted),
            bridge,
            Arc::clone(&response_ops),
        );

        TestFixture {
            exchange,
            ingestor,
            recorded,
            is_aborted,
            res_token,
            response_ops,
        }
    }

    #[tokio::test]
    async fn normal_respond_writes_status_headers_and_body_once() {
        let executor = Arc::new(TestLoopExecutor::eager());
        let mut storage = DataStorage::new();
        storage.add_data(42u64);
        let req = make_request("get", "/hello", &[("host", "localhost")]);
        let mut fixture = make_fixture(
            req,
            executor,
            DEFAULT_MAX_BODY_SIZE,
            DEFAULT_BODY_CHANNEL_CAPACITY,
            Some(storage),
        );

        assert_eq!(fixture.exchange.request().url, "/hello");
        assert_eq!(fixture.exchange.data::<u64>(), Some(&42u64));
        assert!(!fixture.exchange.is_aborted());

        fixture
            .exchange
            .status("201 Created")
            .header("content-type", "text/plain")
            .header("x-custom", "yes");

        let res = fixture
            .exchange
            .respond(Some(b"hello world".to_vec()), false)
            .await;
        assert_eq!(res, Ok(()));

        let rec = fixture.recorded.lock().unwrap().clone();
        assert_eq!(rec.status.as_deref(), Some("201 Created"));
        assert_eq!(
            rec.headers,
            vec![
                ("content-type".to_string(), b"text/plain".to_vec()),
                ("x-custom".to_string(), b"yes".to_vec()),
            ]
        );
        assert_eq!(rec.body, Some(b"hello world".to_vec()));
        assert!(!rec.close_connection);
        assert_eq!(rec.send_count, 1);

        // Attempting a second send through the same ResponseOps returns AlreadyResponded.
        assert_eq!(
            fixture
                .response_ops
                .send_response(None, Vec::new(), None, false),
            Err(HttpError::AlreadyResponded)
        );
    }

    #[tokio::test]
    async fn client_abort_before_respond_returns_aborted_and_never_writes() {
        // Case 1: Aborted before respond() is called.
        let executor = Arc::new(TestLoopExecutor::eager());
        let req = make_request("get", "/slow", &[]);
        let fixture = make_fixture(
            req,
            executor,
            DEFAULT_MAX_BODY_SIZE,
            DEFAULT_BODY_CHANNEL_CAPACITY,
            None,
        );

        fixture.abort_on_loop();
        assert!(fixture.exchange.is_aborted());

        let result = fixture.exchange.send_text("too late").await;
        assert_eq!(result, Err(HttpError::Aborted));
        assert_eq!(fixture.recorded.lock().unwrap().send_count, 0);

        // Case 2: Aborted while respond() closure is queued in flight on the Event Loop.
        let queued = Arc::new(TestLoopExecutor::queued());
        let req2 = make_request("get", "/in-flight", &[]);
        let fixture2 = make_fixture(
            req2,
            Arc::clone(&queued),
            DEFAULT_MAX_BODY_SIZE,
            DEFAULT_BODY_CHANNEL_CAPACITY,
            None,
        );

        let recorded2 = Arc::clone(&fixture2.recorded);
        let is_aborted2 = Arc::clone(&fixture2.is_aborted);
        let res_token2 = fixture2.res_token;

        let handle = tokio::spawn(async move { fixture2.exchange.send_bytes(b"payload").await });
        tokio::task::yield_now().await;
        assert_eq!(queued.pending_count(), 1);

        // Client aborts on the Event Loop before the queued response closure runs.
        is_aborted2.store(true, Ordering::Release);
        let _ = LoopHandleStore::remove(res_token2);

        assert_eq!(queued.run_all(), 1);
        assert_eq!(handle.await.unwrap(), Err(HttpError::Aborted));
        assert_eq!(recorded2.lock().unwrap().send_count, 0);
    }

    #[tokio::test]
    async fn dropping_unresponded_exchange_defers_500_and_cleans_up() {
        let executor = Arc::new(TestLoopExecutor::queued());
        let req = make_request("get", "/forgot-to-respond", &[]);
        let fixture = make_fixture(
            req,
            Arc::clone(&executor),
            DEFAULT_MAX_BODY_SIZE,
            DEFAULT_BODY_CHANNEL_CAPACITY,
            None,
        );

        let recorded = Arc::clone(&fixture.recorded);
        let res_token = fixture.res_token;

        // Drop the exchange without calling respond().
        drop(fixture.exchange);
        assert_eq!(executor.pending_count(), 1);

        // Run the deferred 500 fallback on the Event Loop.
        assert_eq!(executor.run_all(), 1);

        let rec = recorded.lock().unwrap().clone();
        assert_eq!(rec.status.as_deref(), Some("500 Internal Server Error"));
        assert_eq!(rec.body, None);
        assert!(rec.close_connection);
        assert_eq!(rec.send_count, 1);

        // Native handle has been removed from LoopHandleStore.
        assert!(LoopHandleStore::remove(res_token).is_none());
    }

    #[tokio::test]
    async fn dropping_aborted_exchange_does_not_write_500() {
        let executor = Arc::new(TestLoopExecutor::queued());
        let req = make_request("get", "/aborted-drop", &[]);
        let fixture = make_fixture(
            req,
            Arc::clone(&executor),
            DEFAULT_MAX_BODY_SIZE,
            DEFAULT_BODY_CHANNEL_CAPACITY,
            None,
        );

        let recorded = Arc::clone(&fixture.recorded);
        fixture.abort_on_loop();

        drop(fixture.exchange);
        assert_eq!(executor.pending_count(), 0);
        assert_eq!(recorded.lock().unwrap().send_count, 0);
    }

    #[tokio::test]
    async fn take_body_stream_returns_none_for_bodyless_and_errors_on_second_call() {
        let executor = Arc::new(TestLoopExecutor::eager());
        let req = make_request("get", "/no-body", &[]);
        let mut fixture = make_fixture(
            req,
            executor,
            DEFAULT_MAX_BODY_SIZE,
            DEFAULT_BODY_CHANNEL_CAPACITY,
            None,
        );

        assert!(fixture.exchange.take_body_stream().unwrap().is_none());
        assert_eq!(
            fixture.exchange.take_body_stream().unwrap_err(),
            HttpError::BodyAlreadyTaken
        );
        assert_eq!(
            fixture.exchange.read_body().await,
            Err(HttpError::BodyAlreadyTaken)
        );
        fixture.exchange.respond(None, false).await.unwrap();
    }

    #[tokio::test]
    async fn eof_releases_pause_at_capacity_and_after_overflow() {
        for chunks in [1, 2] {
            let executor = Arc::new(TestLoopExecutor::queued());
            let req = make_request("post", "/", &[("transfer-encoding", "chunked")]);
            let mut fixture = make_fixture(req, executor.clone(), 32, 1, None);
            let mut stream = fixture.exchange.take_body_stream().unwrap().unwrap();
            for index in 0..chunks {
                fixture
                    .ingestor
                    .unwrap()
                    .on_chunk(b"x", index + 1 == chunks);
            }
            for _ in 0..chunks {
                assert_eq!(stream.next_chunk().await.unwrap().unwrap(), b"x");
                executor.run_all();
            }
            assert!(stream.next_chunk().await.is_none());
            let recorded = fixture.recorded.lock().unwrap();
            assert_eq!(recorded.pause_count, recorded.resume_count);
        }
    }

    #[tokio::test]
    async fn body_stream_preserves_order_and_applies_pause_resume_without_drops() {
        let executor = Arc::new(TestLoopExecutor::queued());
        let req = make_request("post", "/upload", &[("content-length", "400")]);
        // Use a small channel capacity (4) and push 40 chunks before consuming
        // to exercise backpressure, overflow buffering, pause(), and resume().
        let mut fixture = make_fixture(req, Arc::clone(&executor), DEFAULT_MAX_BODY_SIZE, 4, None);
        let ingestor = fixture
            .ingestor
            .expect("POST with content-length must create BodyIngestor");
        let mut stream = fixture
            .exchange
            .take_body_stream()
            .unwrap()
            .expect("body stream present");

        // Push 25 chunks before consumer reads anything -> channel fills at chunk 4
        // and calls pause(), buffering chunks 5..=25 in overflow without dropping any.
        for i in 0u32..25 {
            let chunk = format!("chunk-{i:02}|");
            ingestor.on_chunk(chunk.as_bytes(), false);
        }

        assert_eq!(
            fixture.recorded.lock().unwrap().pause_count,
            1,
            "socket must be paused once when bounded channel fills"
        );
        assert_eq!(fixture.recorded.lock().unwrap().resume_count, 0);

        // Drain the first 25 chunks slowly, running queued Event Loop flushes
        // after each read.
        let mut received = Vec::new();
        for _ in 0..25 {
            let chunk = stream.next_chunk().await.unwrap().unwrap();
            received.push(String::from_utf8(chunk).unwrap());
            executor.run_all();
        }

        assert!(
            fixture.recorded.lock().unwrap().resume_count >= 1,
            "socket must be resumed once overflow is drained and channel has capacity"
        );

        // Push 15 more chunks ending with is_end = true.
        for i in 25u32..40 {
            let chunk = format!("chunk-{i:02}|");
            ingestor.on_chunk(chunk.as_bytes(), i == 39);
        }

        while let Some(chunk) = stream.next_chunk().await {
            received.push(String::from_utf8(chunk.unwrap()).unwrap());
            executor.run_all();
        }

        let expected: Vec<String> = (0u32..40).map(|i| format!("chunk-{i:02}|")).collect();
        assert_eq!(received, expected);

        drop(stream);
        executor.run_all();

        let resp_handle = tokio::spawn(async move { fixture.exchange.respond(None, false).await });
        tokio::task::yield_now().await;
        executor.run_all();
        assert_eq!(resp_handle.await.unwrap(), Ok(()));
    }

    #[tokio::test]
    async fn body_stream_supports_transfer_encoding_chunked_and_enforces_max_body_size() {
        // 1. Chunked transfer (no Content-Length) within limit succeeds.
        let executor = Arc::new(TestLoopExecutor::eager());
        let req = make_request("post", "/chunked", &[("transfer-encoding", "chunked")]);
        let mut fixture = make_fixture(req, Arc::clone(&executor), 64, 4, None);
        let ingestor = fixture
            .ingestor
            .expect("Transfer-Encoding: chunked must create BodyIngestor");

        ingestor.on_chunk(b"hello ", false);
        ingestor.on_chunk(b"chunked ", false);
        ingestor.on_chunk(b"world", true);

        let body = fixture.exchange.read_body().await.unwrap();
        assert_eq!(body, Some(b"hello chunked world".to_vec()));
        fixture.exchange.respond(None, false).await.unwrap();

        // 2. Payload exceeding max_body_size (even while channel is full) returns PayloadTooLarge.
        let executor2 = Arc::new(TestLoopExecutor::queued());
        let req2 = make_request("post", "/too-big", &[("transfer-encoding", "chunked")]);
        let mut fixture2 = make_fixture(req2, Arc::clone(&executor2), 10, 2, None);
        let ingestor2 = fixture2.ingestor.unwrap();
        let mut stream2 = fixture2.exchange.take_body_stream().unwrap().unwrap();

        ingestor2.on_chunk(b"1234", false); // total 4 (channel 1/2)
        ingestor2.on_chunk(b"5678", false); // total 8 (channel 2/2 -> full!)
        ingestor2.on_chunk(b"9012", true); // total 12 > 10 -> PayloadTooLarge queued in overflow

        // Drain the two chunks already buffered before the limit was exceeded.
        assert_eq!(stream2.next_chunk().await, Some(Ok(b"1234".to_vec())));
        executor2.run_all();
        assert_eq!(stream2.next_chunk().await, Some(Ok(b"5678".to_vec())));
        executor2.run_all();

        // Next item must be Err(HttpError::PayloadTooLarge { limit: 10 }).
        assert_eq!(
            stream2.next_chunk().await,
            Some(Err(HttpError::PayloadTooLarge { limit: 10 }))
        );
        executor2.run_all();
        // Stream terminates cleanly afterwards.
        assert_eq!(stream2.next_chunk().await, None);

        drop(stream2);
        executor2.run_all();

        // Automatic rejection already consumed the response.
        fixture2.exchange.status("413 Payload Too Large");
        let resp_handle = tokio::spawn(async move { fixture2.exchange.respond(None, true).await });
        tokio::task::yield_now().await;
        executor2.run_all();
        assert_eq!(resp_handle.await.unwrap(), Err(HttpError::AlreadyResponded));
        assert_eq!(
            fixture2.recorded.lock().unwrap().status.as_deref(),
            Some("413 Payload Too Large")
        );
    }

    #[tokio::test]
    async fn body_stream_reports_aborted_when_client_disconnects_mid_body() {
        let executor = Arc::new(TestLoopExecutor::eager());
        let req = make_request("post", "/abort-body", &[("content-length", "100")]);
        let mut fixture = make_fixture(req, executor, DEFAULT_MAX_BODY_SIZE, 4, None);
        let ingestor = fixture.ingestor.unwrap();

        ingestor.on_chunk(b"partial", false);
        fixture.abort_on_loop();

        let err = fixture.exchange.read_body().await;
        assert_eq!(err, Err(HttpError::Aborted));
    }

    #[tokio::test]
    async fn respond_returns_loop_closed_when_event_loop_is_closed() {
        let executor = Arc::new(TestLoopExecutor::eager());
        let req = make_request("get", "/closed", &[]);
        let fixture = make_fixture(
            req,
            Arc::clone(&executor),
            DEFAULT_MAX_BODY_SIZE,
            DEFAULT_BODY_CHANNEL_CAPACITY,
            None,
        );

        executor.mark_closed();
        let res = fixture.exchange.send_text("hi").await;
        assert_eq!(res, Err(HttpError::LoopClosed));

        // Clean up the unremoved fake token in this test's thread-local slab.
        let _ = LoopHandleStore::remove(fixture.res_token);
    }
}
