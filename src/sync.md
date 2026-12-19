## Run a callback server

Choose `uwebsockets_rs` when you want to register native event-loop callbacks directly. You can serve HTTP without a Tokio runtime. Install the [same native prerequisites](quickstart.html#install-the-prerequisites), then start a separate project.

```bash
cargo new loop-server
cd loop-server
```

Replace the dependencies section of `Cargo.toml`.

@include sync.toml

Put the following in `src/main.rs`.

@include sync.rs

Run `cargo run` and request `curl http://127.0.0.1:8081/` from another terminal. Expect `Hello from the loop`. Press Ctrl+C to stop the process. This example uses the default process signal behavior.

## Follow the callback lifetime

`listen_addr` reports whether binding succeeded through its optional callback. `run` drives the loop on the calling thread. Each GET callback borrows a request and receives a response. The call to `end` consumes the response. Its second argument requests connection closure after the reply.

Read URL, header and query values while the callback is active. Copy anything you will need later into owned Rust data. A WebSocket callback also receives a temporary borrow. A handle from `ws.handle()` lets you refer to the socket later on the same loop. Handle closure between obtaining the handle and using it.

## Return work to the loop

A long callback holds up other sockets on that loop. For slow operations:

1. Copy the work input and assign a request ID. Keep the pending response on the owning loop.
2. Register `on_aborted` to remove that ID if the client leaves.
3. Give the worker owned data and a cloned `EventLoopHandle`. Call `defer` to schedule completion, and handle its error if the loop has shut down.
4. On the loop, take the pending response by ID. If it is gone, discard the result. Otherwise complete it once.

For an implementation, read the [deferred HTTP example](https://github.com/GenrikhFetischev/uwebsockets_rs/blob/a8d71ac772c193dc222bd2efb2948695c000335b/examples/http.rs). If most handlers need to await work, the [Tokio wrapper](http.html) handles this handoff for you.

@ref uwebsockets_rs
