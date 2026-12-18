//! Panic-free, single-owner WebSocket upgrade lifecycle (`WsUpgrade`).
//!
//! Separated from [`HttpExchange`](crate::http_exchange::HttpExchange) so HTTP
//! route handlers and WebSocket upgrade hooks each receive a focused,
//! compile-time-safe handle.

use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use tracing::debug;
use uwebsockets_rs::http_response::HttpResponseStruct;
use uwebsockets_rs::websocket_behavior::UpgradeContext;

use crate::data_storage::SharedDataStorage;
use crate::http_exchange::HttpError;
use crate::http_request::HttpRequest;
use crate::loop_bridge::{
    EventLoopBridge, LoopExecutor, LoopHandleStore, LoopToken, UwsLoopAdapter,
};
use crate::ws_session::WsLoopState;

// ---------------------------------------------------------------------------
// UpgradeOps seam (production NativeUpgradeOps + test fakes)
// ---------------------------------------------------------------------------

/// Seam for loop-thread WebSocket upgrade and rejection operations.
///
/// Every method on `UpgradeOps` is invoked strictly on the owning Event Loop
/// thread inside an [`EventLoopBridge`] closure.
pub(crate) trait UpgradeOps: Send + Sync + 'static {
    /// Completes the WebSocket handshake on the Event Loop thread, removing
    /// both response and upgrade-context tokens from [`LoopHandleStore`].
    fn perform_upgrade(
        &self,
        ws_key: String,
        ws_protocol: Option<String>,
        ws_extensions: Option<String>,
        user_data: Option<SharedDataStorage>,
    );

    /// Rejects the upgrade with an HTTP status and optional body, removing
    /// both response and upgrade-context tokens from [`LoopHandleStore`].
    fn reject(&self, status: String, body: Option<Vec<u8>>);
}

struct NativeUpgradeOps<const SSL: bool> {
    response_token: LoopToken<HttpResponseStruct<SSL>>,
    upgrade_ctx_token: LoopToken<UpgradeContext<SSL, WsLoopState<SSL>>>,
    is_aborted: Arc<AtomicBool>,
    data_storage: SharedDataStorage,
    max_backpressure: usize,
    inbound_channel_capacity: usize,
}

impl<const SSL: bool> UpgradeOps for NativeUpgradeOps<SSL> {
    fn perform_upgrade(
        &self,
        ws_key: String,
        ws_protocol: Option<String>,
        ws_extensions: Option<String>,
        user_data: Option<SharedDataStorage>,
    ) {
        if self.is_aborted.load(Ordering::Acquire) {
            debug!("[async_uws] Upgrade request is aborted");
            let _ = LoopHandleStore::remove(self.response_token);
            let _ = LoopHandleStore::remove(self.upgrade_ctx_token);
            return;
        }

        let response = LoopHandleStore::remove(self.response_token);
        let ctx = LoopHandleStore::remove(self.upgrade_ctx_token);
        let (Some(response), Some(ctx)) = (response, ctx) else {
            debug!("[async_uws] Upgrade response or context already invalidated");
            return;
        };

        let loop_state = WsLoopState::<SSL>::new(
            self.max_backpressure,
            self.inbound_channel_capacity,
            Arc::clone(&self.data_storage),
            user_data.unwrap_or_default(),
        );

        let _ = response.upgrade(
            &ws_key,
            ws_protocol.as_deref(),
            ws_extensions.as_deref(),
            ctx,
            Some(loop_state),
        );
    }

    fn reject(&self, status: String, body: Option<Vec<u8>>) {
        let _ = LoopHandleStore::remove(self.upgrade_ctx_token);

        if self.is_aborted.load(Ordering::Acquire) {
            let _ = LoopHandleStore::remove(self.response_token);
            return;
        }

        let Some(res) = LoopHandleStore::remove(self.response_token) else {
            return;
        };

        if res.has_responded() {
            return;
        }

        res.write_status(&status);
        match body {
            Some(bytes) => res.end(Some(&bytes), true),
            None => res.end_without_body(true),
        }
    }
}

// ---------------------------------------------------------------------------
// WsUpgrade
// ---------------------------------------------------------------------------

/// Single-owner handle passed to WebSocket upgrade hooks (`App::ws`).
///
/// Call [`upgrade`](Self::upgrade), [`default_upgrade`](Self::default_upgrade),
/// or [`reject`](Self::reject) to complete the handshake. Dropping an
/// unconsumed `WsUpgrade` automatically releases both native loop tokens and
/// sends `500 Internal Server Error` (if the client has not aborted) so clients
/// never hang and loop tokens never leak.
pub struct WsUpgrade<const SSL: bool, E: LoopExecutor = UwsLoopAdapter> {
    request: HttpRequest,
    data_storage: SharedDataStorage,
    is_aborted: Arc<AtomicBool>,
    loop_bridge: EventLoopBridge<E>,
    upgrade_ops: Arc<dyn UpgradeOps>,
    consumed: bool,
    pub(crate) disconnect: tokio_util::sync::CancellationToken,
}

impl<const SSL: bool, E: LoopExecutor> fmt::Debug for WsUpgrade<SSL, E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WsUpgrade")
            .field("request", &self.request)
            .field("is_aborted", &self.is_aborted())
            .field("consumed", &self.consumed)
            .finish()
    }
}

impl<const SSL: bool> WsUpgrade<SSL, UwsLoopAdapter> {
    /// Constructs a production [`WsUpgrade`] on the Event Loop thread from the
    /// native `HttpResponseStruct` and `UpgradeContext`.
    ///
    /// Registers `on_aborted` to set the abort flag and immediately remove both
    /// tokens from [`LoopHandleStore`].
    pub(crate) fn from_native(
        native_res: HttpResponseStruct<SSL>,
        request: HttpRequest,
        upgrade_ctx: UpgradeContext<SSL, WsLoopState<SSL>>,
        data_storage: SharedDataStorage,
        loop_bridge: EventLoopBridge<UwsLoopAdapter>,
        max_backpressure: usize,
        inbound_channel_capacity: usize,
    ) -> Self {
        let is_aborted = Arc::new(AtomicBool::new(false));
        let res_token = LoopHandleStore::insert(native_res);
        let ctx_token = LoopHandleStore::insert(upgrade_ctx);

        let disconnect = tokio_util::sync::CancellationToken::new();
        let cancelled = disconnect.clone();
        let abort_flag = Arc::clone(&is_aborted);
        let _ = LoopHandleStore::with_mut(res_token, |res| {
            res.on_aborted(move || {
                abort_flag.store(true, Ordering::Release);
                cancelled.cancel();
                let _ = LoopHandleStore::remove(res_token);
                let _ = LoopHandleStore::remove(ctx_token);
            });
        });

        let upgrade_ops: Arc<dyn UpgradeOps> = Arc::new(NativeUpgradeOps {
            response_token: res_token,
            upgrade_ctx_token: ctx_token,
            is_aborted: Arc::clone(&is_aborted),
            data_storage: Arc::clone(&data_storage),
            max_backpressure,
            inbound_channel_capacity,
        });

        Self {
            request,
            data_storage,
            is_aborted,
            loop_bridge,
            upgrade_ops,
            disconnect,
            consumed: false,
        }
    }
}

impl<const SSL: bool, E: LoopExecutor> WsUpgrade<SSL, E> {
    #[cfg(test)]
    pub(crate) fn with_ops(
        request: HttpRequest,
        data_storage: SharedDataStorage,
        is_aborted: Arc<AtomicBool>,
        loop_bridge: EventLoopBridge<E>,
        upgrade_ops: Arc<dyn UpgradeOps>,
    ) -> Self {
        Self {
            request,
            data_storage,
            is_aborted,
            loop_bridge,
            upgrade_ops,
            disconnect: Default::default(),
            consumed: false,
        }
    }

    /// Returns a reference to the immutable incoming HTTP upgrade request.
    pub fn request(&self) -> &HttpRequest {
        &self.request
    }

    /// Looks up shared application state registered via `App::data`.
    pub fn data<T: Send + Sync + 'static>(&self) -> Option<&T> {
        self.data_storage.get_data::<T>()
    }

    /// Returns `true` if the client has already aborted this upgrade request.
    pub fn is_aborted(&self) -> bool {
        self.is_aborted.load(Ordering::Acquire)
    }

    /// Completes the WebSocket upgrade on the owning Event Loop thread.
    pub fn upgrade(
        mut self,
        ws_key: impl Into<String>,
        ws_protocol: Option<String>,
        ws_extensions: Option<String>,
        user_data: Option<SharedDataStorage>,
    ) -> Result<(), HttpError> {
        self.consumed = true;

        if self.is_aborted.load(Ordering::Acquire) {
            return Err(HttpError::Aborted);
        }

        let ws_key = ws_key.into();
        let ops = Arc::clone(&self.upgrade_ops);
        self.loop_bridge.defer(move || {
            ops.perform_upgrade(ws_key, ws_protocol, ws_extensions, user_data);
        })?;

        Ok(())
    }

    /// Extracts `sec-websocket-key`, `sec-websocket-protocol`, and
    /// `sec-websocket-extensions` from the request and performs the upgrade.
    ///
    /// If `sec-websocket-key` is missing, cleanly rejects the request with
    /// `400 Bad Request` and returns `Err(HttpError::MissingWebSocketKey)`
    /// without panicking.
    pub fn default_upgrade(self) -> Result<(), HttpError> {
        self.accept_with(None)
    }
    pub(crate) fn accept_with(self, data: Option<SharedDataStorage>) -> Result<(), HttpError> {
        let Some(ws_key) = self
            .request()
            .get_header("sec-websocket-key")
            .map(String::from)
        else {
            let _ = self.reject(
                "400 Bad Request",
                Some(b"Missing Sec-WebSocket-Key header".to_vec()),
            );
            return Err(HttpError::MissingWebSocketKey);
        };

        if self
            .request()
            .headers
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case("sec-websocket-key"))
            .count()
            != 1
            || !uwebsockets_rs::http_response::valid_websocket_key(&ws_key)
        {
            let _ = self.reject("400 Bad Request", None);
            return Err(HttpError::InvalidWebSocketKey);
        }
        let ws_protocol = self
            .request()
            .get_header("sec-websocket-protocol")
            .map(String::from);
        let ws_extensions = self
            .request()
            .get_header("sec-websocket-extensions")
            .map(String::from);

        self.upgrade(ws_key, ws_protocol, ws_extensions, data)
    }

    /// Rejects the WebSocket upgrade with an HTTP status line and optional body,
    /// closing the connection and releasing both loop tokens.
    pub fn reject(
        mut self,
        status: impl Into<String>,
        body: Option<Vec<u8>>,
    ) -> Result<(), HttpError> {
        self.consumed = true;

        if self.is_aborted.load(Ordering::Acquire) {
            return Err(HttpError::Aborted);
        }

        let status = status.into();
        let ops = Arc::clone(&self.upgrade_ops);
        self.loop_bridge.defer(move || {
            ops.reject(status, body);
        })?;

        Ok(())
    }
}

impl<const SSL: bool, E: LoopExecutor> Drop for WsUpgrade<SSL, E> {
    fn drop(&mut self) {
        if self.consumed {
            return;
        }
        self.consumed = true;

        if !self.is_aborted.load(Ordering::Acquire) {
            tracing::warn!(
                "async_uws: WsUpgrade dropped without calling upgrade() or reject() for {} {}; sending 500 Internal Server Error",
                self.request.method,
                self.request.url.split('?').next().unwrap_or_default()
            );
        }

        let ops = Arc::clone(&self.upgrade_ops);
        let _ = self.loop_bridge.defer(move || {
            ops.reject("500 Internal Server Error".to_string(), None);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data_storage::DataStorage;
    use crate::loop_bridge::TestLoopExecutor;
    use std::sync::Mutex;

    #[derive(Debug, Default, Clone, PartialEq, Eq)]
    struct RecordedUpgrade {
        upgraded_key: Option<String>,
        upgraded_protocol: Option<String>,
        upgraded_extensions: Option<String>,
        upgrade_count: usize,
        rejected_status: Option<String>,
        rejected_body: Option<Vec<u8>>,
        reject_count: usize,
    }

    struct FakeNativeResponse {
        recorded: Arc<Mutex<RecordedUpgrade>>,
    }

    struct FakeUpgradeContext;

    struct FakeUpgradeOps {
        response_token: LoopToken<FakeNativeResponse>,
        upgrade_ctx_token: LoopToken<FakeUpgradeContext>,
        is_aborted: Arc<AtomicBool>,
    }

    impl UpgradeOps for FakeUpgradeOps {
        fn perform_upgrade(
            &self,
            ws_key: String,
            ws_protocol: Option<String>,
            ws_extensions: Option<String>,
            _user_data: Option<SharedDataStorage>,
        ) {
            if self.is_aborted.load(Ordering::Acquire) {
                let _ = LoopHandleStore::remove(self.response_token);
                let _ = LoopHandleStore::remove(self.upgrade_ctx_token);
                return;
            }
            let response = LoopHandleStore::remove(self.response_token);
            let ctx = LoopHandleStore::remove(self.upgrade_ctx_token);
            let (Some(res), Some(_ctx)) = (response, ctx) else {
                return;
            };
            let mut rec = res.recorded.lock().unwrap();
            rec.upgraded_key = Some(ws_key);
            rec.upgraded_protocol = ws_protocol;
            rec.upgraded_extensions = ws_extensions;
            rec.upgrade_count += 1;
        }

        fn reject(&self, status: String, body: Option<Vec<u8>>) {
            let _ = LoopHandleStore::remove(self.upgrade_ctx_token);
            if self.is_aborted.load(Ordering::Acquire) {
                let _ = LoopHandleStore::remove(self.response_token);
                return;
            }
            let Some(res) = LoopHandleStore::remove(self.response_token) else {
                return;
            };
            let mut rec = res.recorded.lock().unwrap();
            rec.rejected_status = Some(status);
            rec.rejected_body = body;
            rec.reject_count += 1;
        }
    }

    struct TestFixture {
        upgrade: WsUpgrade<false, TestLoopExecutor>,
        recorded: Arc<Mutex<RecordedUpgrade>>,
        is_aborted: Arc<AtomicBool>,
        response_token: LoopToken<FakeNativeResponse>,
        upgrade_ctx_token: LoopToken<FakeUpgradeContext>,
    }

    fn make_request(headers: &[(&str, &str)]) -> HttpRequest {
        HttpRequest {
            headers: headers
                .iter()
                .map(|(k, v)| ((*k).to_string(), v.as_bytes().to_vec()))
                .collect(),
            full_url: "/ws".to_string(),
            url: "/ws".to_string(),
            method: "get".to_string(),
            case_sensitive_method: "GET".to_string(),
            parameters: Vec::new(),
        }
    }

    fn make_fixture(headers: &[(&str, &str)], executor: Arc<TestLoopExecutor>) -> TestFixture {
        let recorded = Arc::new(Mutex::new(RecordedUpgrade::default()));
        let is_aborted = Arc::new(AtomicBool::new(false));
        let response_token = LoopHandleStore::insert(FakeNativeResponse {
            recorded: Arc::clone(&recorded),
        });
        let upgrade_ctx_token = LoopHandleStore::insert(FakeUpgradeContext);

        let ops: Arc<dyn UpgradeOps> = Arc::new(FakeUpgradeOps {
            response_token,
            upgrade_ctx_token,
            is_aborted: Arc::clone(&is_aborted),
        });

        let mut data = DataStorage::new();
        data.add_data("shared-value".to_string());

        let upgrade = WsUpgrade::with_ops(
            make_request(headers),
            data.into(),
            Arc::clone(&is_aborted),
            EventLoopBridge::from_arc(executor),
            ops,
        );

        TestFixture {
            upgrade,
            recorded,
            is_aborted,
            response_token,
            upgrade_ctx_token,
        }
    }

    fn is_stored<T: 'static>(token: LoopToken<T>) -> bool {
        LoopHandleStore::with(token, |_| ()).is_some()
    }

    #[test]
    fn default_upgrade_rejects_malformed_nonce() {
        let executor = Arc::new(TestLoopExecutor::eager());
        let fixture = make_fixture(&[("sec-websocket-key", "abc")], executor);
        assert_eq!(
            fixture.upgrade.default_upgrade(),
            Err(HttpError::InvalidWebSocketKey)
        );
    }

    #[test]
    fn default_upgrade_missing_key_returns_error_and_sends_400_without_panic() {
        let executor = Arc::new(TestLoopExecutor::queued());
        let fixture = make_fixture(&[("host", "localhost")], Arc::clone(&executor));

        assert_eq!(
            fixture.upgrade.data::<String>().map(String::as_str),
            Some("shared-value")
        );

        let result = fixture.upgrade.default_upgrade();
        assert_eq!(result, Err(HttpError::MissingWebSocketKey));

        executor.run_all();

        let rec = fixture.recorded.lock().unwrap();
        assert_eq!(rec.upgrade_count, 0);
        assert_eq!(rec.reject_count, 1);
        assert_eq!(rec.rejected_status.as_deref(), Some("400 Bad Request"));
        assert_eq!(
            rec.rejected_body.as_deref(),
            Some(b"Missing Sec-WebSocket-Key header".as_slice())
        );

        assert!(!is_stored(fixture.response_token));
        assert!(!is_stored(fixture.upgrade_ctx_token));
    }

    #[test]
    fn default_upgrade_with_key_upgrades_and_releases_both_tokens() {
        let executor = Arc::new(TestLoopExecutor::queued());
        let fixture = make_fixture(
            &[
                ("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ=="),
                ("sec-websocket-protocol", "chat"),
                ("sec-websocket-extensions", "permessage-deflate"),
            ],
            Arc::clone(&executor),
        );

        let result = fixture.upgrade.default_upgrade();
        assert_eq!(result, Ok(()));

        executor.run_all();

        let rec = fixture.recorded.lock().unwrap();
        assert_eq!(rec.upgrade_count, 1);
        assert_eq!(rec.reject_count, 0);
        assert_eq!(
            rec.upgraded_key.as_deref(),
            Some("dGhlIHNhbXBsZSBub25jZQ==")
        );
        assert_eq!(rec.upgraded_protocol.as_deref(), Some("chat"));
        assert_eq!(
            rec.upgraded_extensions.as_deref(),
            Some("permessage-deflate")
        );

        assert!(!is_stored(fixture.response_token));
        assert!(!is_stored(fixture.upgrade_ctx_token));
    }

    #[test]
    fn reject_writes_status_body_and_releases_both_tokens() {
        let executor = Arc::new(TestLoopExecutor::queued());
        let fixture = make_fixture(&[("sec-websocket-key", "abc")], Arc::clone(&executor));

        let result = fixture
            .upgrade
            .reject("401 Unauthorized", Some(b"Invalid token".to_vec()));
        assert_eq!(result, Ok(()));

        executor.run_all();

        let rec = fixture.recorded.lock().unwrap();
        assert_eq!(rec.upgrade_count, 0);
        assert_eq!(rec.reject_count, 1);
        assert_eq!(rec.rejected_status.as_deref(), Some("401 Unauthorized"));
        assert_eq!(
            rec.rejected_body.as_deref(),
            Some(b"Invalid token".as_slice())
        );

        assert!(!is_stored(fixture.response_token));
        assert!(!is_stored(fixture.upgrade_ctx_token));
    }

    #[test]
    fn drop_unconsumed_upgrade_cleans_up_both_tokens_and_sends_500() {
        let executor = Arc::new(TestLoopExecutor::queued());
        let fixture = make_fixture(&[("sec-websocket-key", "abc")], Arc::clone(&executor));

        assert!(is_stored(fixture.response_token));
        assert!(is_stored(fixture.upgrade_ctx_token));

        drop(fixture.upgrade);
        executor.run_all();

        let rec = fixture.recorded.lock().unwrap();
        assert_eq!(rec.upgrade_count, 0);
        assert_eq!(rec.reject_count, 1);
        assert_eq!(
            rec.rejected_status.as_deref(),
            Some("500 Internal Server Error")
        );
        assert_eq!(rec.rejected_body, None);

        assert!(!is_stored(fixture.response_token));
        assert!(!is_stored(fixture.upgrade_ctx_token));
    }

    #[test]
    fn drop_aborted_unconsumed_upgrade_cleans_up_tokens_without_responding() {
        let executor = Arc::new(TestLoopExecutor::queued());
        let fixture = make_fixture(&[("sec-websocket-key", "abc")], Arc::clone(&executor));

        fixture.is_aborted.store(true, Ordering::Release);
        assert!(fixture.upgrade.is_aborted());

        drop(fixture.upgrade);
        executor.run_all();

        let rec = fixture.recorded.lock().unwrap();
        assert_eq!(rec.upgrade_count, 0);
        assert_eq!(rec.reject_count, 0);

        assert!(!is_stored(fixture.response_token));
        assert!(!is_stored(fixture.upgrade_ctx_token));
    }
}
