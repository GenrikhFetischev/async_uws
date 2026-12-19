use uwebsockets_rs::app::App;
use uwebsockets_rs::listen_socket::ListenSocket;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut app = App::new(Default::default())?;
    app.get("/", |res, _req| {
        res.end(Some(b"Hello from the loop"), true);
    });
    let address = "127.0.0.1:8081".parse()?;
    app.listen_addr(address, Some(|socket: Option<ListenSocket>| {
        if socket.is_none() {
            eprintln!("Could not bind port 8081");
        }
    }));
    app.run();
    Ok(())
}
