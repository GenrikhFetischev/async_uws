# Rust Async HTTP and WebSocket Server

[uWS Rust guide](https://genrikhfetischev.github.io/async_uws/) · [Quickstart](https://genrikhfetischev.github.io/async_uws/quickstart.html) · [HTTP and shared state](https://genrikhfetischev.github.io/async_uws/http.html) · [WebSocket echo](https://genrikhfetischev.github.io/async_uws/websocket.html) · [API reference](https://docs.rs/async_uws/0.2.0/)

## Migration to 0.2.0

Upgrade both wrappers and any direct `libuwebsockets-sys` dependency to
0.2.0 together. High-level handlers keep their signatures. Rebuild native
consumers and reinstall system libraries with matching ABI 2 headers and TLS mode.

## Migration to 0.1.0

Use [App](examples/builder.rs) in place of AppStruct and ServerHarness::spawn.
Register shared data and routes before bind. Pass an explicit address such as
`127.0.0.1:0` for a loopback listener on a free port, then read server.local_addr().
Call server.shutdown().await for graceful shutdown.

HTTP handlers receive Request and return IntoResponse. Header values preserve
raw bytes. Use get_exchange for explicit control and consume the exchange once.
Body::stream writes chunked responses. Body::sized_stream takes a length
and closes an incomplete response. WebSocket::recv returns a typed Message
with Text, Binary, Ping, Pong or Close variants. WebSocket::send_stream takes a bounded
channel of binary chunks. Dropping the sender ends the message. Cancelling an
incomplete send can close the connection. A successful flush does not confirm
peer receipt.

Default features enable vendored native sources and TLS. For a plain vendored
build disable defaults and enable `vendored`.

## Local checks

Run `cargo test --locked` in a standalone checkout to test against the published
dependencies. The parent workspace uses local overrides for coordinated changes.

## Usage

Add `async_uws` to your `Cargo.toml`:

```toml
[dependencies]
async_uws = "0.2.0"
```

Native library compilation and linking (`libuv`, `openssl`, `zlib`, and the C++ standard library) are handled automatically by [`libuwebsockets-sys`](https://github.com/GenrikhFetischev/libuwebsockets-sys) — no custom `build.rs` is required in downstream crates.

## System Prerequisites

See the [`libuwebsockets-sys` README](https://github.com/GenrikhFetischev/libuwebsockets-sys#readme) for required system libraries (`libuv`, `openssl`, `zlib`, `pkg-config`, `libclang`), platform-specific installation steps, and build configuration options.

### Windows Users

Unfortunately this library doesn't currently support Windows, but please don't hesitate sending a PR for Windows support at [`libuwebsockets-sys`](https://github.com/GenrikhFetischev/libuwebsockets-sys).

## Troubleshooting

If you encounter errors during compilation or linking:

- Verify that all system prerequisites listed in the [`libuwebsockets-sys` README](https://github.com/GenrikhFetischev/libuwebsockets-sys#readme) are installed.
- Use `cargo clean` to remove any stale build outputs and then `cargo build` to recompile the project.
- For verbose output that can help with diagnosing build issues, run `cargo build -vv`.

## Contributing

If you encounter any issues or have improvements to suggest, please open an issue or a pull request in the repository.
Your contributions are welcome to help make this project more robust and easier to use for the Rust community.
