#[cfg(feature = "tls")]
use std::path::PathBuf;
#[cfg(feature = "tls")]
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(feature = "tls")]
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_uws::uwebsockets_rs::UsSocketContextOptions;
use async_uws::{ServerHarness, WsMessage, WsRouteSettings};
use futures_util::{SinkExt, StreamExt};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
#[cfg(feature = "tls")]
use tokio::sync::{oneshot, Mutex};
use tokio::time::timeout;
#[cfg(feature = "tls")]
use tokio_rustls::rustls::pki_types::ServerName;
#[cfg(feature = "tls")]
use tokio_rustls::rustls::{ClientConfig, RootCertStore};
#[cfg(feature = "tls")]
use tokio_rustls::TlsConnector;
#[cfg(feature = "tls")]
use tokio_tungstenite::client_async;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message;

const TEST_TIMEOUT: Duration = Duration::from_secs(10);

#[cfg(feature = "tls")]
struct TempDirGuard(PathBuf);

#[cfg(feature = "tls")]
impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[tokio::test]
async fn concurrent_http_and_ws_storm_then_graceful_shutdown() {
    let handle = ServerHarness::spawn::<false, _>(UsSocketContextOptions::default(), 0, |app| {
        app.get("/ping", |exchange| async move {
            let url = exchange.request().full_url.clone();
            let _ = exchange.respond(Some(url.into_bytes()), true).await;
        });

        app.ws(
            "/ws",
            WsRouteSettings::default(),
            |mut session| async move {
                while let Some(msg) = session.recv().await {
                    match msg {
                        WsMessage::Message(payload, opcode) => {
                            if session
                                .send(WsMessage::Message(payload, opcode))
                                .await
                                .is_err()
                            {
                                break;
                            }
                        }
                        WsMessage::Close(_, _) => break,
                        _ => {}
                    }
                }
            },
            |upgrade| {
                let _ = upgrade.default_upgrade();
            },
        );
    })
    .await
    .expect("server spawn should succeed");

    let addr = handle.addr();

    // Spawn 20 concurrent HTTP requests.
    let mut http_tasks = Vec::with_capacity(20);
    for idx in 0..20usize {
        http_tasks.push(tokio::spawn(async move {
            let mut stream = timeout(TEST_TIMEOUT, TcpStream::connect(addr))
                .await
                .expect("HTTP connect timed out")
                .expect("HTTP connect failed");

            let path = format!("/ping?id={idx}");
            let req =
                format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
            stream.write_all(req.as_bytes()).await.unwrap();
            stream.flush().await.unwrap();

            let mut buf = Vec::new();
            timeout(TEST_TIMEOUT, stream.read_to_end(&mut buf))
                .await
                .expect("HTTP read timed out")
                .expect("HTTP read failed");

            let text = String::from_utf8(buf).expect("HTTP response should be UTF-8");
            assert!(
                text.starts_with("HTTP/1.1 200 OK\r\n"),
                "HTTP task {idx} got unexpected status: {text:?}"
            );
            assert!(
                text.ends_with(&path),
                "HTTP task {idx} expected body ending with {path:?}, got {text:?}"
            );
        }));
    }

    // Spawn 10 concurrent WebSocket connections.
    let mut ws_tasks = Vec::with_capacity(10);
    for idx in 0..10usize {
        ws_tasks.push(tokio::spawn(async move {
            let url = format!("ws://{addr}/ws");
            let (mut ws, _) = timeout(TEST_TIMEOUT, connect_async(&url))
                .await
                .expect("WS connect timed out")
                .expect("WS connect failed");

            let expected = format!("storm-msg-{idx}");
            ws.send(Message::Text(expected.clone()))
                .await
                .expect("WS send failed");

            let reply = timeout(TEST_TIMEOUT, ws.next())
                .await
                .expect("WS reply timed out")
                .expect("WS stream ended")
                .expect("WS frame error");
            assert_eq!(reply, Message::Text(expected));

            // Keep half the connections open during shutdown to verify active
            // connections do not block graceful shutdown; close the other half.
            if idx.is_multiple_of(2) {
                let _ = ws.close(None).await;
                None
            } else {
                Some(ws)
            }
        }));
    }

    for task in http_tasks {
        task.await.expect("HTTP task panicked");
    }

    let mut held_sockets = Vec::new();
    for task in ws_tasks {
        if let Some(ws) = task.await.expect("WS task panicked") {
            held_sockets.push(ws);
        }
    }

    let shutdown_start = Instant::now();
    timeout(Duration::from_secs(1), handle.shutdown())
        .await
        .expect("graceful shutdown must complete within 1s")
        .expect("graceful shutdown should succeed");
    assert!(
        shutdown_start.elapsed() < Duration::from_secs(1),
        "shutdown took {:?}",
        shutdown_start.elapsed()
    );

    drop(held_sockets);
}

#[cfg(feature = "tls")]
struct EphemeralTlsFixture {
    _cleanup_guard: TempDirGuard,
    server_options: UsSocketContextOptions,
    client_connector: TlsConnector,
}

#[cfg(feature = "tls")]
fn create_ephemeral_tls_fixture() -> EphemeralTlsFixture {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let unique_id = COUNTER.fetch_add(1, Ordering::Relaxed);
    let temp_dir = std::env::temp_dir().join(format!(
        "async_uws_tls_test_{}_{}",
        std::process::id(),
        unique_id
    ));
    std::fs::create_dir_all(&temp_dir).expect("create temp dir for TLS certs");
    let cleanup_guard = TempDirGuard(temp_dir.clone());

    let certified =
        rcgen::generate_simple_self_signed(vec!["localhost".to_string(), "127.0.0.1".to_string()])
            .expect("generate self-signed cert");

    let cert_pem = certified.cert.pem();
    let key_pem = certified.key_pair.serialize_pem();
    let cert_der = certified.cert.der().clone();

    let cert_path = temp_dir.join("cert.pem");
    let key_path = temp_dir.join("key.pem");
    std::fs::write(&cert_path, &cert_pem).expect("write cert.pem");
    std::fs::write(&key_path, &key_pem).expect("write key.pem");

    let server_options = UsSocketContextOptions {
        key_file_name: Some(key_path.to_string_lossy().into_owned()),
        cert_file_name: Some(cert_path.to_string_lossy().into_owned()),
        ..Default::default()
    };

    let mut root_store = RootCertStore::empty();
    root_store
        .add(cert_der)
        .expect("adding self-signed cert to RootCertStore should succeed");

    let client_config = ClientConfig::builder_with_provider(Arc::new(
        tokio_rustls::rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .expect("default TLS protocol versions should be valid")
    .with_root_certificates(root_store)
    .with_no_client_auth();

    EphemeralTlsFixture {
        _cleanup_guard: cleanup_guard,
        server_options,
        client_connector: TlsConnector::from(Arc::new(client_config)),
    }
}

#[cfg(feature = "tls")]
#[tokio::test]
async fn same_handler_serves_plain_and_tls() {
    async fn handler(request: async_uws::Request) -> bytes::Bytes {
        request.collect().await.unwrap()
    }
    async fn check(mut stream: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin) {
        stream
            .write_all(b"POST / HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\nTrailer: X-End\r\nConnection: close\r\n\r\n4\r\nsame\r\n0\r\nX-End: yes\r\n\r\n")
            .await
            .unwrap();
        let mut data = Vec::new();
        timeout(TEST_TIMEOUT, stream.read_to_end(&mut data))
            .await
            .unwrap()
            .unwrap();
        assert!(data.ends_with(b"\r\n\r\nsame"));
    }
    let plain = async_uws::App::new()
        .post("/", handler)
        .bind("127.0.0.1:0")
        .await
        .unwrap();
    check(TcpStream::connect(plain.local_addr()).await.unwrap()).await;
    plain.shutdown().await.unwrap();

    let tls = create_ephemeral_tls_fixture();
    let secure = async_uws::App::new()
        .post("/", handler)
        .tls(tls.server_options)
        .bind("127.0.0.1:0")
        .await
        .unwrap();
    let socket = TcpStream::connect(secure.local_addr()).await.unwrap();
    check(
        tls.client_connector
            .connect(ServerName::try_from("localhost").unwrap(), socket)
            .await
            .unwrap(),
    )
    .await;
    secure.shutdown().await.unwrap();
}

#[cfg(feature = "tls")]
#[tokio::test]
async fn tls_https_smoke_test() {
    let tls = create_ephemeral_tls_fixture();

    let handle = ServerHarness::spawn::<true, _>(tls.server_options, 0, |app| {
        app.get("/secure", |mut exchange| async move {
            exchange.status("200 OK").header("x-tls", "verified");
            let _ = exchange
                .respond(Some(b"hello-over-tls".to_vec()), true)
                .await;
        });
    })
    .await
    .expect("TLS server spawn should succeed");

    let tcp = timeout(TEST_TIMEOUT, TcpStream::connect(handle.local_addr()))
        .await
        .expect("TCP connect to TLS server timed out")
        .expect("TCP connect to TLS server failed");

    let server_name = ServerName::try_from("localhost").expect("valid DNS server name");
    let mut tls_stream = timeout(TEST_TIMEOUT, tls.client_connector.connect(server_name, tcp))
        .await
        .expect("TLS handshake timed out")
        .expect("TLS handshake failed");

    let req = "GET /secure HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n";
    tls_stream.write_all(req.as_bytes()).await.unwrap();
    tls_stream.flush().await.unwrap();

    let mut response = Vec::new();
    timeout(TEST_TIMEOUT, tls_stream.read_to_end(&mut response))
        .await
        .expect("HTTPS read timed out")
        .expect("HTTPS read failed");

    let response_text = String::from_utf8(response).expect("HTTPS response should be UTF-8");
    assert!(
        response_text.starts_with("HTTP/1.1 200 OK\r\n"),
        "expected 200 OK over TLS, got: {response_text:?}"
    );
    assert!(
        response_text
            .to_ascii_lowercase()
            .contains("x-tls: verified\r\n"),
        "expected x-tls header, got: {response_text:?}"
    );
    assert!(
        response_text.ends_with("\r\n\r\nhello-over-tls"),
        "expected HTTPS body, got: {response_text:?}"
    );

    timeout(Duration::from_secs(1), handle.shutdown())
        .await
        .expect("TLS server shutdown timed out")
        .expect("TLS server shutdown failed");
}

#[cfg(feature = "tls")]
#[tokio::test]
async fn tls_wss_echo_and_ping_pong() {
    let tls = create_ephemeral_tls_fixture();
    let (ping_seen_tx, ping_seen_rx) = oneshot::channel::<Option<Vec<u8>>>();
    let ping_seen_tx = Arc::new(Mutex::new(Some(ping_seen_tx)));

    let handle = ServerHarness::spawn::<true, _>(tls.server_options, 0, move |app| {
        app.ws(
            "/wss",
            WsRouteSettings::default(),
            move |mut session| {
                let ping_seen_tx = Arc::clone(&ping_seen_tx);
                async move {
                    while let Some(msg) = session.recv().await {
                        match msg {
                            WsMessage::Message(payload, opcode) => {
                                if session
                                    .send(WsMessage::Message(payload, opcode))
                                    .await
                                    .is_err()
                                {
                                    break;
                                }
                            }
                            WsMessage::Ping(payload) => {
                                if let Some(tx) = ping_seen_tx.lock().await.take() {
                                    let _ = tx.send(payload);
                                }
                            }
                            WsMessage::Close(_, _) => break,
                            _ => {}
                        }
                    }
                }
            },
            |upgrade| {
                let _ = upgrade.default_upgrade();
            },
        );
    })
    .await
    .expect("WSS server spawn should succeed");

    let tcp = timeout(TEST_TIMEOUT, TcpStream::connect(handle.local_addr()))
        .await
        .expect("TCP connect to WSS server timed out")
        .expect("TCP connect to WSS server failed");

    let server_name = ServerName::try_from("localhost").expect("valid DNS server name");
    let tls_stream = timeout(TEST_TIMEOUT, tls.client_connector.connect(server_name, tcp))
        .await
        .expect("TLS handshake for WSS timed out")
        .expect("TLS handshake for WSS failed");

    let url = format!("wss://localhost:{}/wss", handle.port());
    let (mut ws, _) = timeout(TEST_TIMEOUT, client_async(&url, tls_stream))
        .await
        .expect("WSS handshake timed out")
        .expect("WSS handshake failed");

    // 1. Text echo over TLS
    ws.send(Message::Text("hello-over-wss".into()))
        .await
        .expect("WSS text send should succeed");
    let echo = timeout(TEST_TIMEOUT, ws.next())
        .await
        .expect("WSS text reply timed out")
        .expect("WSS stream ended")
        .expect("WSS frame error");
    assert_eq!(echo, Message::Text("hello-over-wss".into()));

    // 2. SSL Ping / Pong
    let ping_payload = b"wss-ping-payload".to_vec();
    ws.send(Message::Ping(ping_payload.clone()))
        .await
        .expect("WSS Ping send should succeed");
    let pong = timeout(TEST_TIMEOUT, ws.next())
        .await
        .expect("WSS Pong reply timed out")
        .expect("WSS stream ended")
        .expect("WSS frame error");
    assert_eq!(pong, Message::Pong(ping_payload.clone()));

    let server_ping = timeout(TEST_TIMEOUT, ping_seen_rx)
        .await
        .expect("waiting for WSS server ping callback timed out")
        .expect("WSS server ping channel closed");
    assert_eq!(server_ping, Some(ping_payload));

    let _ = ws.close(None).await;
    timeout(Duration::from_secs(1), handle.shutdown())
        .await
        .expect("WSS server shutdown timed out")
        .expect("WSS server shutdown failed");
}

async fn check_ws_upgrade<const SSL: bool, S, F>(
    options: UsSocketContextOptions,
    connect: impl Fn(std::net::SocketAddr) -> F,
) where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    F: std::future::Future<Output = S>,
{
    let server = ServerHarness::spawn::<SSL, _>(options, 0, |app| {
        app.ws(
            "/compressed",
            WsRouteSettings {
                fragment_size: Some(3),
                ..Default::default()
            },
            |mut session| async move {
                if let Some(message) = session.recv().await {
                    let _ = session.send(message).await;
                }
            },
            |upgrade| {
                let _ = upgrade.default_upgrade();
            },
        );
    })
    .await
    .unwrap();

    for key in ["!!!!!!!!!!!!!!!!!!!!!!!!", "dGhlIHNhbXBsZSBub25jZQ=="] {
        let mut stream = connect(server.local_addr()).await;
        let request = format!(
            "GET /compressed HTTP/1.1\r\nHost: localhost\r\nConnection: Upgrade\r\n\
            Upgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: {key}\r\n\
            Sec-WebSocket-Extensions: permessage-deflate; client_no_context_takeover\r\n\r\n"
        );
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut response = Vec::new();
        while !response.ends_with(b"\r\n\r\n") {
            response.push(stream.read_u8().await.unwrap());
        }
        let headers = String::from_utf8(response).unwrap().to_ascii_lowercase();
        if key == "!!!!!!!!!!!!!!!!!!!!!!!!" {
            assert!(headers.starts_with("http/1.1 400 "), "{headers}");
            continue;
        }
        assert!(headers.starts_with("http/1.1 101 "), "{headers}");
        assert!(
            headers.contains("sec-websocket-extensions: permessage-deflate"),
            "{headers}"
        );

        // RFC 7692 §7.2.2 compressed "Hello", fragmented with a zero mask per frame.
        stream
            .write_all(&[
                0x41, 0x83, 0, 0, 0, 0, 0xf2, 0x48, 0xcd, 0x80, 0x84, 0, 0, 0, 0, 0xc9, 0xc9, 0x07,
                0x00,
            ])
            .await
            .unwrap();
        let mut echo = [0; 9];
        stream.read_exact(&mut echo).await.unwrap();
        assert_eq!(&echo, b"\x01\x03Hel\x80\x02lo");
    }
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn plain_ws_compressed_fragments_and_rejection() {
    timeout(
        TEST_TIMEOUT,
        check_ws_upgrade::<false, _, _>(Default::default(), |addr| async move {
            TcpStream::connect(addr).await.unwrap()
        }),
    )
    .await
    .unwrap();
}

#[cfg(feature = "tls")]
#[tokio::test]
async fn tls_ws_compressed_fragments_and_rejection() {
    let tls = create_ephemeral_tls_fixture();
    timeout(
        TEST_TIMEOUT,
        check_ws_upgrade::<true, _, _>(tls.server_options, |addr| {
            let connector = tls.client_connector.clone();
            async move {
                let tcp = TcpStream::connect(addr).await.unwrap();
                connector
                    .connect(ServerName::try_from("localhost").unwrap(), tcp)
                    .await
                    .unwrap()
            }
        }),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn ws_loop_defer_races_owner_shutdown() {
    use async_uws::uwebsockets_rs::{uws_loop::get_loop, UwsError};
    use tokio::sync::oneshot;
    let (tx, rx) = oneshot::channel();
    let server = ServerHarness::spawn::<false, _>(Default::default(), 0, move |_| {
        tx.send(get_loop()).unwrap();
    })
    .await
    .unwrap();
    let handle = rx.await.unwrap();
    let owner = handle.owner_thread();

    // Every operation owns a distinct sender. Running returns the thread ID,
    // cancellation closes the channel, and an empty channel means a leak.
    let submit = || {
        let (tx, rx) = oneshot::channel();
        let result = handle.defer(move || {
            let _ = tx.send(std::thread::current().id());
        });
        (result, rx)
    };
    let (first, ran) = submit();
    first.unwrap();
    assert_eq!(timeout(TEST_TIMEOUT, ran).await.unwrap().unwrap(), owner);

    let race = async {
        let mut operations = Vec::new();
        for _ in 0..512 {
            operations.push(submit());
            tokio::task::yield_now().await;
        }
        operations
    };
    let (operations, shutdown) = timeout(TEST_TIMEOUT, async {
        tokio::join!(biased; race, server.shutdown())
    })
    .await
    .unwrap();
    shutdown.unwrap();
    assert!(operations[0].0.is_ok());
    for (result, mut rx) in operations {
        match (result, rx.try_recv()) {
            (Ok(()), Ok(thread)) => assert_eq!(thread, owner),
            (Ok(()) | Err(UwsError::LoopClosed), Err(oneshot::error::TryRecvError::Closed)) => {}
            outcome => panic!("unexpected defer outcome {outcome:?}"),
        }
    }
    assert!(matches!(handle.defer(|| {}), Err(UwsError::LoopClosed)));
}
