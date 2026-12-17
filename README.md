# Rust Async HTTP and WebSocket Server

This server is built on top of `uWebSockets`, leveraging `tokio` for asynchronous runtime support. It is suitable for
Rust applications that require high-performance non-blocking I/O operations. If asynchronous programming is not a
requirement for your project, you may consider using a synchronous Rust server instead.
If you don't need tokio you might be interested
in [libuwebsockets_rs](https://github.com/GenrikhFetischev/uwebsockets_rs) - this is a zero-dependency rust library on
top of `uWebSockets`with the same API as in original package.

## Usage

Add `async_uws` to your `Cargo.toml`:

```toml
[dependencies]
async_uws = "0.0.29"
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
