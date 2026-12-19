use async_uws::{App, Message, Request, WebSocket};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let server = App::new()
        .get("/", |_: Request| async { "Echo at /echo" })
        .ws("/echo", |mut ws: WebSocket| async move {
            while let Some(msg) = ws.recv().await {
                match msg {
                    Message::Text(_) | Message::Binary(_) => ws.send(msg).await?,
                    Message::Close(..) => break,
                    _ => continue,
                }
            }
            Ok(())
        })
        .bind("127.0.0.1:8080")
        .await?;

    tokio::signal::ctrl_c().await?;
    server.shutdown().await?;
    Ok(())
}
