## Choose your crate

Start with the interface that fits your application. Cargo pulls in the layers below it automatically.

@cards

## How a request moves through the stack

Suppose a client sends `GET /visits`. The native loop parses the request. The C bridge exposes it to Rust, where `uwebsockets_rs` calls your registered callback. If you use `async_uws`, the wrapper turns the request into owned data and runs your handler on Tokio.

The response travels back to the event loop for writing. That division explains why an async handler can wait for a database query, while a synchronous callback should return promptly.

## What to read first

- **Building a service?** [Run the HTTP tutorial](quickstart.html), then add [shared state](http.html) and a [WebSocket route](websocket.html).
- **Integrating an existing event loop?** Start with [callbacks and socket lifetimes](sync.html).
- **Maintaining a native installation?** Check [build modes and ABI compatibility](native.html) before changing any headers.

All examples target the published **0.2.1** stack. For existing applications, see [upgrading from 0.1](migration.html).
