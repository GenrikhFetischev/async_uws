use std::future::Future;
use std::sync::Arc;

use tokio::sync::oneshot::Receiver;
use uwebsockets_rs::app::{Application, NativeApp};
use uwebsockets_rs::http_request::HttpRequest as SyncHttpRequest;
use uwebsockets_rs::http_response::HttpResponseStruct;
use uwebsockets_rs::listen_socket::ListenSocket;
use uwebsockets_rs::us_socket_context_options::UsSocketContextOptions;
use uwebsockets_rs::uws_loop::get_loop;
use uwebsockets_rs::UwsError;

use crate::data_storage::{DataStorage, SharedDataStorage};
use crate::http_exchange::{HttpExchange, DEFAULT_MAX_BODY_SIZE};
use crate::http_request::HttpRequest;
use crate::loop_bridge::{EventLoopBridge, LoopHandleStore};
use crate::ws_session::{build_ws_behavior, WebSocketSession, WsRouteSettings};
use crate::ws_upgrade::WsUpgrade;

pub type App = AppStruct<false>;
pub type AppSSL = AppStruct<true>;

pub struct AppStruct<const SSL: bool> {
    pub(crate) data_storage: Option<DataStorage>,
    global_data_storage: Option<SharedDataStorage>,
    pub(crate) runtime: Option<Arc<crate::builder::Runtime>>,
    pub(crate) loop_bridge: EventLoopBridge,
    pub(crate) native_app: Application<SSL>,
    shutdown_stream: Option<Receiver<()>>,
    max_body_size: usize,
}

macro_rules! routes {
    ($($method:ident),*) => {$(
        pub fn $method<T,W>(&mut self, pattern:&str, handler:T)->&mut Self
        where T: Fn(HttpExchange<SSL>)->W+Send+Sync+'static, W: Future<Output=()>+Send+'static {
            let handler = wrap_http_handler(handler,self.loop_bridge.clone(),self.get_shared_data_storage(),self.max_body_size,self.runtime.clone());
            self.native_app.$method(pattern,handler);
            self
        }
    )*};
}

impl<const SSL: bool> AppStruct<SSL> {
    pub fn new(
        sockets_config: UsSocketContextOptions,
        shutdown_stream: Option<Receiver<()>>,
    ) -> Result<Self, UwsError> {
        let uws_loop = get_loop();
        let loop_bridge = EventLoopBridge::from_uws_loop(uws_loop);
        let native_app = Application::<SSL>::new(sockets_config)?;
        Ok(AppStruct {
            data_storage: Some(Default::default()),
            global_data_storage: Default::default(),
            runtime: None,
            loop_bridge,
            native_app,
            shutdown_stream,
            max_body_size: DEFAULT_MAX_BODY_SIZE,
        })
    }

    pub(crate) fn loop_bridge(&self) -> EventLoopBridge {
        self.loop_bridge.clone()
    }

    pub(crate) fn native_app_handle(&self) -> NativeApp {
        self.native_app.get_native_app()
    }

    /// Configures the maximum request body size (in bytes) accepted by
    /// [`BodyStream`](crate::http_exchange::BodyStream) for subsequent routes.
    ///
    /// Defaults to [`DEFAULT_MAX_BODY_SIZE`] (10 MiB).
    pub fn max_body_size(&mut self, bytes: usize) -> &mut Self {
        self.max_body_size = bytes;
        self
    }

    pub fn data<T>(&mut self, data: T) -> &mut Self
    where
        T: Sync + Send + 'static,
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
        T: (Fn(WebSocketSession<SSL>) -> W) + 'static + Send + Sync + Clone,
        W: Future<Output = ()> + 'static + Send,
        U: Fn(WsUpgrade<SSL>) + 'static + Send + Sync + Clone,
    {
        let ws_behavior = build_ws_behavior(
            route_settings,
            self.loop_bridge.clone(),
            connection_handler,
            upgrade_hook,
            self.runtime.clone(),
            self.get_shared_data_storage(),
        );
        self.native_app.ws(pattern, ws_behavior);
        self
    }

    routes!(get, post, patch, delete, options, put, trace, connect, any);

    pub fn run(&mut self) {
        self.native_app.run();
        self.loop_bridge.mark_closed();
        LoopHandleStore::clear_all();
    }

    pub(crate) fn listen_addr(
        &mut self,
        addr: std::net::SocketAddr,
        handler: Option<impl FnOnce(Option<ListenSocket>) + Unpin + 'static>,
    ) {
        self.native_app.listen_addr(addr, handler);
    }

    pub fn listen(
        &mut self,
        port: u16,
        handler: Option<impl FnOnce(Option<ListenSocket>) + Unpin + 'static>,
    ) -> &mut Self {
        if let Some(shutdown_stream) = self.shutdown_stream.take() {
            let app_token = LoopHandleStore::insert(self.native_app.get_native_app());
            let loop_bridge = self.loop_bridge.clone();
            tokio::spawn(async move {
                let _ = shutdown_stream.await;
                let _ = loop_bridge.close_app(app_token);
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
    max_body_size: usize,
    runtime: Option<Arc<crate::builder::Runtime>>,
) -> Box<dyn Fn(HttpResponseStruct<SSL>, SyncHttpRequest)>
where
    T: (Fn(HttpExchange<SSL>) -> R) + 'static + Send + Sync,
    R: Future<Output = ()> + 'static + Send,
{
    let handler = Arc::new(handler);

    let handler = move |res: HttpResponseStruct<SSL>, mut req: SyncHttpRequest| {
        let data_storage = data_storage.clone();
        let loop_bridge = loop_bridge.clone();
        let handler = Arc::clone(&handler);

        if req
            .get_header("content-length")
            .and_then(Result::ok)
            .and_then(|v| v.trim().parse::<u64>().ok())
            .is_some_and(|len| len > max_body_size as u64)
        {
            res.write_status("413 Payload Too Large");
            res.end(None, true);
            return;
        }
        let async_http_request = HttpRequest::from(&mut req);
        let admission = if let Some(rt) = &runtime {
            let Some(permit) = rt.admit_http(async_http_request.expects_body()) else {
                res.write_status("503 Service Unavailable");
                res.end(None, true);
                return;
            };
            Some(permit)
        } else {
            None
        };
        let exchange = HttpExchange::from_native(
            res,
            async_http_request,
            data_storage,
            loop_bridge,
            max_body_size,
            admission.as_ref().map(|(r, _)| r.clone()),
        );

        tokio::spawn(async move {
            let _admission = admission;
            handler(exchange).await;
        });
    };
    Box::new(handler)
}
