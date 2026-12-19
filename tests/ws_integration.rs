use std::sync::Arc;
use std::time::Duration;

use async_uws::uwebsockets_rs::{Opcode, UsSocketContextOptions};
use async_uws::{ServerHarness, WsMessage, WsRouteSettings};
use futures_util::{SinkExt, StreamExt};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{oneshot, Mutex};
use tokio::time::timeout;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message;

const TEST_TIMEOUT: Duration = Duration::from_secs(10);

#[tokio::test]
async fn repeated_server_shutdown_releases_echo_routes_with_active_clients() {
    use async_uws::{App, WebSocket};

    timeout(TEST_TIMEOUT, async {
        for round in 0..8 {
            let state = Arc::new(round);
            let captured = Arc::downgrade(&state);
            let server = App::new()
                .ws("/echo", move |mut socket: WebSocket| {
                    let state = state.clone();
                    async move {
                        socket
                            .send(async_uws::Message::Text(format!("ready {state}")))
                            .await?;
                        while let Some(message) = socket.recv().await {
                            socket.send(message).await?;
                        }
                        Ok(())
                    }
                })
                .bind("127.0.0.1:0")
                .await
                .unwrap();
            let url = format!("ws://{}/echo", server.local_addr());
            let (mut client, _) = connect_async(url).await.unwrap();
            assert_eq!(
                client.next().await.unwrap().unwrap(),
                Message::Text(format!("ready {round}"))
            );
            for sequence in 0..16 {
                let frame = if sequence % 2 == 0 {
                    Message::Text(format!("{round}/{sequence}"))
                } else {
                    Message::Binary(vec![sequence; 4096])
                };
                client.send(frame.clone()).await.unwrap();
                assert_eq!(client.next().await.unwrap().unwrap(), frame);
            }

            // Keep the peer alive until shutdown has joined the server.
            server.shutdown().await.unwrap();
            assert!(
                captured.upgrade().is_none(),
                "route retained in round {round}"
            );
            drop(client);
        }
    })
    .await
    .expect("repeated WebSocket shutdown timed out");
}

#[tokio::test]
async fn disconnected_sessions_release_data_while_server_is_running() {
    use async_uws::{App, UpgradeDecision};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Session(Arc<AtomicUsize>);
    impl Drop for Session {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    let released = Arc::new(AtomicUsize::new(0));
    let counter = released.clone();
    let server = App::new()
        .ws_with_config(
            "/",
            Default::default(),
            move |_| {
                let session = Session(counter.clone());
                async move { UpgradeDecision::accept().data(session) }
            },
            |mut ws| async move {
                assert!(ws.connection_data::<Session>().is_some());
                while ws.recv().await.is_some() {}
                Ok(())
            },
        )
        .bind("127.0.0.1:0")
        .await
        .unwrap();
    let url = format!("ws://{}/", server.local_addr());
    timeout(TEST_TIMEOUT, async {
        for expected in 1..=48 {
            let (mut client, _) = connect_async(&url).await.unwrap();
            client.send(Message::Binary(vec![1; 1024])).await.unwrap();
            if expected % 2 == 0 {
                client.close(None).await.unwrap();
                client.next().await.unwrap().unwrap();
            }
            drop(client);
            loop {
                let stats = server.stats();
                if stats.active_connections == 0
                    && stats.active_ws_handlers == 0
                    && stats.reserved_queue_bytes == 0
                    && released.load(Ordering::SeqCst) == expected
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(server.stats().closed_websockets, 48);
    server.shutdown().await.unwrap();
    assert_eq!(Arc::strong_count(&released), 1);
}

#[tokio::test]
async fn connection_budget_counts_idle_and_upgraded_peers() {
    let server = async_uws::App::new()
        .server_config(async_uws::ServerConfig {
            max_connections: 1,
            ..Default::default()
        })
        .ws("/", |mut ws| async move {
            while ws.recv().await.is_some() {}
            Ok(())
        })
        .bind("127.0.0.1:0")
        .await
        .unwrap();
    let addr = server.local_addr();
    let idle = TcpStream::connect(addr).await.unwrap();
    let observed = &server;
    let wait = |n| async move {
        timeout(TEST_TIMEOUT, async {
            while observed.stats().active_connections != n {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap()
    };
    wait(1).await;
    let url = format!("ws://{addr}/");
    assert!(timeout(TEST_TIMEOUT, connect_async(&url))
        .await
        .unwrap()
        .is_err());
    assert_eq!(server.stats().rejected_connections, 1);
    drop(idle);
    wait(0).await;
    let (ws, _) = connect_async(&url).await.unwrap();
    assert_eq!(server.stats().active_connections, 1);
    assert!(timeout(TEST_TIMEOUT, connect_async(&url))
        .await
        .unwrap()
        .is_err());
    drop(ws);
    wait(0).await;
    assert_eq!(server.stats().rejected_connections, 2);
    assert_eq!(server.stats().closed_websockets, 1);
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn cancellation_after_first_fragment_closes_connection() {
    let server = async_uws::App::new()
        .ws("/", |ws| async move {
            let (tx, rx) = tokio::sync::mpsc::channel(1);
            tx.send(bytes::Bytes::from_static(b"unfinished"))
                .await
                .unwrap();
            let sending = ws.send_stream(rx);
            tokio::pin!(sending);
            tokio::select! {
                _ = &mut sending => panic!("producer is still open"),
                _ = tx.reserve() => {}
            }
            // Keep polling until the first fragment reaches the loop.
            assert!(timeout(Duration::from_millis(100), &mut sending)
                .await
                .is_err());
            Ok(())
        })
        .bind("127.0.0.1:0")
        .await
        .unwrap();
    let (mut client, _) = connect_async(format!("ws://{}/", server.local_addr()))
        .await
        .unwrap();
    let frame = timeout(TEST_TIMEOUT, client.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(matches!(frame, Message::Close(Some(reason)) if u16::from(reason.code)==1011));
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn stream_cancel_before_first_chunk_keeps_connection_usable() {
    let server = async_uws::App::new()
        .ws("/", |ws| async move {
            let (_tx, rx) = tokio::sync::mpsc::channel(1);
            assert!(timeout(Duration::from_millis(15), ws.send_stream(rx))
                .await
                .is_err());
            ws.send(async_uws::Message::Text("ready".to_owned())).await
        })
        .bind("127.0.0.1:0")
        .await
        .unwrap();
    let (mut client, _) = connect_async(format!("ws://{}/", server.local_addr()))
        .await
        .unwrap();
    assert_eq!(
        timeout(TEST_TIMEOUT, client.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap(),
        Message::Text("ready".into())
    );
    drop(client);
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn upgrade_timeout_returns_504_and_releases_capacity() {
    let server = async_uws::App::new()
        .server_config(async_uws::ServerConfig {
            upgrade_timeout: Duration::from_millis(25),
            ..Default::default()
        })
        .ws_with_config(
            "/",
            Default::default(),
            |_| std::future::pending(),
            |_| async { Ok(()) },
        )
        .bind("127.0.0.1:0")
        .await
        .unwrap();
    let result = timeout(
        TEST_TIMEOUT,
        connect_async(format!("ws://{}/", server.local_addr())),
    )
    .await
    .unwrap();
    assert!(
        matches!(result, Err(tokio_tungstenite::tungstenite::Error::Http(response)) if response.status() == 504)
    );
    assert_eq!(server.stats().reserved_queue_bytes, 0);
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn disconnect_releases_idle_stream_producer() {
    let (done, mut completed) = tokio::sync::mpsc::channel(1);
    let server = async_uws::App::new()
        .ws("/", move |ws| {
            let done = done.clone();
            async move {
                let (tx, rx) = tokio::sync::mpsc::channel(1);
                let result = ws.send_stream(rx).await;
                assert!(tx.is_closed());
                done.send(result).await.unwrap();
                Ok(())
            }
        })
        .bind("127.0.0.1:0")
        .await
        .unwrap();
    let (client, _) = connect_async(format!("ws://{}/", server.local_addr()))
        .await
        .unwrap();
    drop(client);
    assert_eq!(
        timeout(TEST_TIMEOUT, completed.recv()).await.unwrap(),
        Some(Err(async_uws::WsError::Closed))
    );
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn builder_authorizes_and_streams_one_binary_message() {
    use async_uws::{App, UpgradeDecision};
    let server = App::new()
        .ws_with_config(
            "/stream",
            Default::default(),
            |_| async { UpgradeDecision::accept().data(42u32) },
            |ws| async move {
                assert_eq!(ws.connection_data::<u32>(), Some(&42));
                let (tx, rx) = tokio::sync::mpsc::channel(2);
                tx.send(bytes::Bytes::from_static(b"first")).await.unwrap();
                tx.send(bytes::Bytes::from_static(b"second")).await.unwrap();
                drop(tx);
                ws.send_stream(rx).await?;
                ws.flush().await
            },
        )
        .bind("127.0.0.1:0")
        .await
        .unwrap();
    let (mut client, _) = connect_async(format!("ws://{}/stream", server.local_addr()))
        .await
        .unwrap();
    let msg = timeout(TEST_TIMEOUT, client.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(msg, Message::Binary(b"firstsecond".to_vec()));
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn ws_text_and_binary_echo() {
    let handle = ServerHarness::spawn::<false, _>(UsSocketContextOptions::default(), 0, |app| {
        app.ws(
            "/echo",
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

    let url = format!("ws://{}/echo", handle.addr());
    let (mut ws, _) = timeout(TEST_TIMEOUT, connect_async(&url))
        .await
        .expect("WS connect timed out")
        .expect("WS connect failed");

    // 1. Text frame echo
    ws.send(Message::Text("hello async_uws".into()))
        .await
        .expect("sending text should succeed");
    let text_reply = timeout(TEST_TIMEOUT, ws.next())
        .await
        .expect("text reply timed out")
        .expect("WS stream ended")
        .expect("WS frame error");
    assert_eq!(text_reply, Message::Text("hello async_uws".into()));

    // 2. Arbitrary non-UTF-8 binary frame echo
    let binary_payload = vec![0xFF, 0x00, 0x80, 0xFE];
    ws.send(Message::Binary(binary_payload.clone()))
        .await
        .expect("sending binary should succeed");
    let bin_reply = timeout(TEST_TIMEOUT, ws.next())
        .await
        .expect("binary reply timed out")
        .expect("WS stream ended")
        .expect("WS frame error");
    assert_eq!(bin_reply, Message::Binary(binary_payload));

    let _ = ws.close(None).await;
    timeout(TEST_TIMEOUT, handle.shutdown())
        .await
        .expect("shutdown timed out")
        .expect("shutdown failed");
}

#[tokio::test]
async fn ws_fragmented_utf8_and_binary_roundtrip() {
    let utf8_text = "🦀🚀✨日本語テスト-emoji-👨‍👩‍👧‍👦-end".to_string();
    let binary_data: Vec<u8> = [0xFFu8, 0x00, 0x80, 0xFE, 0xC0, 0xAF]
        .iter()
        .copied()
        .cycle()
        .take(95)
        .collect();

    let utf8_srv = utf8_text.clone();
    let bin_srv = binary_data.clone();

    let handle =
        ServerHarness::spawn::<false, _>(UsSocketContextOptions::default(), 0, move |app| {
            app.ws(
                "/frag",
                WsRouteSettings::default(),
                move |session| {
                    let utf8_srv = utf8_srv.clone();
                    let bin_srv = bin_srv.clone();
                    async move {
                        // chunk_size = 3 is intentionally smaller than 4-byte emoji codepoints
                        // to exercise UTF-8 char-boundary fragmentation.
                        session
                            .send(WsMessage::Fragmented(
                                utf8_srv.into_bytes(),
                                Opcode::Text,
                                3,
                            ))
                            .await
                            .expect("fragmented text send should succeed");

                        session
                            .send(WsMessage::Fragmented(bin_srv, Opcode::Binary, 7))
                            .await
                            .expect("fragmented binary send should succeed");
                    }
                },
                |upgrade| {
                    let _ = upgrade.default_upgrade();
                },
            );
        })
        .await
        .expect("server spawn should succeed");

    let url = format!("ws://{}/frag", handle.addr());
    let (mut ws, _) = timeout(TEST_TIMEOUT, connect_async(&url))
        .await
        .expect("WS connect timed out")
        .expect("WS connect failed");

    let text_msg = timeout(TEST_TIMEOUT, ws.next())
        .await
        .expect("fragmented text receive timed out")
        .expect("WS stream ended")
        .expect("WS frame error");
    assert_eq!(text_msg, Message::Text(utf8_text));

    let bin_msg = timeout(TEST_TIMEOUT, ws.next())
        .await
        .expect("fragmented binary receive timed out")
        .expect("WS stream ended")
        .expect("WS frame error");
    assert_eq!(bin_msg, Message::Binary(binary_data));

    let _ = ws.close(None).await;
    timeout(TEST_TIMEOUT, handle.shutdown())
        .await
        .expect("shutdown timed out")
        .expect("shutdown failed");
}

#[tokio::test]
async fn ws_backpressure_slow_reader_ordered_no_drops() {
    const MESSAGE_COUNT: usize = 512;
    const PAYLOAD_SIZE: usize = 32 * 1024;

    let handle = async_uws::App::new()
        .ws_config(WsRouteSettings {
            compression: 0,
            max_backpressure: PAYLOAD_SIZE as u32,
            ..Default::default()
        })
        .ws("/burst", |session| async move {
            for seq in 0..MESSAGE_COUNT {
                let mut payload = vec![b'X'; PAYLOAD_SIZE];
                let prefix = format!("{seq:06}:");
                payload[..prefix.len()].copy_from_slice(prefix.as_bytes());
                session
                    .send(async_uws::Message::Binary(payload.into()))
                    .await?;
            }
            session.flush().await?;
            session.close(1000, None).await
        })
        .bind("127.0.0.1:0")
        .await
        .unwrap();

    let url = format!("ws://{}/burst", handle.local_addr());
    let (mut ws, _) = timeout(TEST_TIMEOUT, connect_async(&url))
        .await
        .expect("WS connect timed out")
        .expect("WS connect failed");

    // Read slowly to induce socket backpressure while verifying strict order,
    // zero drops, and zero duplicates.
    let mut received = 0usize;
    while received < MESSAGE_COUNT {
        if received.is_multiple_of(10) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let frame = timeout(TEST_TIMEOUT, ws.next())
            .await
            .expect("burst message receive timed out")
            .expect("WS stream ended early")
            .expect("WS frame error");

        let data = match frame {
            Message::Binary(b) => b,
            other => panic!("expected binary message at index {received}, got {other:?}"),
        };
        assert_eq!(data.len(), PAYLOAD_SIZE);
        let expected_prefix = format!("{received:06}:");
        assert_eq!(
            &data[..expected_prefix.len()],
            expected_prefix.as_bytes(),
            "out-of-order, dropped, or duplicate message at index {received}"
        );
        received += 1;
    }

    let end = timeout(TEST_TIMEOUT, ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(matches!(end, Message::Close(Some(frame)) if u16::from(frame.code) == 1000));
    assert!(
        handle.stats().ws_drains > 0,
        "burst never reached backpressure"
    );

    timeout(TEST_TIMEOUT, handle.shutdown())
        .await
        .expect("shutdown timed out")
        .expect("shutdown failed");
}

#[tokio::test]
async fn ws_ping_pong_and_missing_key_rejected_with_400() {
    let (ping_seen_tx, ping_seen_rx) = oneshot::channel::<Option<Vec<u8>>>();
    let ping_seen_tx = Arc::new(Mutex::new(Some(ping_seen_tx)));

    let handle =
        ServerHarness::spawn::<false, _>(UsSocketContextOptions::default(), 0, move |app| {
            app.ws(
                "/ws",
                WsRouteSettings::default(),
                move |mut session| {
                    let ping_seen_tx = Arc::clone(&ping_seen_tx);
                    async move {
                        while let Some(msg) = session.recv().await {
                            match msg {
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

            // uWebSockets yields from `.ws()` when `Sec-WebSocket-Key` is absent or invalid,
            // falling through to a regular HTTP route on the same pattern.
            app.get("/ws", |mut exchange| async move {
                exchange.status("400 Bad Request");
                let _ = exchange
                    .respond(Some(b"Missing Sec-WebSocket-Key".to_vec()), true)
                    .await;
            });

            // Also exercise `WsUpgrade::reject` directly inside the upgrade hook.
            app.ws(
                "/ws-reject",
                WsRouteSettings::default(),
                |_session| async move {},
                |upgrade| {
                    let _ = upgrade.reject("400 Bad Request", Some(b"Upgrade rejected".to_vec()));
                },
            );
        })
        .await
        .expect("server spawn should succeed");

    // 1. Verify Ping/Pong works end-to-end
    let url = format!("ws://{}/ws", handle.addr());
    let (mut ws, _) = timeout(TEST_TIMEOUT, connect_async(&url))
        .await
        .expect("WS connect timed out")
        .expect("WS connect failed");

    let ping_payload = b"hello-ping".to_vec();
    ws.send(Message::Ping(ping_payload.clone()))
        .await
        .expect("sending Ping should succeed");

    let pong = timeout(TEST_TIMEOUT, ws.next())
        .await
        .expect("Pong reply timed out")
        .expect("WS stream ended")
        .expect("WS frame error");
    assert_eq!(pong, Message::Pong(ping_payload.clone()));

    let server_ping = timeout(TEST_TIMEOUT, ping_seen_rx)
        .await
        .expect("waiting for server ping callback timed out")
        .expect("server ping channel closed");
    assert_eq!(server_ping, Some(ping_payload));

    let _ = ws.close(None).await;

    // 2. Plain HTTP GET /ws without Sec-WebSocket-Key receives 400 Bad Request (zero panic).
    let mut stream = timeout(TEST_TIMEOUT, TcpStream::connect(handle.addr()))
        .await
        .expect("TCP connect timed out")
        .expect("TCP connect failed");

    let plain_get = concat!(
        "GET /ws HTTP/1.1\r\n",
        "Host: localhost\r\n",
        "Connection: close\r\n",
        "\r\n",
    );
    stream.write_all(plain_get.as_bytes()).await.unwrap();
    stream.flush().await.unwrap();

    let mut raw_res = Vec::new();
    timeout(TEST_TIMEOUT, stream.read_to_end(&mut raw_res))
        .await
        .expect("400 response read timed out")
        .expect("400 response read failed");

    let res_text = String::from_utf8_lossy(&raw_res);
    assert!(
        res_text.starts_with("HTTP/1.1 400 Bad Request\r\n"),
        "expected 400 Bad Request for plain GET /ws, got: {res_text:?}"
    );

    // 3. Explicit upgrade hook rejection returns 400 Bad Request cleanly.
    let mut reject_stream = timeout(TEST_TIMEOUT, TcpStream::connect(handle.addr()))
        .await
        .expect("TCP connect timed out")
        .expect("TCP connect failed");

    let reject_upgrade = concat!(
        "GET /ws-reject HTTP/1.1\r\n",
        "Host: localhost\r\n",
        "Upgrade: websocket\r\n",
        "Connection: Upgrade\r\n",
        "Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n",
        "Sec-WebSocket-Version: 13\r\n",
        "\r\n",
    );
    reject_stream
        .write_all(reject_upgrade.as_bytes())
        .await
        .unwrap();
    reject_stream.flush().await.unwrap();

    let mut reject_res = Vec::new();
    timeout(TEST_TIMEOUT, reject_stream.read_to_end(&mut reject_res))
        .await
        .expect("400 reject response read timed out")
        .expect("400 reject response read failed");

    let reject_text = String::from_utf8_lossy(&reject_res);
    assert!(
        reject_text.starts_with("HTTP/1.1 400 Bad Request\r\n"),
        "expected 400 Bad Request from upgrade.reject, got: {reject_text:?}"
    );
    assert!(
        reject_text.ends_with("\r\n\r\nUpgrade rejected"),
        "expected rejection body, got: {reject_text:?}"
    );

    timeout(TEST_TIMEOUT, handle.shutdown())
        .await
        .expect("shutdown timed out")
        .expect("shutdown failed");
}
