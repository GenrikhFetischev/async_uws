## What the sys crate provides

`libuwebsockets-sys` builds the native code, generates raw Rust declarations with bindgen and supplies linker directives. Most users only need a wrapper in `Cargo.toml`. Add the sys crate directly when writing a binding or maintaining an existing FFI consumer.

The crate maintains its own [C bridge](https://github.com/GenrikhFetischev/libuwebsockets-sys/tree/c3e43681eca11d7d53f023ab230d6fab23977a9c/native/capi). The 0.2.1 release combines that bridge with [uWebSockets](https://github.com/uNetworking/uWebSockets/tree/05e6c8b55b4d28293cf23570f0f61318f8600560) and [uSockets](https://github.com/uNetworking/uSockets/tree/86097c490263ab662d62e8e7b541390bdec7d149) at reviewed revisions. A small adapter exposes operations the wrappers need for loop dispatch and response cleanup.

## Select a build mode

Both wrappers forward these features to the sys crate. The default `vendored` feature builds uWebSockets and uSockets. The optional `bundled` feature also builds libuv, zlib and OpenSSL and enables TLS.

| Build | Default features | Explicit features |
| --- | --- | --- |
| All libraries from source, TLS | On | `bundled` |
| All libraries from source, plain | Off | `bundled-libuv`, `bundled-zlib` |
| System dependencies, TLS | On | None |
| System dependencies, plain | Off | `vendored` |
| Installed archive, TLS | Off | `tls` |
| Installed archive, plain | Off | None |

Use this dependency for plain HTTP with no system libuv, zlib or OpenSSL requirement.

```toml
async_uws = { version = "0.2.1", default-features = false, features = ["bundled-libuv", "bundled-zlib"] }
```

You can also select individual libraries. For example, add `bundled-libuv` to a default build to use system zlib and OpenSSL with a source build of libuv. Each individual feature enables `vendored`. The `bundled-openssl` feature also enables `tls`. Cargo combines features across the dependency graph.

Enabling `tls` compiles TLS support. To serve HTTPS, also configure a certificate and key using `App::tls` and `TlsConfig`. The quickstart listener uses plain HTTP even with the default features.

## Use system dependencies

For the default build, use `async_uws = "0.2.1"` and install the development libraries for your platform. Plain builds can omit OpenSSL and its discovery commands.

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

Check discovery with `pkg-config --modversion libuv openssl zlib`.

## Install a system archive

Use this route if you manage the native library separately. Start with the [system dependencies](#use-system-dependencies), Git, Python 3.9+ and `ar`. The following commands check out the exact sys revision used by 0.2.1 and install a plain build into a dedicated prefix.

```bash
git clone https://github.com/GenrikhFetischev/libuwebsockets-sys.git
cd libuwebsockets-sys
git checkout c3e43681eca11d7d53f023ab230d6fab23977a9c
git submodule update --init --recursive
prefix="$HOME/.local/uws-021-plain"
python3 scripts/install-native.py --prefix "$prefix" --mode plain
export PKG_CONFIG_PATH="$prefix/lib/pkgconfig${PKG_CONFIG_PATH:+:$PKG_CONFIG_PATH}"
pkg-config --cflags --libs uwebsockets
```

Return to your application in the same shell and use this dependency line. Run `cargo build`. This combination selects a system archive without TLS.

```toml
async_uws = { version = "0.2.1", default-features = false }
```

For a TLS build, use a separate prefix, install with `--mode tls` and add `features = ["tls"]`. To bypass discovery of the archive, set both `UWS_LIB_DIR` and `UWS_INCLUDE_DIR` to its `lib` and `include` directories.

## Respect the FFI boundary

The sys types carry raw pointers. The caller must enforce object lifetimes, thread affinity and matching TLS flags. Keep request pointers within their callback, avoid unwinding through a C callback and release an owned loop handle exactly once after its final use. The [sync wrapper](sync.html) encodes many of these constraints in Rust types.

@ref libuwebsockets-sys
