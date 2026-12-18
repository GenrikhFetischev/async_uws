use async_uws::{App, Request, WebSocket};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let server = App::new()
        .get("/", |_: Request| async { "Hello, world!" })
        .ws("/echo", |mut ws: WebSocket| async move {
            while let Some(message) = ws.recv().await {
                ws.send(message).await?;
            }
            Ok(())
        })
        .bind("127.0.0.1:8080")
        .await?;
    tokio::signal::ctrl_c().await?;
    server.shutdown().await?;
    Ok(())
}
