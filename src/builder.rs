//! Configuration-only application builder. Native state is created at bind time.
pub use crate::loop_bridge::DispatchPolicy;
use crate::{
    app::AppStruct,
    data_storage::{DataStorage, SharedDataStorage},
    BodyStream, HttpError, HttpExchange, ServerError, ServerHandle, ServerHarness,
    WebSocketSession, WsError, WsMessage, WsRouteSettings,
};
use bytes::Bytes;
use std::{future::Future, net::SocketAddr, pin::Pin, sync::Arc};
pub use uwebsockets_rs::us_socket_context_options::UsSocketContextOptions as TlsConfig;
pub type WsConfig = WsRouteSettings;
pub type Response = http::Response<Body>;
pub enum Body {
    Full(Bytes),
    Stream(Pin<Box<dyn futures_util::Stream<Item = Bytes> + Send>>),
    SizedStream(u64, Pin<Box<dyn futures_util::Stream<Item = Bytes> + Send>>),
}
impl Body {
    /// Poll until exactly length bytes have been written. A short stream closes the connection.
    pub fn sized_stream(
        length: u64,
        stream: impl futures_util::Stream<Item = Bytes> + Send + 'static,
    ) -> Self {
        Self::SizedStream(length, Box::pin(stream))
    }
    pub fn stream(stream: impl futures_util::Stream<Item = Bytes> + Send + 'static) -> Self {
        Self::Stream(Box::pin(stream))
    }
}
impl Default for Body {
    fn default() -> Self {
        Self::Full(Bytes::new())
    }
}
impl IntoResponse for Body {
    fn into_response(self) -> Response {
        Response::new(self)
    }
}

pub trait IntoResponse {
    fn into_response(self) -> Response;
}
impl IntoResponse for Response {
    fn into_response(self) -> Response {
        self
    }
}
macro_rules! response_body {
    ($($t:ty),*) => { $(impl IntoResponse for $t {
        fn into_response(self) -> Response { Response::new(Body::Full(self.into())) }
    })* };
}
response_body!(Bytes, Vec<u8>, String, &'static str, &'static [u8]);
impl IntoResponse for http::StatusCode {
    fn into_response(self) -> Response {
        let mut res = Response::default();
        *res.status_mut() = self;
        res
    }
}
impl<T: IntoResponse, E: IntoResponse> IntoResponse for Result<T, E> {
    fn into_response(self) -> Response {
        match self {
            Ok(v) => v.into_response(),
            Err(e) => e.into_response(),
        }
    }
}
impl IntoResponse for HttpError {
    fn into_response(self) -> Response {
        match self {
            Self::PayloadTooLarge { .. } => http::StatusCode::PAYLOAD_TOO_LARGE,
            _ => http::StatusCode::INTERNAL_SERVER_ERROR,
        }
        .into_response()
    }
}

pub struct Request {
    pub method: http::Method,
    pub uri: http::Uri,
    pub headers: http::HeaderMap,
    pub parameters: Vec<String>,
    data: SharedDataStorage,
    body: Option<BodyStream>,
    disconnect: CancellationToken,
    shutdown: CancellationToken,
}
impl Request {
    pub async fn cancelled(&self) {
        tokio::select! { _=self.disconnect.cancelled()=>(), _=self.shutdown.cancelled()=>() }
    }
    pub fn data<T: Send + Sync + 'static>(&self) -> Option<&T> {
        self.data.get_data()
    }
    pub fn take_body(&mut self) -> Option<BodyStream> {
        self.body.take()
    }
    pub async fn collect(self) -> Result<Bytes, HttpError> {
        match self.body {
            Some(body) => body.collect().await.map(Bytes::from),
            None => Ok(Bytes::new()),
        }
    }
    fn from_exchange<const SSL: bool>(
        exchange: &mut HttpExchange<SSL>,
        shutdown: CancellationToken,
    ) -> Option<Self> {
        let req = exchange.request();
        let mut headers = http::HeaderMap::new();
        for (name, value) in &req.headers {
            headers.append(
                name.parse::<http::HeaderName>().ok()?,
                http::HeaderValue::from_bytes(value).ok()?,
            );
        }
        Some(Self {
            method: req.case_sensitive_method.parse().ok()?,
            uri: req.full_url.parse().ok()?,
            parameters: req.parameters.clone(),
            headers,
            data: exchange.data_storage.clone(),
            disconnect: exchange.disconnect.clone(),
            shutdown,
            body: exchange.take_body_stream().ok()?,
        })
    }
}

type Task<T> = Pin<Box<dyn Future<Output = T> + Send>>;
type Handler = Arc<dyn Fn(Request) -> Task<Response> + Send + Sync>;
type SocketHandler = Arc<dyn Fn(WebSocket) -> Task<Result<(), WsError>> + Send + Sync>;
pub enum UpgradeDecision {
    Accept(DataStorage),
    Reject(http::StatusCode),
}
impl UpgradeDecision {
    pub fn accept() -> Self {
        Self::Accept(DataStorage::default())
    }
    pub fn data<T: Send + Sync + 'static>(mut self, value: T) -> Self {
        if let Self::Accept(data) = &mut self {
            data.add_data(value);
        }
        self
    }
}
type Authorize =
    Arc<dyn Fn(crate::http_request::HttpRequest) -> Task<UpgradeDecision> + Send + Sync>;
/// An explicit exchange for callers that need control over response timing.
pub enum Exchange {
    Plain(HttpExchange<false>),
    Tls(HttpExchange<true>),
}
type ExchangeHandler = Arc<dyn Fn(Exchange) -> Task<()> + Send + Sync>;
enum Route {
    Exchange(String, ExchangeHandler),
    Http(http::Method, String, Handler),
    Ws(String, SocketHandler, Option<(WsConfig, Authorize)>),
}
#[derive(Clone, Debug)]
pub struct HttpConfig {
    pub max_body_size: usize,
}
impl Default for HttpConfig {
    fn default() -> Self {
        Self {
            max_body_size: 10 * 1024 * 1024,
        }
    }
}
#[derive(Default)]
pub struct App {
    routes: Vec<Route>,
    data: DataStorage,
    tls: Option<TlsConfig>,
    http: HttpConfig,
    ws: WsConfig,
    server: ServerConfig,
}
macro_rules! methods {
    ($($name:ident => $verb:ident),*) => {$(
        pub fn $name<F,Fut,R>(mut self,path: impl Into<String>, f:F) -> Self
        where F: Fn(Request)->Fut + Send + Sync + 'static, Fut: Future<Output=R> + Send + 'static, R: IntoResponse {
            self.routes.push(Route::Http(http::Method::$verb,path.into(),Arc::new(move |req| {
                let fut=f(req);
                Box::pin(async move { fut.await.into_response() })
            })));
            self
        }
    )*};
}
impl App {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn data<T: Send + Sync + 'static>(mut self, data: T) -> Self {
        self.data.add_data(data);
        self
    }
    pub fn tls(mut self, config: TlsConfig) -> Self {
        self.tls = Some(config);
        self
    }
    pub fn server_config(mut self, config: ServerConfig) -> Self {
        self.server = config;
        self
    }
    pub fn http_config(mut self, config: HttpConfig) -> Self {
        self.http = config;
        self
    }
    pub fn ws_config(mut self, config: WsConfig) -> Self {
        self.ws = config;
        self
    }
    methods!(get=>GET,post=>POST,put=>PUT,delete=>DELETE,patch=>PATCH,options=>OPTIONS,trace=>TRACE,connect=>CONNECT);
    pub fn get_exchange<F, Fut>(mut self, path: impl Into<String>, handler: F) -> Self
    where
        F: Fn(Exchange) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        self.routes.push(Route::Exchange(
            path.into(),
            Arc::new(move |e| Box::pin(handler(e))),
        ));
        self
    }
    pub fn ws<F, Fut>(mut self, path: impl Into<String>, f: F) -> Self
    where
        F: Fn(WebSocket) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<(), WsError>> + Send + 'static,
    {
        self.routes.push(Route::Ws(
            path.into(),
            Arc::new(move |ws| Box::pin(f(ws))),
            None,
        ));
        self
    }

    pub fn ws_with_config<A, AF, F, FF>(
        mut self,
        path: impl Into<String>,
        config: WsConfig,
        authorize: A,
        handler: F,
    ) -> Self
    where
        A: Fn(crate::http_request::HttpRequest) -> AF + Send + Sync + 'static,
        AF: Future<Output = UpgradeDecision> + Send + 'static,
        F: Fn(WebSocket) -> FF + Send + Sync + 'static,
        FF: Future<Output = Result<(), WsError>> + Send + 'static,
    {
        self.routes.push(Route::Ws(
            path.into(),
            Arc::new(move |ws| Box::pin(handler(ws))),
            Some((config, Arc::new(move |req| Box::pin(authorize(req))))),
        ));
        self
    }
    pub async fn bind(
        mut self,
        addr: impl tokio::net::ToSocketAddrs,
    ) -> Result<Server, ServerError> {
        let invalid = |cfg: &WsConfig| {
            cfg.inbound_channel_capacity == 0
                || cfg.inbound_channel_capacity > Semaphore::MAX_PERMITS
                || cfg.max_backpressure == 0
                || cfg.max_inbound_bytes == 0
                || cfg.fragment_size == Some(0)
        };
        if invalid(&self.ws)
            || self
                .routes
                .iter()
                .any(|r| matches!(r,Route::Ws(_,_,Some((cfg,_))) if invalid(cfg)))
        {
            return Err(ServerError::InvalidConfig(
                "WebSocket capacities must be positive",
            ));
        }
        for r in &self.routes {
            let path = match r {
                Route::Exchange(p, _) | Route::Http(_, p, _) | Route::Ws(p, ..) => p,
            };
            if path.contains('\0') {
                return Err(ServerError::InvalidConfig("route contains NUL"));
            }
        }
        let addr = tokio::net::lookup_host(addr)
            .await
            .map_err(|_| ServerError::InvalidConfig("invalid bind address"))?
            .next()
            .ok_or(ServerError::InvalidConfig("no bind address"))?;
        let runtime = Runtime::new(self.server.clone())?;
        let rt = runtime.clone();
        let handle = if let Some(tls) = self.tls.take() {
            BoundServer::Tls(
                ServerHarness::spawn_at(tls, addr, move |app| {
                    self.install(app, WebSocket::Tls, Exchange::Tls, rt)
                })
                .await?,
            )
        } else {
            BoundServer::Plain(
                ServerHarness::spawn_at(Default::default(), addr, move |app| {
                    self.install(app, WebSocket::Plain, Exchange::Plain, rt)
                })
                .await?,
            )
        };
        Ok(Server {
            handle: Some(handle),
            runtime,
        })
    }

    fn install<const SSL: bool>(
        self,
        app: &mut AppStruct<SSL>,
        wrap: fn(WebSocketSession<SSL>) -> WebSocket,
        wrap_exchange: fn(HttpExchange<SSL>) -> Exchange,
        runtime: Arc<Runtime>,
    ) {
        app.data_storage = Some(self.data);
        app.runtime = Some(runtime.clone());
        app.native_app
            .limit_connections(runtime.config.max_connections, runtime.connections.clone());
        app.loop_bridge.policy = runtime.config.dispatch_policy;
        app.loop_bridge
            .set_limit(runtime.config.max_pending_dispatches);
        app.max_body_size(self.http.max_body_size);
        for route in self.routes {
            let rt = runtime.clone();
            match route {
                Route::Exchange(path, f) => {
                    app.get(&path, move |exchange| {
                        let rt = rt.clone();
                        let f = f.clone();
                        async move {
                            tokio::select! {
                                _=rt.stop.cancelled()=>(),
                                _=f(wrap_exchange(exchange))=>(),
                            }
                        }
                    });
                }
                Route::Http(method, path, f) => {
                    let handle = move |mut exchange: HttpExchange<SSL>| {
                        let f = f.clone();
                        let rt = rt.clone();
                        async move {
                            let response = match Request::from_exchange(
                                &mut exchange,
                                rt.drain.clone(),
                            ) {
                                Some(request) => {
                                    tokio::select! { _=rt.stop.cancelled()=>return, response=f(request)=>response }
                                }
                                None => http::StatusCode::BAD_REQUEST.into_response(),
                            };
                            exchange.status(response.status().to_string());
                            for (name, value) in response.headers() {
                                // uWS selects framing from the body representation.
                                if name == http::header::CONTENT_LENGTH
                                    || name == http::header::TRANSFER_ENCODING
                                {
                                    continue;
                                }
                                exchange.header_bytes(name.to_string(), value.as_bytes().to_vec());
                            }
                            let result = match response.into_body() {
                                Body::Full(body) => {
                                    exchange.respond(Some(body.into()), false).await
                                }
                                Body::SizedStream(len, stream) => tokio::select! {
                                    _=rt.stop.cancelled()=>return,
                                    result=exchange.stream_body(stream, Some(len))=>result,
                                },
                                Body::Stream(stream) => tokio::select! {
                                    _=rt.stop.cancelled()=>return,
                                    result=exchange.respond_stream(stream)=>result,
                                },
                            };
                            if let Err(error) = result {
                                tracing::debug!(%error,"response interrupted");
                            }
                        }
                    };
                    match method {
                        http::Method::GET => app.get(&path, handle),
                        http::Method::POST => app.post(&path, handle),
                        http::Method::PUT => app.put(&path, handle),
                        http::Method::DELETE => app.delete(&path, handle),
                        http::Method::PATCH => app.patch(&path, handle),
                        http::Method::OPTIONS => app.options(&path, handle),
                        http::Method::TRACE => app.trace(&path, handle),
                        http::Method::CONNECT => app.connect(&path, handle),
                        _ => unreachable!("only registered HTTP methods"),
                    };
                }
                Route::Ws(path, f, options) => {
                    let (config, authorize) = match options {
                        Some((config, auth)) => (config, Some(auth)),
                        None => (self.ws.clone(), None),
                    };
                    let auth_rt = rt.clone();
                    app.ws(
                        &path,
                        config,
                        move |ws| {
                            let f = f.clone();
                            let rt=rt.clone();
                            async move {

                                let sender=ws.sender.clone();
                                let result=tokio::select! {
                                    _=rt.stop.cancelled()=>return,
                                    _=rt.drain.cancelled()=>{let _=sender.close(1001,None).await;return},
                                    result=f(wrap(ws))=>result,
                                };
                                if let Err(err) = result {
                                    tracing::debug!("WebSocket handler: {err}");
                                }
                            }
                        },
                        move |upgrade| {
                            let Some(authorize)=authorize.clone() else {
                                let _=upgrade.default_upgrade();
                                return;
                            };
                            let rt=auth_rt.clone();
                            let disconnected=upgrade.disconnect.clone();
                            let Some(admission)=rt.admit_http(false) else {
                                let _=upgrade.reject("503 Service Unavailable",None);
                                return;
                            };
                            tokio::spawn(async move {
                                let decision=tokio::select!{
                                    _=disconnected.cancelled()=>return,
                                    _=rt.drain.cancelled()=>UpgradeDecision::Reject(http::StatusCode::SERVICE_UNAVAILABLE),
                                    outcome=tokio::time::timeout(rt.config.upgrade_timeout,authorize(upgrade.request().clone()))=>
                                        outcome.unwrap_or(UpgradeDecision::Reject(http::StatusCode::GATEWAY_TIMEOUT)),
                                };
                                drop(admission);
                                match decision {
                                    UpgradeDecision::Accept(data)=>{let _=upgrade.accept_with(Some(Arc::new(data)));},
                                    UpgradeDecision::Reject(status)=>{let _=upgrade.reject(status.to_string(),None);}
                                }
                            });
                        },
                    );
                }
            }
        }
    }
}

/// Data messages are complete. Fragmentation is a transport detail.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Message {
    Text(String),
    Binary(Bytes),
    Ping(Bytes),
    Pong(Bytes),
    Close(i32, Option<String>),
}
impl From<Message> for WsMessage {
    fn from(message: Message) -> Self {
        match message {
            Message::Text(s) => s.into(),
            Message::Binary(b) => WsMessage::from(Vec::from(b)),
            Message::Ping(b) => Self::Ping(Some(b.into())),
            Message::Pong(b) => Self::Pong(Some(b.into())),
            Message::Close(code, reason) => Self::Close(code, reason),
        }
    }
}

pub enum WebSocket {
    Plain(WebSocketSession<false>),
    Tls(WebSocketSession<true>),
}
enum BoundServer {
    Plain(ServerHandle<false>),
    Tls(ServerHandle<true>),
}
macro_rules! both {
    ($value:expr, $item:ident => $call:expr) => {
        match $value {
            Self::Plain($item) => $call,
            Self::Tls($item) => $call,
        }
    };
}
impl Exchange {
    pub fn request(&self) -> &crate::http_request::HttpRequest {
        both!(self,e=>e.request())
    }
    pub fn data<T: Send + Sync + 'static>(&self) -> Option<&T> {
        both!(self,e=>e.data())
    }
    pub fn status(&mut self, status: http::StatusCode) -> &mut Self {
        both!(self,e=>{e.status(status.to_string());});
        self
    }
    pub fn header(
        &mut self,
        key: http::HeaderName,
        value: http::HeaderValue,
    ) -> Result<&mut Self, HttpError> {
        both!(self,e=>{e.header_bytes(key.to_string(),value.as_bytes().to_vec());});
        Ok(self)
    }
    pub async fn read_body(&mut self) -> Result<Option<Vec<u8>>, HttpError> {
        both!(self,e=>e.read_body().await)
    }
    pub async fn respond(self, body: impl Into<Bytes>) -> Result<(), HttpError> {
        let bytes: Bytes = body.into();
        both!(self,e=>e.respond(Some(bytes.into()),false).await)
    }
}
impl WebSocket {
    pub fn connection_data<T: Send + Sync + 'static>(&self) -> Option<&T> {
        both!(self,ws=>ws.connection_data())
    }
    pub async fn recv(&mut self) -> Option<Message> {
        use crate::uwebsockets_rs::Opcode;
        let msg = both!(self,ws=>ws.recv().await)?;
        Some(match msg {
            WsMessage::Message(data, Opcode::Text) => match String::from_utf8(data) {
                Ok(s) => Message::Text(s),
                Err(_) => {
                    let _ = self.close(1007, None).await;
                    return None;
                }
            },
            WsMessage::Message(data, Opcode::Binary) => Message::Binary(data.into()),
            WsMessage::Ping(b) => Message::Ping(b.unwrap_or_default().into()),
            WsMessage::Pong(b) => Message::Pong(b.unwrap_or_default().into()),
            WsMessage::Close(code, reason) => Message::Close(code, reason),
            _ => {
                let _ = self.close(1002, None).await;
                return None;
            }
        })
    }
    pub async fn send(&self, msg: Message) -> Result<(), WsError> {
        both!(self,ws=>ws.send(msg.into()).await)
    }
    pub async fn flush(&self) -> Result<(), WsError> {
        both!(self,ws=>ws.sender.flush().await)
    }
    pub async fn try_send(&self, msg: Message) -> Result<(), WsError> {
        both!(self,ws=>ws.sender.try_send(msg.into()).await)
    }
    pub async fn send_stream(
        &self,
        chunks: tokio::sync::mpsc::Receiver<Bytes>,
    ) -> Result<(), WsError> {
        both!(self,ws=>ws.sender.send_stream(chunks).await)
    }
    pub async fn close(&self, code: i32, reason: Option<&str>) -> Result<(), WsError> {
        both!(self,ws=>ws.close(code,reason).await)
    }
    pub fn data<T: Send + Sync + 'static>(&self) -> Option<&T> {
        both!(self,ws=>ws.data())
    }
}
impl BoundServer {
    async fn shutdown(self) -> Result<(), ServerError> {
        both!(self,s=>s.shutdown().await)
    }
}
use std::{
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};
use tokio::sync::Semaphore;
use tokio_util::{sync::CancellationToken, task::TaskTracker};

#[derive(Clone, Debug)]
pub struct ServerConfig {
    pub max_connections: usize,
    pub max_http_handlers: usize,
    pub max_pending_dispatches: usize,
    pub dispatch_policy: DispatchPolicy,
    /// Combined reservations for active HTTP body channels and socket queues.
    pub max_queue_bytes: usize,
    pub max_ws_handlers: usize,
    pub shutdown_timeout: Duration,
    pub upgrade_timeout: Duration,
}
impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            max_connections: 8192,
            max_http_handlers: 1024,
            max_pending_dispatches: 4096,
            dispatch_policy: DispatchPolicy::Wait,
            max_queue_bytes: 512 * 1024 * 1024,
            max_ws_handlers: 4096,
            shutdown_timeout: Duration::from_secs(5),
            upgrade_timeout: Duration::from_secs(10),
        }
    }
}
#[derive(Clone, Debug)]
pub struct ServerStats {
    pub active_connections: usize,
    pub rejected_connections: usize,
    pub active_http_handlers: usize,
    pub active_ws_handlers: usize,
    pub rejected_requests: u64,
    pub reserved_queue_bytes: usize,
    pub body_pauses: u64,
    pub body_resumes: u64,
    pub aborted_requests: u64,
    pub ws_drains: u64,
    pub closed_websockets: u64,
}
#[derive(Default)]
pub(crate) struct Counters {
    pub pauses: AtomicU64,
    pub resumes: AtomicU64,
    pub aborted: AtomicU64,
    pub drains: AtomicU64,
    pub closed: AtomicU64,
}
pub(crate) struct Runtime {
    counters: Arc<Counters>,
    config: ServerConfig,
    connections: Arc<uwebsockets_rs::app::ConnectionStats>,
    http: Arc<Semaphore>,
    sockets: Arc<Semaphore>,
    bytes: Arc<Semaphore>,
    rejected: AtomicU64,
    drain: CancellationToken,
    stop: CancellationToken,
    tasks: TaskTracker,
}
pub(crate) struct Reservation {
    pub counters: Arc<Counters>,
    _slot: tokio::sync::OwnedSemaphorePermit,
    _bytes: tokio::sync::OwnedSemaphorePermit,
}
type Admission = (
    Arc<Reservation>,
    tokio_util::task::task_tracker::TaskTrackerToken,
);

impl Runtime {
    fn admit(&self, slots: &Arc<Semaphore>, bytes: usize) -> Option<Admission> {
        let task = self.tasks.token();
        let reserve = || {
            if self.drain.is_cancelled() {
                return None;
            }
            let slot = slots.clone().try_acquire_owned().ok()?;
            let bytes = self
                .bytes
                .clone()
                .try_acquire_many_owned(bytes.try_into().ok()?)
                .ok()?;
            Some((
                Arc::new(Reservation {
                    counters: self.counters.clone(),
                    _slot: slot,
                    _bytes: bytes,
                }),
                task,
            ))
        };
        let admission = reserve();
        if admission.is_none() {
            self.rejected.fetch_add(1, Ordering::Relaxed);
        }
        admission
    }

    pub(crate) fn admit_ws(&self, bytes: usize) -> Option<Admission> {
        self.admit(&self.sockets, bytes)
    }

    pub(crate) fn admit_http(&self, upload: bool) -> Option<Admission> {
        // Reserve room for one final native read after the pause threshold.
        self.admit(
            &self.http,
            if upload {
                crate::http_exchange::MAX_BUFFERED_UPLOAD + 64 * 1024
            } else {
                256 * 1024
            },
        )
    }

    fn new(config: ServerConfig) -> Result<Arc<Self>, ServerError> {
        if [
            config.max_connections,
            config.max_http_handlers,
            config.max_ws_handlers,
            config.max_pending_dispatches,
            config.max_queue_bytes,
        ]
        .iter()
        .any(|n| !(1..=Semaphore::MAX_PERMITS).contains(n))
        {
            return Err(ServerError::InvalidConfig(
                "server limits outside semaphore range",
            ));
        }
        Ok(Arc::new(Self {
            connections: Default::default(),
            counters: Default::default(),
            http: Arc::new(Semaphore::new(config.max_http_handlers)),
            sockets: Arc::new(Semaphore::new(config.max_ws_handlers)),
            bytes: Arc::new(Semaphore::new(config.max_queue_bytes)),
            rejected: AtomicU64::default(),
            drain: CancellationToken::new(),
            stop: CancellationToken::new(),
            tasks: TaskTracker::new(),
            config,
        }))
    }
}
pub struct Server {
    handle: Option<BoundServer>,
    runtime: Arc<Runtime>,
}
impl Drop for Server {
    fn drop(&mut self) {
        self.runtime.drain.cancel();
        self.runtime.stop.cancel();
    }
}
impl Server {
    pub fn stats(&self) -> ServerStats {
        let rt = &self.runtime;
        ServerStats {
            body_pauses: rt.counters.pauses.load(Ordering::Relaxed),
            body_resumes: rt.counters.resumes.load(Ordering::Relaxed),
            aborted_requests: rt.counters.aborted.load(Ordering::Relaxed),
            ws_drains: rt.counters.drains.load(Ordering::Relaxed),
            closed_websockets: rt.counters.closed.load(Ordering::Relaxed),
            active_connections: rt.connections.active(),
            rejected_connections: rt.connections.rejected(),
            active_http_handlers: rt.config.max_http_handlers - rt.http.available_permits(),
            active_ws_handlers: rt.config.max_ws_handlers - rt.sockets.available_permits(),
            rejected_requests: rt.rejected.load(Ordering::Relaxed),
            reserved_queue_bytes: rt.config.max_queue_bytes - rt.bytes.available_permits(),
        }
    }
    pub fn local_addr(&self) -> SocketAddr {
        match self.handle.as_ref().expect("bound server") {
            BoundServer::Plain(s) => s.local_addr(),
            BoundServer::Tls(s) => s.local_addr(),
        }
    }
    pub async fn shutdown(self) -> Result<(), ServerError> {
        let timeout = self.runtime.config.shutdown_timeout;
        self.shutdown_with_timeout(timeout).await
    }
    pub async fn shutdown_with_timeout(mut self, deadline: Duration) -> Result<(), ServerError> {
        let handle = self.handle.take().expect("bound server");
        match &handle {
            BoundServer::Plain(s) => s.stop_accepting(),
            BoundServer::Tls(s) => s.stop_accepting(),
        }
        self.runtime.drain.cancel();
        self.runtime.tasks.close();
        let _ = tokio::time::timeout(deadline, self.runtime.tasks.wait()).await;
        self.runtime.stop.cancel();
        handle.shutdown().await
    }
    pub async fn abort(mut self) -> Result<(), ServerError> {
        self.runtime.stop.cancel();
        self.handle.take().expect("bound server").shutdown().await
    }
}
