use async_uws::{App, Request};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let server = App::new()
        .get("/", |_: Request| async { "Hello, Rust!" })
        .bind("127.0.0.1:8080")
        .await?;

    println!("Listening on {}", server.local_addr());
    tokio::signal::ctrl_c().await?;
    server.shutdown().await?;
    Ok(())
}
