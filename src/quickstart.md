## Install the prerequisites

Use stable Rust with Cargo. If you need the toolchain, follow [Rust’s installation guide](https://www.rust-lang.org/tools/install). The default build compiles the bundled engine and C bridge. Your machine still supplies the compiler, libclang, libuv, zlib and OpenSSL.

### Debian or Ubuntu

```bash
sudo apt-get update
sudo apt-get install -y build-essential pkg-config libclang-dev \
  libuv1-dev libssl-dev zlib1g-dev
```

### macOS

Install Xcode Command Line Tools with `xcode-select --install` if needed. Then use [Homebrew](https://brew.sh/).

```bash
brew install pkg-config libuv openssl@3
export PKG_CONFIG_PATH="$(brew --prefix openssl@3)/lib/pkgconfig:${PKG_CONFIG_PATH:-}"
```

Check discovery with `pkg-config --modversion libuv openssl zlib`. The tested platforms are macOS and Linux on Intel/AMD and ARM64. Windows is currently unsupported.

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
