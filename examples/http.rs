use std::time::Duration;

use tokio::sync::{broadcast, oneshot};
use tokio::time::sleep;

use async_uws::app::App;
use async_uws::uwebsockets_rs::UsSocketContextOptions;
use async_uws::HttpExchange;

#[derive(Clone)]
struct SharedData {
    pub data: String,
}

#[tokio::main]
async fn main() {
    let opts = UsSocketContextOptions {
        key_file_name: None,
        cert_file_name: None,
        passphrase: None,
        dh_params_file_name: None,
        ca_file_name: None,
        ssl_ciphers: None,
        ssl_prefer_low_memory_usage: None,
    };

    let shared_data = SharedData {
        data: "String containing data".to_string(),
    };

    let (sink, stream) = oneshot::channel::<()>();
    let (b_sink, mut b_stream) = broadcast::channel::<()>(1);
    tokio::spawn(async move {
        let _ = b_stream.recv().await;
        sink.send(()).unwrap();
    });
    let mut app = App::new(opts, Some(stream));
    app.data(shared_data);
    app.data(b_sink);

    app.get("/get", get_handler)
        .post("/post", post_handler)
        .post("/post/stream", body_stream)
        .get("/closure", move |exchange: HttpExchange<false>| async {
            println!("Closure Handler started");
            sleep(Duration::from_secs(1)).await;
            println!("Closure Ready to respond");
            let _ = exchange
                .respond(Some("Closure it's the response".as_bytes().to_vec()), true)
                .await;
        })
        .listen(
            3001,
            Some(|listen_socket| {
                println!("{listen_socket:#?}");
            }),
        )
        .run();
    println!("Server exiting");
}

async fn post_handler(mut exchange: HttpExchange<false>) {
    let body = exchange
        .read_body()
        .await
        .ok()
        .flatten()
        .unwrap_or_else(|| b"There is no body".to_vec());
    let body_str = String::from_utf8_lossy(&body);
    println!("{body_str}");

    let _ = exchange.respond(Some(b"Thanks".to_vec()), true).await;
}

async fn body_stream(mut exchange: HttpExchange<false>) {
    if let Ok(Some(mut stream)) = exchange.take_body_stream() {
        while let Some(chunk_result) = stream.next_chunk().await {
            match chunk_result {
                Ok(chunk) => {
                    println!("{}", String::from_utf8_lossy(&chunk));
                }
                Err(err) => {
                    eprintln!("Error reading body chunk: {err}");
                    break;
                }
            }
        }
    }

    let _ = exchange.respond(Some(b"Thanks".to_vec()), true).await;
}

async fn get_handler(mut exchange: HttpExchange<false>) {
    let data = exchange.data::<SharedData>().unwrap();
    println!("Shared data: {}", data.data);
    let path = exchange.request().full_url.clone();
    exchange.header("response-for-origin", path);
    exchange.status("201");
    let _ = exchange
        .respond(Some(b"it's the response".to_vec()), true)
        .await;
}
