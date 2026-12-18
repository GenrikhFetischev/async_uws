//! Local sequential keep-alive latency probe. Client and server share a machine.
use async_uws::App;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mode = std::env::args().nth(1);
    if mode.as_deref() == Some("sync") {
        use uwebsockets_rs::{app::App as SyncApp, listen_socket::ListenSocket};
        SyncApp::new(Default::default())?
            .get("/", |res, _| res.end(Some(b"ok"), false))
            .listen_addr(
                "127.0.0.1:0".parse()?,
                Some(|socket: Option<ListenSocket>| {
                    println!("{}", socket.unwrap().local_port().unwrap());
                }),
            )
            .run();
        return Ok(());
    }
    let server = App::new()
        .get("/", |_| async { "ok" })
        .bind("127.0.0.1:0")
        .await?;
    if mode.as_deref() == Some("async") {
        println!("{}", server.local_addr().port());
        std::future::pending::<()>().await;
    }
    let mut client = TcpStream::connect(server.local_addr()).await?;
    client.set_nodelay(true)?;
    let mut samples = Vec::with_capacity(10000);
    let mut bytes = [0u8; 2048];
    tokio::time::timeout(Duration::from_secs(30), async {
        for i in 0..11000 {
            let start = Instant::now();
            client
                .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
                .await?;
            let mut used = 0;
            while !bytes[..used].ends_with(b"\r\n\r\nok") {
                let n = client.read(&mut bytes[used..]).await?;
                if n == 0 {
                    return Err(std::io::Error::other("unexpected response"));
                }
                used += n;
            }
            if i >= 1000 {
                samples.push(start.elapsed());
            }
        }
        Ok::<(), std::io::Error>(())
    })
    .await??;
    drop(client);
    server.shutdown().await?;
    samples.sort_unstable();
    println!(
        "10000 requests, p50 {:?}, p99 {:?}, {:.0} req/s",
        samples[4999],
        samples[9899],
        10000.0 / samples.iter().sum::<Duration>().as_secs_f64()
    );
    Ok(())
}
