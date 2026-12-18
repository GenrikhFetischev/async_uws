//! Dedicated OS-thread Event Loop harness and graceful shutdown handle.
//!
//! [`ServerHarness::spawn`] runs a `uWebSockets` Event Loop on a dedicated
//! `"uws-event-loop"` OS thread so it never blocks a Tokio worker thread,
//! supports ephemeral port `0` binding, and returns a [`ServerHandle`] for
//! inspecting the bound address and coordinating clean loop-deferred shutdown.

use std::cell::Cell;
use std::fmt;
use std::net::SocketAddr;
use std::rc::Rc;
use std::thread::JoinHandle;

use tokio::sync::oneshot;
use uwebsockets_rs::app::NativeApp;
use uwebsockets_rs::listen_socket::ListenSocket;
use uwebsockets_rs::us_socket_context_options::UsSocketContextOptions;
use uwebsockets_rs::UwsError;

use crate::app::AppStruct;
use crate::loop_bridge::{EventLoopBridge, LoopHandleStore, LoopToken};

/// Errors returned while starting or shutting down a server via [`ServerHarness`].
#[derive(Debug)]
pub enum ServerError {
    /// Constructing the underlying `uWebSockets` application failed.
    AppCreation(UwsError),
    /// Spawning the dedicated Event Loop OS thread failed.
    ThreadSpawn(std::io::Error),
    InvalidConfig(&'static str),
    /// Binding the listen socket on the requested port failed.
    BindFailed {
        port: u16,
    },
    /// The Event Loop thread exited before reporting startup completion.
    StartupFailed,
    /// Coordinating shutdown or joining the Event Loop thread failed.
    ShutdownFailed,
    /// The dedicated Event Loop OS thread panicked.
    ThreadPanicked,
}

impl fmt::Display for ServerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AppCreation(err) => write!(f, "failed to create uWebSockets app: {err}"),
            Self::InvalidConfig(msg) => write!(f, "invalid configuration: {msg}"),
            Self::ThreadSpawn(err) => {
                write!(f, "failed to spawn uWebSockets event loop thread: {err}")
            }
            Self::BindFailed { port } => {
                write!(f, "failed to bind uWebSockets server on port {port}")
            }
            Self::StartupFailed => {
                write!(f, "uWebSockets event loop exited before startup completed")
            }
            Self::ShutdownFailed => write!(f, "failed to shut down uWebSockets event loop"),
            Self::ThreadPanicked => write!(f, "uWebSockets event loop thread panicked"),
        }
    }
}

impl std::error::Error for ServerError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::AppCreation(err) => Some(err),
            Self::ThreadSpawn(err) => Some(err),
            Self::InvalidConfig(_)
            | Self::BindFailed { .. }
            | Self::StartupFailed
            | Self::ShutdownFailed
            | Self::ThreadPanicked => None,
        }
    }
}

impl From<UwsError> for ServerError {
    fn from(err: UwsError) -> Self {
        Self::AppCreation(err)
    }
}

/// Launches a `uWebSockets` Event Loop on a dedicated OS thread.
pub struct ServerHarness;

impl ServerHarness {
    /// Spawns a dedicated `"uws-event-loop"` OS thread, builds and configures
    /// an [`AppStruct<SSL>`], binds it to `port` (pass `0` for an OS-assigned
    /// ephemeral port), and resolves once listening succeeds or fails.
    ///
    /// Must be called from within a Tokio runtime; the current runtime handle
    /// is entered on the Event Loop thread so `tokio::spawn` inside route and
    /// WebSocket callbacks works seamlessly.
    pub async fn spawn<const SSL: bool, F>(
        config: UsSocketContextOptions,
        port: u16,
        configure: F,
    ) -> Result<ServerHandle<SSL>, ServerError>
    where
        F: FnOnce(&mut AppStruct<SSL>) + Send + 'static,
    {
        Self::spawn_at(config, SocketAddr::from(([127, 0, 0, 1], port)), configure).await
    }

    pub async fn spawn_at<const SSL: bool, F>(
        config: UsSocketContextOptions,
        addr: SocketAddr,
        configure: F,
    ) -> Result<ServerHandle<SSL>, ServerError>
    where
        F: FnOnce(&mut AppStruct<SSL>) + Send + 'static,
    {
        let port = addr.port();
        let rt_handle = tokio::runtime::Handle::current();
        let (startup_tx, startup_rx) = oneshot::channel::<Result<ServerHandle<SSL>, ServerError>>();

        let join_handle = std::thread::Builder::new()
            .name("uws-event-loop".to_string())
            .spawn(move || {
                // Enter the caller's Tokio runtime so `tokio::spawn` inside
                // synchronous uWS route and WebSocket callbacks works on this
                // dedicated OS thread.
                let _rt_guard = rt_handle.enter();
                let _scope = LoopHandleStore::enter();

                let mut app = match AppStruct::<SSL>::new(config, None) {
                    Ok(app) => app,
                    Err(err) => {
                        let _ = startup_tx.send(Err(ServerError::AppCreation(err)));
                        return;
                    }
                };

                configure(&mut app);

                let loop_bridge = app.loop_bridge();
                let app_token = LoopHandleStore::insert(app.native_app_handle());
                let should_run = Rc::new(Cell::new(false));
                let should_run_cb = Rc::clone(&should_run);
                let loop_bridge_cb = loop_bridge.clone();

                app.listen_addr(
                    addr,
                    Some(move |listen_socket: Option<ListenSocket>| {
                        if let Some(listen_socket) = listen_socket {
                            // Even an immediately closed listener needs one loop pass:
                            // uSockets frees closed polls in its post-iteration callback.
                            should_run_cb.set(true);
                            if let Some(bound_port) = listen_socket.local_port() {
                                let listen_token = LoopHandleStore::insert(listen_socket);
                                let ready = ServerHandle::<SSL> {
                                    join_handle: None,
                                    shutdown_sent: false,
                                    addr: SocketAddr::new(addr.ip(), bound_port),
                                    loop_bridge: loop_bridge_cb,
                                    app_token,
                                    listen_token,
                                };
                                // The value in the channel owns shutdown, even before the
                                // receiving future polls again. On failed delivery, close inline.
                                match startup_tx.send(Ok(ready)) {
                                    Ok(()) => {}
                                    Err(Ok(mut handle)) => {
                                        handle.shutdown_sent = true;
                                        if let Some(ls) = LoopHandleStore::remove(listen_token) {
                                            ls.close();
                                        }
                                    }
                                    Err(Err(_)) => unreachable!(),
                                }
                            } else {
                                listen_socket.close();
                                let _ = startup_tx.send(Err(ServerError::BindFailed { port }));
                            }
                        } else {
                            let _ = startup_tx.send(Err(ServerError::BindFailed { port }));
                        }
                    }),
                );

                if should_run.get() {
                    app.run();
                } else {
                    loop_bridge.mark_closed();
                    LoopHandleStore::clear_all();
                }
            })
            .map_err(ServerError::ThreadSpawn)?;

        match startup_rx.await {
            Ok(Ok(mut ready)) => {
                ready.join_handle = Some(join_handle);
                Ok(ready)
            }
            Ok(Err(err)) => {
                let _ = tokio::task::spawn_blocking(move || join_handle.join()).await;
                Err(err)
            }
            Err(_) => {
                let join_res = tokio::task::spawn_blocking(move || join_handle.join()).await;
                match join_res {
                    Ok(Err(_)) => Err(ServerError::ThreadPanicked),
                    _ => Err(ServerError::StartupFailed),
                }
            }
        }
    }
}

/// Handle to a running server spawned by [`ServerHarness::spawn`].
///
/// Dropping a `ServerHandle` without calling [`ServerHandle::shutdown`]
/// triggers best-effort loop-deferred shutdown so leaked servers do not hang
/// process exit or tests.
pub struct ServerHandle<const SSL: bool> {
    addr: SocketAddr,
    loop_bridge: EventLoopBridge,
    app_token: LoopToken<NativeApp>,
    listen_token: LoopToken<ListenSocket>,
    join_handle: Option<JoinHandle<()>>,
    shutdown_sent: bool,
}

impl<const SSL: bool> fmt::Debug for ServerHandle<SSL> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ServerHandle")
            .field("ssl", &SSL)
            .field("addr", &self.addr)
            .field("shutdown_sent", &self.shutdown_sent)
            .finish()
    }
}

impl<const SSL: bool> ServerHandle<SSL> {
    /// Returns the local TCP port the server is bound to.
    pub fn port(&self) -> u16 {
        self.addr.port()
    }

    /// Returns the bound socket address for this server.
    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    /// Alias for [`Self::local_addr`].
    pub fn addr(&self) -> SocketAddr {
        self.local_addr()
    }

    /// Schedules loop-deferred closure of the listen socket and application,
    /// then asynchronously joins the dedicated Event Loop OS thread without
    /// blocking a Tokio worker thread.
    pub async fn shutdown(mut self) -> Result<(), ServerError> {
        self.shutdown_sent = true;
        self.request_shutdown();

        if let Some(handle) = self.join_handle.take() {
            let join_result = tokio::task::spawn_blocking(move || handle.join())
                .await
                .map_err(|_| ServerError::ShutdownFailed)?;

            if join_result.is_err() {
                return Err(ServerError::ThreadPanicked);
            }
        }

        Ok(())
    }

    pub(crate) fn stop_accepting(&self) {
        let _ = self.loop_bridge.close_listen_socket(self.listen_token);
    }

    fn request_shutdown(&self) {
        let _ = self.loop_bridge.close_listen_socket(self.listen_token);
        let _ = self.loop_bridge.close_app(self.app_token);
    }
}

impl<const SSL: bool> Drop for ServerHandle<SSL> {
    fn drop(&mut self) {
        if !self.shutdown_sent {
            self.shutdown_sent = true;
            self.request_shutdown();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr};
    use std::time::Duration;

    use tokio::time::timeout;
    use uwebsockets_rs::us_socket_context_options::UsSocketContextOptions;

    use super::*;

    #[test]
    fn server_handle_is_send() {
        fn assert_send<T: Send>() {}
        assert_send::<ServerHandle<false>>();
        assert_send::<ServerHandle<true>>();
    }

    #[tokio::test]
    async fn cancelling_startup_either_side_of_readiness_drops_app() {
        use std::{
            future::Future,
            sync::Arc,
            task::{Context, Wake, Waker},
        };
        struct Ready(tokio::sync::Notify);
        impl Wake for Ready {
            fn wake(self: Arc<Self>) {
                self.0.notify_one();
            }
        }
        for cancel_early in [true, false] {
            let (release, gate) = std::sync::mpsc::channel();
            let (dropped, done) = oneshot::channel::<()>();
            let signal = Arc::new(Ready(tokio::sync::Notify::new()));
            let waker = Waker::from(signal.clone());
            let mut start = Box::pin(ServerHarness::spawn::<false, _>(
                Default::default(),
                0,
                move |app| {
                    app.get("/", move |_| {
                        let _keep_alive = &dropped;
                        async {}
                    });
                    gate.recv_timeout(Duration::from_secs(3)).unwrap();
                },
            ));
            assert!(start
                .as_mut()
                .poll(&mut Context::from_waker(&waker))
                .is_pending());
            if cancel_early {
                drop(start);
                release.send(()).unwrap();
            } else {
                release.send(()).unwrap();
                timeout(Duration::from_secs(3), signal.0.notified())
                    .await
                    .unwrap();
                drop(start);
            }
            // The route owns the sender until app destruction.
            assert!(timeout(Duration::from_secs(3), done)
                .await
                .unwrap()
                .is_err());
        }
    }

    #[tokio::test]
    async fn spawn_ephemeral_port_and_graceful_shutdown() {
        let handle = ServerHarness::spawn::<false, _>(UsSocketContextOptions::default(), 0, |_| {})
            .await
            .expect("spawning plain server on ephemeral port 0 should succeed");

        let port = handle.port();
        assert!(port > 0, "expected OS-assigned non-zero ephemeral port");
        let expected_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
        assert_eq!(handle.local_addr(), expected_addr);
        assert_eq!(handle.addr(), expected_addr);

        timeout(Duration::from_secs(1), handle.shutdown())
            .await
            .expect("shutdown should complete within 1s")
            .expect("shutdown should succeed cleanly");
    }

    #[tokio::test]
    async fn invalid_tls_config_returns_app_creation_error() {
        let invalid_nul = UsSocketContextOptions {
            key_file_name: Some(String::from("bad\0key.pem")),
            ..Default::default()
        };
        let err = ServerHarness::spawn::<true, _>(invalid_nul, 0, |_| {})
            .await
            .expect_err("interior NUL in key_file_name should fail app creation");
        assert!(
            matches!(err, ServerError::AppCreation(UwsError::InteriorNul(_))),
            "unexpected error: {err:?}"
        );

        let missing_cert = UsSocketContextOptions {
            key_file_name: Some(String::from("/nonexistent/path/to/key.pem")),
            cert_file_name: Some(String::from("/nonexistent/path/to/cert.pem")),
            ..Default::default()
        };
        let err = ServerHarness::spawn::<true, _>(missing_cert, 0, |_| {})
            .await
            .expect_err("nonexistent TLS cert/key files should fail app creation");
        assert!(
            matches!(err, ServerError::AppCreation(UwsError::AppCreationFailed)),
            "unexpected error: {err:?}"
        );
    }

    #[tokio::test]
    async fn dropping_server_handle_without_shutdown_cleans_up_without_hanging() {
        let handle = ServerHarness::spawn::<false, _>(UsSocketContextOptions::default(), 0, |_| {})
            .await
            .expect("spawning server should succeed");
        assert!(handle.port() > 0);
        drop(handle);

        // Spawn and cleanly shut down another server afterwards to confirm the
        // runtime and process remain completely healthy.
        let second = ServerHarness::spawn::<false, _>(UsSocketContextOptions::default(), 0, |_| {})
            .await
            .expect("spawning second server should succeed");
        assert!(second.port() > 0);
        timeout(Duration::from_secs(1), second.shutdown())
            .await
            .expect("second server shutdown should complete within 1s")
            .expect("second server shutdown should succeed");
    }
}
