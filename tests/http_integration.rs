use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use async_uws::uwebsockets_rs::UsSocketContextOptions;
use async_uws::{HttpError, ServerHarness};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{oneshot, Mutex, Notify};
use tokio::time::timeout;

const TEST_TIMEOUT: Duration = Duration::from_secs(5);

#[tokio::test]
async fn builder_freezes_shared_data_after_routes() {
    struct Greeting(&'static str);
    let server = async_uws::App::new()
        .get("/", |req| async move { req.data::<Greeting>().unwrap().0 })
        .post("/echo", |req| async move { req.collect().await })
        .data(Greeting("hello"))
        .bind("127.0.0.1:0")
        .await
        .unwrap();
    let addr = server.local_addr();
    assert!(addr.ip().is_loopback());
    assert_eq!(
        send_raw_http(
            addr,
            b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
        )
        .await
        .body,
        b"hello"
    );
    assert_eq!(send_raw_http(addr, b"POST /echo HTTP/1.1\r\nHost: localhost\r\nContent-Length: 3\r\nConnection: close\r\n\r\nabc").await.body,b"abc");
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn disconnect_drops_stream_producer_and_returns_permits() {
    struct Probe(tokio::sync::mpsc::Sender<()>);
    impl Drop for Probe {
        fn drop(&mut self) {
            let _ = self.0.try_send(());
        }
    }
    let (closed, mut dropped) = tokio::sync::mpsc::channel::<()>(1);
    let server = async_uws::App::new()
        .get("/", move |_| {
            use futures_util::StreamExt;
            let guard = Probe(closed.clone());
            async move {
                let tail = futures_util::stream::pending().map(move |item| {
                    let _ = &guard;
                    item
                });
                async_uws::Body::stream(
                    futures_util::stream::iter([bytes::Bytes::from_static(b"first")]).chain(tail),
                )
            }
        })
        .bind("127.0.0.1:0")
        .await
        .unwrap();
    let mut socket = TcpStream::connect(server.local_addr()).await.unwrap();
    socket
        .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await
        .unwrap();
    let mut first = [0; 1];
    timeout(TEST_TIMEOUT, socket.read_exact(&mut first))
        .await
        .unwrap()
        .unwrap();
    drop(socket);
    timeout(TEST_TIMEOUT, async {
        while server.stats().reserved_queue_bytes != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(server.stats().aborted_requests, 1);
    assert!(timeout(TEST_TIMEOUT, dropped.recv())
        .await
        .unwrap()
        .is_some());
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn early_response_does_not_wait_for_remaining_upload() {
    let server = async_uws::App::new()
        .post("/", |_| async { "done" })
        .bind("127.0.0.1:0")
        .await
        .unwrap();
    let res = send_raw_http(
        server.local_addr(),
        b"POST / HTTP/1.1\r\nHost: localhost\r\nContent-Length: 1024\r\n\r\nabc",
    )
    .await;
    assert_eq!(res.body, b"done");
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn overload_and_shutdown_signal_are_observable() {
    let entered = Arc::new(Notify::new());
    let signal = entered.clone();
    let server = async_uws::App::new()
        .server_config(async_uws::ServerConfig {
            max_http_handlers: 1,
            ..Default::default()
        })
        .get("/", move |req| {
            let signal = signal.clone();
            async move {
                signal.notify_one();
                req.cancelled().await;
                "finished"
            }
        })
        .bind("127.0.0.1:0")
        .await
        .unwrap();
    let addr = server.local_addr();
    let req = b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n";
    let first = tokio::spawn(send_raw_http(addr, req));
    timeout(TEST_TIMEOUT, entered.notified()).await.unwrap();
    assert_eq!(server.stats().active_http_handlers, 1);
    assert_eq!(server.stats().reserved_queue_bytes, 256 * 1024);
    assert_eq!(
        send_raw_http(addr, req).await.status_line,
        "HTTP/1.1 503 Service Unavailable"
    );
    assert_eq!(server.stats().rejected_requests, 1);
    timeout(TEST_TIMEOUT, server.shutdown())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(first.await.unwrap().body, b"finished");
}

#[tokio::test]
async fn sized_stream_retries_a_slow_reader_in_order() {
    const N: usize = 96;
    const SIZE: usize = 65536;
    let server = async_uws::App::new()
        .get("/", |_| async {
            async_uws::Body::sized_stream(
                (N * SIZE) as u64,
                futures_util::stream::iter((0..N).map(|i| bytes::Bytes::from(vec![i as u8; SIZE]))),
            )
        })
        .bind("127.0.0.1:0")
        .await
        .unwrap();
    let client = tokio::net::TcpSocket::new_v4().unwrap();
    client.set_recv_buffer_size(64 * 1024).unwrap();
    let mut socket = client.connect(server.local_addr()).await.unwrap();
    socket
        .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    timeout(TEST_TIMEOUT, socket.readable())
        .await
        .unwrap()
        .unwrap();
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert_eq!(
        server.stats().active_http_handlers,
        1,
        "reader should stall the producer"
    );
    let mut wire = Vec::new();
    timeout(TEST_TIMEOUT, socket.read_to_end(&mut wire))
        .await
        .unwrap()
        .unwrap();
    let offset = wire.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
    assert!(String::from_utf8_lossy(&wire[..offset])
        .to_lowercase()
        .contains(&format!("content-length: {}", N * SIZE)));
    assert_eq!(wire.len() - offset, N * SIZE);
    for (i, chunk) in wire[offset..].chunks(SIZE).enumerate() {
        assert!(chunk.iter().all(|&b| b == i as u8));
    }
    timeout(TEST_TIMEOUT, async {
        while server.stats().active_http_handlers != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(server.stats().aborted_requests, 0);
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn upload_budget_rejects_before_spawn_and_recovers() {
    let server = async_uws::App::new()
        .server_config(async_uws::ServerConfig {
            max_queue_bytes: 256 * 1024,
            ..Default::default()
        })
        .post("/", |_| async { "unexpected" })
        .get("/", |_| async { "ok" })
        .bind("127.0.0.1:0")
        .await
        .unwrap();
    let addr = server.local_addr();
    let res = send_raw_http(
        addr,
        b"POST / HTTP/1.1\r\nHost: localhost\r\nContent-Length: 9\r\n\r\n",
    )
    .await;
    assert!(res.status_line.contains("503"));
    assert_eq!(server.stats().reserved_queue_bytes, 0);
    assert_eq!(server.stats().active_http_handlers, 0);
    assert_eq!(
        send_raw_http(
            addr,
            b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
        )
        .await
        .body,
        b"ok"
    );
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn ipv6_loopback_reports_real_bound_address() {
    if std::net::TcpListener::bind("[::1]:0").is_err() {
        return;
    }
    let server = async_uws::App::new()
        .get("/", |_| async { "v6" })
        .bind("[::1]:0")
        .await
        .unwrap();
    let addr = server.local_addr();
    assert!(addr.is_ipv6() && addr.ip().is_loopback());
    assert_eq!(
        send_raw_http(
            addr,
            b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
        )
        .await
        .body,
        b"v6"
    );
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn builder_streams_chunked_response() {
    let server = async_uws::App::new()
        .get("/", |_| async {
            async_uws::Body::stream(futures_util::stream::iter([
                bytes::Bytes::from_static(b"one"),
                bytes::Bytes::new(),
                bytes::Bytes::from_static(b"two"),
            ]))
        })
        .bind("127.0.0.1:0")
        .await
        .unwrap();
    let res = send_raw_http(
        server.local_addr(),
        b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(res.header("transfer-encoding"), Some("chunked"));
    assert_eq!(res.body, b"3\r\none\r\n3\r\ntwo\r\n0\r\n\r\n");
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn builder_preserves_opaque_and_duplicate_headers() {
    let server = async_uws::App::new()
        .get("/", |req| async move {
            let mut response = async_uws::Response::default();
            for v in req.headers.get_all("x-opaque") {
                response.headers_mut().append("x-opaque", v.clone());
            }
            response
        })
        .bind("127.0.0.1:0")
        .await
        .unwrap();
    let mut socket = TcpStream::connect(server.local_addr()).await.unwrap();
    socket.write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nX-Opaque: \xff\r\nX-Opaque: two\r\nConnection: close\r\n\r\n").await.unwrap();
    let mut wire = Vec::new();
    timeout(TEST_TIMEOUT, socket.read_to_end(&mut wire))
        .await
        .unwrap()
        .unwrap();
    let expected = b"x-opaque: \xff\r\nx-opaque: two\r\n";
    assert!(wire
        .windows(expected.len())
        .any(|w| w.eq_ignore_ascii_case(expected)));
    server.shutdown().await.unwrap();
}

struct RawHttpResponse {
    status_line: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl RawHttpResponse {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

async fn send_raw_http(addr: SocketAddr, raw_request: &[u8]) -> RawHttpResponse {
    let mut stream = timeout(TEST_TIMEOUT, TcpStream::connect(addr))
        .await
        .expect("TCP connect timed out")
        .expect("TCP connect failed");

    timeout(TEST_TIMEOUT, stream.write_all(raw_request))
        .await
        .expect("HTTP request write timed out")
        .expect("HTTP request write failed");
    timeout(TEST_TIMEOUT, stream.flush())
        .await
        .expect("HTTP request flush timed out")
        .expect("HTTP request flush failed");

    let mut response_bytes = Vec::new();
    timeout(TEST_TIMEOUT, stream.read_to_end(&mut response_bytes))
        .await
        .expect("HTTP response read timed out")
        .expect("HTTP response read failed");

    parse_http_response(&response_bytes)
}

fn parse_http_response(raw: &[u8]) -> RawHttpResponse {
    let sep = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("HTTP response missing CRLFCRLF header terminator");

    let head = std::str::from_utf8(&raw[..sep]).expect("HTTP response head should be UTF-8");
    let mut lines = head.split("\r\n");
    let status_line = lines
        .next()
        .expect("HTTP response missing status line")
        .to_string();

    let mut headers = Vec::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.push((k.trim().to_string(), v.trim().to_string()));
        }
    }

    let body = raw[sep + 4..].to_vec();
    RawHttpResponse {
        status_line,
        headers,
        body,
    }
}

#[tokio::test]
async fn http_get_headers_query_and_status() {
    let handle = ServerHarness::spawn::<false, _>(UsSocketContextOptions::default(), 0, |app| {
        app.get("/items", |mut exchange| async move {
            let req = exchange.request().clone();
            let custom_hdr = req.get_header("x-custom-req").unwrap_or("").to_string();
            let payload = format!(
                "url={};full_url={};hdr={}",
                req.url, req.full_url, custom_hdr
            );

            exchange
                .status("201 Created")
                .header("x-custom-res", "created-ok");
            exchange
                .respond(Some(payload.into_bytes()), true)
                .await
                .expect("respond should succeed");
        });
    })
    .await
    .expect("server spawn should succeed");

    let req = concat!(
        "GET /items?foo=bar&baz=42 HTTP/1.1\r\n",
        "Host: localhost\r\n",
        "X-Custom-Req: hello-uws\r\n",
        "Connection: close\r\n",
        "\r\n",
    );

    let res = send_raw_http(handle.addr(), req.as_bytes()).await;
    assert_eq!(res.status_line, "HTTP/1.1 201 Created");
    assert_eq!(res.header("x-custom-res"), Some("created-ok"));
    assert_eq!(
        String::from_utf8(res.body).expect("body should be UTF-8"),
        "url=/items;full_url=/items?foo=bar&baz=42;hdr=hello-uws"
    );

    timeout(TEST_TIMEOUT, handle.shutdown())
        .await
        .expect("shutdown timed out")
        .expect("shutdown failed");
}

#[tokio::test]
async fn http_post_content_length_and_chunked_body() {
    let handle = ServerHarness::spawn::<false, _>(UsSocketContextOptions::default(), 0, |app| {
        app.post("/echo", |mut exchange| async move {
            let body = exchange
                .read_body()
                .await
                .expect("read_body should succeed")
                .unwrap_or_default();
            exchange.status("200 OK");
            exchange
                .respond(Some(body), true)
                .await
                .expect("respond should succeed");
        });
    })
    .await
    .expect("server spawn should succeed");

    // 1. POST with Content-Length
    let cl_payload = b"hello content-length body with bytes \x00\x01\xfe\xff";
    let mut cl_req = format!(
        "POST /echo HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        cl_payload.len()
    )
    .into_bytes();
    cl_req.extend_from_slice(cl_payload);

    let cl_res = send_raw_http(handle.addr(), &cl_req).await;
    assert_eq!(cl_res.status_line, "HTTP/1.1 200 OK");
    assert_eq!(cl_res.body, cl_payload);

    // 2. POST with Transfer-Encoding: chunked (multi-chunk body sent in stages)
    let mut stream = timeout(TEST_TIMEOUT, TcpStream::connect(handle.addr()))
        .await
        .expect("TCP connect timed out")
        .expect("TCP connect failed");

    let head = concat!(
        "POST /echo HTTP/1.1\r\n",
        "Host: localhost\r\n",
        "Transfer-Encoding: chunked\r\n",
        "Connection: close\r\n",
        "\r\n",
    );
    stream.write_all(head.as_bytes()).await.unwrap();
    stream.flush().await.unwrap();

    let chunks: &[&[u8]] = &[b"first-chunk-", b"second-chunk-", b"third-chunk-end!"];
    let mut expected_body = Vec::new();
    for chunk in chunks {
        expected_body.extend_from_slice(chunk);
        let mut wire = format!("{:x}\r\n", chunk.len()).into_bytes();
        wire.extend_from_slice(chunk);
        wire.extend_from_slice(b"\r\n");
        stream.write_all(&wire).await.unwrap();
        stream.flush().await.unwrap();
        tokio::task::yield_now().await;
    }
    stream.write_all(b"0\r\n\r\n").await.unwrap();
    stream.flush().await.unwrap();

    let mut raw_res = Vec::new();
    timeout(TEST_TIMEOUT, stream.read_to_end(&mut raw_res))
        .await
        .expect("chunked response read timed out")
        .expect("chunked response read failed");

    let chunked_res = parse_http_response(&raw_res);
    assert_eq!(chunked_res.status_line, "HTTP/1.1 200 OK");
    assert_eq!(chunked_res.body, expected_body);

    timeout(TEST_TIMEOUT, handle.shutdown())
        .await
        .expect("shutdown timed out")
        .expect("shutdown failed");
}

#[tokio::test]
async fn http_put_headers_and_body_echo() {
    let handle = ServerHarness::spawn::<false, _>(UsSocketContextOptions::default(), 0, |app| {
        app.put("/resource", |mut exchange| async move {
            let tag = exchange
                .request()
                .get_header("x-put-tag")
                .unwrap_or("")
                .to_string();
            let body = exchange
                .read_body()
                .await
                .expect("read_body should succeed")
                .unwrap_or_default();
            exchange.status("200 OK").header("x-put-echo", tag);
            exchange
                .respond(Some(body), true)
                .await
                .expect("respond should succeed");
        });
    })
    .await
    .expect("server spawn should succeed");

    let put_payload = b"updated-resource-payload-\x00\x7f\xff";
    let mut put_req = format!(
        "PUT /resource HTTP/1.1\r\nHost: localhost\r\nX-Put-Tag: rev-42\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        put_payload.len()
    )
    .into_bytes();
    put_req.extend_from_slice(put_payload);

    let res = send_raw_http(handle.local_addr(), &put_req).await;
    assert_eq!(res.status_line, "HTTP/1.1 200 OK");
    assert_eq!(res.header("x-put-echo"), Some("rev-42"));
    assert_eq!(res.body, put_payload);

    timeout(TEST_TIMEOUT, handle.shutdown())
        .await
        .expect("shutdown timed out")
        .expect("shutdown failed");
}

#[tokio::test]
async fn http_max_body_size_rejects_oversized_payload() {
    let (err_tx, err_rx) = oneshot::channel::<HttpError>();
    let err_tx = Arc::new(Mutex::new(Some(err_tx)));

    let handle =
        ServerHarness::spawn::<false, _>(UsSocketContextOptions::default(), 0, move |app| {
            app.max_body_size(64);
            app.post("/upload", move |mut exchange| {
                let err_tx = Arc::clone(&err_tx);
                async move {
                    match exchange.read_body().await {
                        Ok(_) => {
                            exchange.status("200 OK");
                            let _ = exchange.respond(Some(b"unexpected".to_vec()), true).await;
                        }
                        Err(err) => {
                            if let Some(tx) = err_tx.lock().await.take() {
                                let _ = tx.send(err.clone());
                            }
                            exchange.status("413 Payload Too Large");
                            let _ = exchange
                                .respond(Some(err.to_string().into_bytes()), true)
                                .await;
                        }
                    }
                }
            });
        })
        .await
        .expect("server spawn should succeed");

    let oversized = vec![b'A'; 128];
    let mut req = format!(
        "POST /upload HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        oversized.len()
    )
    .into_bytes();
    req.extend_from_slice(&oversized);

    let res = send_raw_http(handle.addr(), &req).await;
    assert_eq!(res.status_line, "HTTP/1.1 413 Payload Too Large");

    // A known length is rejected before the handler runs. A chunked upload
    // must also inform the already-running handler of the limit.
    let mut err_rx = err_rx;
    assert!(matches!(
        err_rx.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    let mut chunked = b"POST /upload HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n80\r\n".to_vec();
    chunked.extend_from_slice(&oversized);
    chunked.extend_from_slice(b"\r\n0\r\n\r\n");
    assert_eq!(
        send_raw_http(handle.addr(), &chunked).await.status_line,
        "HTTP/1.1 413 Payload Too Large"
    );
    let observed_err = timeout(TEST_TIMEOUT, err_rx)
        .await
        .expect("waiting for handler error timed out")
        .expect("handler error channel closed");
    assert_eq!(observed_err, HttpError::PayloadTooLarge { limit: 64 });

    timeout(TEST_TIMEOUT, handle.shutdown())
        .await
        .expect("shutdown timed out")
        .expect("shutdown failed");
}

#[tokio::test]
async fn http_client_abort_mid_handler_does_not_crash() {
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let (result_tx, result_rx) = oneshot::channel::<Result<(), HttpError>>();
    let result_tx = Arc::new(Mutex::new(Some(result_tx)));

    let entered_srv = Arc::clone(&entered);
    let release_srv = Arc::clone(&release);

    let handle =
        ServerHarness::spawn::<false, _>(UsSocketContextOptions::default(), 0, move |app| {
            app.get("/slow", move |exchange| {
                let entered = Arc::clone(&entered_srv);
                let release = Arc::clone(&release_srv);
                let result_tx = Arc::clone(&result_tx);
                async move {
                    entered.notify_one();
                    release.notified().await;

                    // Wait briefly for the event loop to process the client's TCP FIN/RST
                    // before attempting to write the response.
                    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
                    while !exchange.is_aborted() && tokio::time::Instant::now() < deadline {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }

                    let res = exchange.respond(Some(b"too late".to_vec()), true).await;
                    if let Some(tx) = result_tx.lock().await.take() {
                        let _ = tx.send(res);
                    }
                }
            });

            app.get("/health", |exchange| async move {
                let _ = exchange.respond(Some(b"alive".to_vec()), true).await;
            });
        })
        .await
        .expect("server spawn should succeed");

    // Connect and send a request, wait until handler is running, then abruptly drop the socket.
    let mut stream = timeout(TEST_TIMEOUT, TcpStream::connect(handle.addr()))
        .await
        .expect("TCP connect timed out")
        .expect("TCP connect failed");
    stream
        .write_all(b"GET /slow HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    stream.flush().await.unwrap();

    timeout(TEST_TIMEOUT, entered.notified())
        .await
        .expect("handler never started");

    drop(stream);
    release.notify_one();

    let handler_res = timeout(TEST_TIMEOUT, result_rx)
        .await
        .expect("waiting for handler result timed out")
        .expect("handler result channel closed");
    assert_eq!(handler_res, Err(HttpError::Aborted));

    // Confirm server remains completely healthy for subsequent requests.
    let health = send_raw_http(
        handle.addr(),
        b"GET /health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(health.status_line, "HTTP/1.1 200 OK");
    assert_eq!(health.body, b"alive");

    timeout(TEST_TIMEOUT, handle.shutdown())
        .await
        .expect("shutdown timed out")
        .expect("shutdown failed");
}

#[tokio::test]
async fn http_dropped_exchange_returns_500_fallback() {
    let handle = ServerHarness::spawn::<false, _>(UsSocketContextOptions::default(), 0, |app| {
        app.get("/drop", |exchange| async move {
            drop(exchange);
        });
    })
    .await
    .expect("server spawn should succeed");

    let res = send_raw_http(
        handle.addr(),
        b"GET /drop HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(res.status_line, "HTTP/1.1 500 Internal Server Error");

    timeout(TEST_TIMEOUT, handle.shutdown())
        .await
        .expect("shutdown timed out")
        .expect("shutdown failed");
}

#[tokio::test]
async fn http_panicking_handler_does_not_crash_server() {
    let handle = ServerHarness::spawn::<false, _>(UsSocketContextOptions::default(), 0, |app| {
        app.get("/panic", |exchange| async move {
            let _keep_alive_until_unwind = exchange;
            panic!("intentional handler panic for integration test");
        });

        app.get("/ok", |exchange| async move {
            let _ = exchange
                .respond(Some(b"still-healthy".to_vec()), true)
                .await;
        });
    })
    .await
    .expect("server spawn should succeed");

    let res = send_raw_http(
        handle.addr(),
        b"GET /panic HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(res.status_line, "HTTP/1.1 500 Internal Server Error");

    let ok_res = send_raw_http(
        handle.addr(),
        b"GET /ok HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(ok_res.status_line, "HTTP/1.1 200 OK");
    assert_eq!(ok_res.body, b"still-healthy");

    timeout(TEST_TIMEOUT, handle.shutdown())
        .await
        .expect("shutdown timed out")
        .expect("shutdown failed");
}

#[tokio::test]
async fn http_parser_rejects_invalid_host_and_lengths_using_chunk_state_bits() {
    let server = async_uws::App::new()
        .post("/", |_| async { "unexpected" })
        .bind("127.0.0.1:0")
        .await
        .unwrap();
    // The top byte of the parser's 64-bit length is reserved for chunk state.
    for headers in [
        "Host: user@localhost",
        "Host: localhost\r\nHost: other",
        "Host: localhost\r\nContent-Length: 72057594037927936",
    ] {
        let request = format!("POST / HTTP/1.1\r\n{headers}\r\nConnection: close\r\n\r\n");
        let response = send_raw_http(server.local_addr(), request.as_bytes()).await;
        assert_eq!(
            response.status_line, "HTTP/1.1 400 Bad Request",
            "{headers}"
        );
    }
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn http_options_asterisk_reaches_handler() {
    let server = async_uws::App::new()
        .options("/*", |request| async move { request.uri.to_string() })
        .bind("127.0.0.1:0")
        .await
        .unwrap();
    let response = send_raw_http(
        server.local_addr(),
        b"OPTIONS * HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(response.body, b"*");
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn http_paused_upload_resumes_and_trailers_leave_keep_alive_intact() {
    let gate = Arc::new(Notify::new());
    let reader = gate.clone();
    let server = async_uws::App::new()
        .post("/", move |request| {
            let reader = reader.clone();
            async move {
                reader.notified().await;
                request.collect().await.unwrap()
            }
        })
        .get("/", |_| async { "next" })
        .bind("127.0.0.1:0")
        .await
        .unwrap();
    timeout(TEST_TIMEOUT, async {
        let mut socket = TcpStream::connect(server.local_addr()).await.unwrap();
        socket.write_all(b"POST / HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\nTrailer: X-End\r\n\r\n").await.unwrap();
        // Fill the body channel while the handler is gated, then send the
        // final chunk only once the socket has resumed reading.
        let mut chunks = Vec::new();
        for byte in b'a'..=b'z' {
            chunks.extend_from_slice(&[b'1', b'\r', b'\n', byte, b'\r', b'\n']);
        }
        socket.write_all(&chunks).await.unwrap();
        while server.stats().body_pauses == 0 {
            tokio::task::yield_now().await;
        }
        gate.notify_one();
        while server.stats().body_resumes == 0 {
            tokio::task::yield_now().await;
        }
        socket.write_all(b"1\r\n!\r\n0\r\nX-End: yes\r\n\r\n").await.unwrap();
        let mut first = Vec::new();
        while !first.ends_with(b"\r\n\r\n") {
            first.push(socket.read_u8().await.unwrap());
        }
        let mut body = [0; 27];
        socket.read_exact(&mut body).await.unwrap();
        assert_eq!(&body, b"abcdefghijklmnopqrstuvwxyz!");
        socket.write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n").await.unwrap();
        let mut next = Vec::new();
        socket.read_to_end(&mut next).await.unwrap();
        assert_eq!(parse_http_response(&next).body, b"next");
    }).await.unwrap();
    server.shutdown().await.unwrap();
}
