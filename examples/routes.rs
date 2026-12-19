use async_uws::{App, Request};
use std::sync::atomic::{AtomicUsize, Ordering};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let server = App::new()
        .data(AtomicUsize::new(0))
        .get("/visits", |req: Request| async move {
            let count = req.data::<AtomicUsize>().expect("counter registered");
            let visit = count.fetch_add(1, Ordering::Relaxed) + 1;
            format!("Visit {visit}")
        })
        .post("/echo", |req: Request| async move {
            req.collect().await
        })
        .bind("127.0.0.1:8080")
        .await?;

    tokio::signal::ctrl_c().await?;
    server.shutdown().await?;
    Ok(())
}
