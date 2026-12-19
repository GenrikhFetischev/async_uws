## Install the prerequisites

Use stable Rust with Cargo. If you need the toolchain, follow [Rust’s installation guide](https://www.rust-lang.org/tools/install). This tutorial uses the `bundled` feature introduced in 0.2.1. Cargo builds libuv, zlib and OpenSSL from source alongside the engine. You need C11 and C++17 compilers, libclang, Perl and Make.

### Debian or Ubuntu

```bash
sudo apt-get update
sudo apt-get install -y build-essential libclang-dev perl
```

### macOS

Install Xcode Command Line Tools with `xcode-select --install` if needed. Check that `perl -v` and `make --version` work in your shell.

If you already have the system libraries, use the [default build](native.html#use-system-dependencies) to save compilation time. Windows is currently unsupported.

## Create a project

```bash
cargo new hello-uws
cd hello-uws
```

Replace the existing `[dependencies]` section in `Cargo.toml` with the following. Tokio provides the async runtime and the Ctrl+C signal handler.

@include Cargo.toml

## Serve a request

Replace `src/main.rs` with this program. The server listens only on your machine.

@include hello.rs

`App::new()` starts a configuration builder. The `get` call registers a route and its handler. Rust can turn the returned string into an HTTP response because it implements `IntoResponse`. The `bind` future starts the server and returns a handle once the listener is ready.

## Run and verify

In the project directory, run `cargo run`. The first build compiles C and C++ sources and generates Rust bindings. Wait for `Listening on 127.0.0.1:8080`, then use a second terminal.

```bash
curl -i http://127.0.0.1:8080/
```

Look for **200 OK** and the body `Hello, Rust!`. Press **Ctrl+C** in the server terminal. The program awaits shutdown before it exits.

> If the port is busy, change `8080` in both the code and the curl command. In tests, bind to `127.0.0.1:0` and read `server.local_addr()` to use an available port.

Next, keep this project and replace the handler with a [visit counter and POST endpoint](http.html).
