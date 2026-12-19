## Add an echo route

Keep the [quickstart dependencies](quickstart.html#create-a-project). Replace `src/main.rs` with this server and run `cargo run`. The same port now serves ordinary HTTP and WebSocket upgrades.

@include echo.rs

Open [http://127.0.0.1:8080/](http://127.0.0.1:8080/) locally. Seeing `Echo at /echo` confirms that the HTTP route works. A WebSocket client must request an upgrade at `/echo` to start a session.

## Send a message

In a second terminal with **Node.js 22.4 or newer**, run this client. It sends a text frame as soon as the handshake finishes and closes after receiving the echo.

```bash
node -e '
const ws = new WebSocket("ws://127.0.0.1:8080/echo");
ws.onopen = () => ws.send("hello");
ws.onmessage = event => {
  console.log(event.data);
  ws.close();
};
'
```

You should see `hello` once. The server stays available for another connection. Press Ctrl+C in its terminal when finished.

## Understand the session

Each successful upgrade starts a fresh handler. `recv().await` yields a typed message or `None` when the receiver finishes. The example echoes text and binary data, exits on close and skips control frames. Invalid UTF-8 in a text frame causes a close with code 1007.

## Keep slow peers bounded

Awaiting each `send` keeps the handler from creating an unbounded list of pending sends. Set payload and backpressure limits in `WsConfig` for your application. If a producer outpaces a client, decide whether to pause the producer, drop stale updates or close the connection.

For one large binary message, `send_stream` accepts a bounded Tokio channel of byte chunks. Dropping its sender finishes the message. Cancelling midway can close the connection. A successful `flush` describes local write progress. Use an application-level acknowledgement if delivery matters.

@ref async_uws
