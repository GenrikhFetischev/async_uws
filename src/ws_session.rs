#![forbid(unsafe_code)]

//! Pure WebSocket fragmentation, unified FIFO outbound backpressure engine,
//! typed [`WsError`], and the [`SocketTransport`] seam.
//!
//! This module contains zero `unsafe` code. Higher-level `WebSocketSession`,
//! `WsSender`, `WsReceiver`, and native `uWebSockets` adapter glue build on
//! top of these primitives.

use std::collections::VecDeque;
use std::fmt;
use std::sync::Arc;

use tokio::sync::Notify;
use uwebsockets_rs::websocket::{Opcode, SendStatus as NativeSendStatus};
use uwebsockets_rs::UwsError;

use crate::loop_bridge::LoopError;

/// Default maximum outbound backpressure budget per WebSocket session (1 MiB).
pub const DEFAULT_WS_MAX_BACKPRESSURE: usize = 1024 * 1024;

/// Default bounded inbound message channel capacity per WebSocket session.
pub const DEFAULT_WS_INBOUND_CAPACITY: usize = 256;

/// Typed error for WebSocket session operations in `async_uws`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WsError {
    /// The WebSocket connection is closed (or closed while awaiting drain).
    Closed,
    /// A single message or outbound send exceeded the configured backpressure limit.
    BackpressureLimit { limit: usize },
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
            LoopError::Closed => WsError::LoopClosed,
            LoopError::Panicked => WsError::SendFailed("event loop callback panicked".to_string()),
        }
    }
}

// ---------------------------------------------------------------------------
// OutboundFrame & Fragmenter
// ---------------------------------------------------------------------------

/// A single WebSocket frame (or fragment) ready for [`OutboundQueue`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OutboundFrame {
    pub(crate) payload: Vec<u8>,
    pub(crate) opcode: Opcode,
    pub(crate) compress: bool,
    pub(crate) fin: bool,
}

/// Pure frame-splitting logic for `WebSocketSession`.
///
/// Splits [`Opcode::Text`] payloads strictly on UTF-8 codepoint boundaries in
/// `O(N)` time after upfront UTF-8 validation, and splits [`Opcode::Binary`]
/// (and all other non-text opcodes) on raw byte boundaries without requiring
/// UTF-8.
#[allow(dead_code)]
pub(crate) struct Fragmenter;

#[allow(dead_code)]
impl Fragmenter {
    /// Splits `payload` into one or more [`OutboundFrame`]s of up to
    /// `chunk_size` bytes (or one full codepoint for `Opcode::Text` when
    /// `chunk_size` is smaller than that codepoint's UTF-8 byte length).
    pub(crate) fn fragment(
        payload: Vec<u8>,
        opcode: Opcode,
        chunk_size: usize,
        compress: bool,
    ) -> Result<VecDeque<OutboundFrame>, WsError> {
        if chunk_size == 0 {
            return Err(WsError::InvalidChunkSize);
        }

        if payload.is_empty() {
            let mut frames = VecDeque::with_capacity(1);
            frames.push_back(OutboundFrame {
                payload,
                opcode,
                compress,
                fin: true,
            });
            return Ok(frames);
        }

        match opcode {
            Opcode::Text => {
                let text = std::str::from_utf8(&payload).map_err(|_| WsError::InvalidUtf8)?;
                let bytes = text.as_bytes();
                let len = bytes.len();
                let mut frames = VecDeque::new();
                let mut start = 0;

                while start < len {
                    let mut end = start.saturating_add(chunk_size).min(len);
                    // Walk back at most 3 bytes to land on a UTF-8 codepoint boundary.
                    while end > start && !text.is_char_boundary(end) {
                        end -= 1;
                    }
                    // If chunk_size is smaller than the current codepoint's UTF-8 byte
                    // length (e.g. chunk_size == 1..3 on a 4-byte emoji), advance to
                    // the next codepoint boundary so we always make forward progress.
                    if end == start {
                        end = start + 1;
                        while end < len && !text.is_char_boundary(end) {
                            end += 1;
                        }
                    }

                    let is_first = frames.is_empty();
                    let is_last = end == len;
                    frames.push_back(OutboundFrame {
                        payload: bytes[start..end].to_vec(),
                        opcode: if is_first {
                            Opcode::Text
                        } else {
                            Opcode::Continuation
                        },
                        compress,
                        fin: is_last,
                    });
                    start = end;
                }

                Ok(frames)
            }
            other => {
                let mut chunks = payload.chunks(chunk_size).peekable();
                let mut frames = VecDeque::with_capacity(payload.len().div_ceil(chunk_size));
                let mut is_first = true;

                while let Some(chunk) = chunks.next() {
                    let is_last = chunks.peek().is_none();
                    frames.push_back(OutboundFrame {
                        payload: chunk.to_vec(),
                        opcode: if is_first {
                            other
                        } else {
                            Opcode::Continuation
                        },
                        compress,
                        fin: is_last,
                    });
                    is_first = false;
                }

                Ok(frames)
            }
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
#[allow(dead_code)]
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
#[allow(dead_code)]
pub(crate) struct OutboundQueue {
    queue: VecDeque<OutboundFrame>,
    queued_bytes: usize,
    max_backpressure: usize,
    closed: bool,
    drain_notify: Arc<Notify>,
}

#[allow(dead_code)]
impl OutboundQueue {
    /// Creates an empty [`OutboundQueue`] with the given `max_backpressure`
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
    pub(crate) fn queued_bytes(&self) -> usize {
        self.queued_bytes
    }

    /// Returns the number of pending frames in the queue.
    pub(crate) fn len(&self) -> usize {
        self.queue.len()
    }

    /// Returns `true` if there are no pending frames in the queue.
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

            match transport.send_frame(&front.payload, front.opcode, front.compress, front.fin) {
                Ok(NativeSendStatus::Success) => {
                    if let Some(sent) = self.queue.pop_front() {
                        self.queued_bytes = self.queued_bytes.saturating_sub(sent.payload.len());
                    }
                }
                Ok(NativeSendStatus::Backpressure) => {
                    // uWebSockets accepted and buffered this frame internally;
                    // remove it from our FIFO so `drain` will not re-send it,
                    // and pause flushing until `drain` fires.
                    if let Some(sent) = self.queue.pop_front() {
                        self.queued_bytes = self.queued_bytes.saturating_sub(sent.payload.len());
                    }
                    break;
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
// Unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct RecordedFrame {
        payload: Vec<u8>,
        opcode: Opcode,
        compress: bool,
        fin: bool,
    }

    /// In-process fake [`SocketTransport`] modeling `uWebSockets` `SendStatus`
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

        fn with_script(scripted: impl IntoIterator<Item = Result<NativeSendStatus, UwsError>>) -> Self {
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
                payload: vec![],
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

        assert_eq!(frames[0].payload, b"abc");
        assert_eq!(frames[0].opcode, Opcode::Text);
        assert!(!frames[0].fin);

        assert_eq!(frames[1].payload, b"def");
        assert_eq!(frames[1].opcode, Opcode::Continuation);
        assert!(!frames[1].fin);

        assert_eq!(frames[2].payload, b"gh");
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
        let payloads: Vec<&[u8]> = transport.sent.iter().map(|f| f.payload.as_slice()).collect();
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
            payload: b"first".to_vec(),
            opcode: Opcode::Text,
            compress: false,
            fin: true,
        };
        let f2 = OutboundFrame {
            payload: b"second".to_vec(),
            opcode: Opcode::Text,
            compress: false,
            fin: true,
        };
        let f3 = OutboundFrame {
            payload: b"third".to_vec(),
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
        let payloads: Vec<&[u8]> = transport.sent.iter().map(|f| f.payload.as_slice()).collect();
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
            payload: b"hello".to_vec(),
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
                payload: vec![b'x'; 10],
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
                            payload: vec![b'y'; 5],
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
                payload: vec![b'a'; 10],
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
                            payload: vec![b'b'; 4],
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
}
