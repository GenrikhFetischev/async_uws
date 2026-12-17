use std::time::Duration;

use tokio::sync::broadcast::Sender;
use tokio::sync::{broadcast, oneshot};

use async_uws::app::App;
use async_uws::data_storage::DataStorage;
use async_uws::uwebsockets_rs::CompressOptions;
use async_uws::uwebsockets_rs::Opcode;
use async_uws::uwebsockets_rs::UsSocketContextOptions;
use async_uws::{WebSocketSession, WsMessage, WsRouteSettings, WsUpgrade};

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
    let compressor: u32 = CompressOptions::SharedCompressor.into();
    let decompressor: u32 = CompressOptions::SharedDecompressor.into();
    let route_settings = WsRouteSettings {
        compression: compressor | decompressor,
        max_payload_length: 1024,
        idle_timeout: 800,
        max_backpressure: 1024,
        close_on_backpressure_limit: false,
        reset_idle_timeout_on_send: true,
        send_pings_automatically: true,
        max_lifetime: 111,
        ..WsRouteSettings::default()
    };
    app.data(shared_data);
    app.data(b_sink);

    app.ws(
        "/shutdown",
        route_settings.clone(),
        |mut ws| async move {
            let b_sink = ws.data::<Sender<()>>().unwrap().clone();
            let status = ws.send("hello".into()).await;
            println!("Send status: {status:#?}");

            while let Some(msg) = ws.recv().await {
                println!("{msg:#?}");
                if let WsMessage::Message(data, _) = msg {
                    println!("{data:#?}");
                    b_sink.send(()).unwrap();
                };
                let status = ws
                    .send(WsMessage::Message(
                        "asdfasdf".as_bytes().to_vec(),
                        Opcode::Text,
                    ))
                    .await;
                println!("{status:#?}");
            }
        },
        custom_upgrade,
    )
    .ws(
        "/ws-test",
        route_settings.clone(),
        handler_ws,
        custom_upgrade,
    )
    .ws("/split", route_settings, ws_split, |upgrade| {
        let _ = upgrade.default_upgrade();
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

fn custom_upgrade(upgrade: WsUpgrade<false>) {
    let req = upgrade.request();
    let Some(ws_key) = req.get_header("sec-websocket-key").map(String::from) else {
        let _ = upgrade.reject("400 Bad Request", Some(b"Missing Sec-WebSocket-Key".to_vec()));
        return;
    };
    let ws_protocol = req.get_header("sec-websocket-protocol").map(String::from);
    let ws_extensions = req.get_header("sec-websocket-extensions").map(String::from);

    let upgrade_req_info = UpgradeReqInfo {
        full_url: req.full_url.clone(),
        headers: req.headers.clone(),
    };
    let mut connection_data_storage = DataStorage::new();
    connection_data_storage.add_data(upgrade_req_info);

    let _ = upgrade.upgrade(
        ws_key,
        ws_protocol,
        ws_extensions,
        Some(connection_data_storage.into()),
    );
}

#[derive(Debug, Clone)]
struct UpgradeReqInfo {
    full_url: String,
    headers: Vec<(String, String)>,
}
async fn handler_ws(mut ws: WebSocketSession<false>) {
    let data = ws.data::<SharedData>().unwrap();
    println!("!!! Global Shared data: {}", data.data);
    let per_connection_data = ws.connection_data::<UpgradeReqInfo>().unwrap();
    println!(
        "!!! Upgrade url: {:#?}, headers: {:#?}",
        per_connection_data.full_url, per_connection_data.headers
    );

    while let Some(msg) = ws.recv().await {
        match msg {
            WsMessage::Message(bin, opcode) => {
                if opcode == Opcode::Text {
                    let msg = String::from_utf8(bin).unwrap();
                    println!("{msg}");

                    if msg.contains("close") {
                        ws.send(WsMessage::Close(1003, Some("just close".to_string())))
                            .await
                            .unwrap();
                    }
                }
            }
            WsMessage::Ping(_) => {
                println!("Got ping");
            }
            WsMessage::Pong(_) => {
                println!("Got pong");
            }
            WsMessage::Close(code, reason) => {
                println!("Got close: {code}, {reason:#?}");
                break;
            }
            WsMessage::Fragmented(bin, opcode, remaining) => {
                println!(
                    "Got fragmented message ({opcode:?}, {} bytes, {remaining} remaining)",
                    bin.len()
                );
            }
        }
        ws.send(WsMessage::Message(
            Vec::from("response to your message".as_bytes()),
            Opcode::Text,
        ))
        .await
        .unwrap();
    }
    println!("Done with that websocket!");
}

async fn ws_split(ws: WebSocketSession<false>) {
    let (sender, mut receiver) = ws.split();
    tokio::spawn(async move {
        loop {
            if let Err(e) = sender.send("Hello! I'm timer".into()).await {
                println!("Error send to socket:{e:#?}");
                break;
            }

            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    });

    while let Some(message) = receiver.recv().await {
        println!("Incoming: {message:#?}")
    }
}
