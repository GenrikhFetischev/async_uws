## What the sys crate provides

`libuwebsockets-sys` builds the native code, generates raw Rust declarations with bindgen and supplies linker directives. Most users only need a wrapper in `Cargo.toml`. Add the sys crate directly when writing a binding or maintaining an existing FFI consumer.

The crate maintains its own [C bridge](https://github.com/GenrikhFetischev/libuwebsockets-sys/tree/ddde50c1129c9d3f17395a53b786c75bb1f1b21a/native/capi). The 0.2.0 release combines that bridge with [uWebSockets](https://github.com/uNetworking/uWebSockets/tree/05e6c8b55b4d28293cf23570f0f61318f8600560) and [uSockets](https://github.com/uNetworking/uSockets/tree/86097c490263ab662d62e8e7b541390bdec7d149) at reviewed revisions. A small adapter exposes operations the wrappers need for loop dispatch and response cleanup.

## Select a build mode

Both wrappers forward `vendored` and `tls` to the same native provider. Choose one row and apply it consistently to all direct dependencies.

| Build | Default features | Explicit features |
| --- | --- | --- |
| Bundled engine, TLS support | On | None |
| Bundled engine, plain | Off | `vendored` |
| Installed archive, TLS support | Off | `tls` |
| Installed archive, plain | Off | None |

For a plain HTTP server with a bundled engine, replace the dependency line in your application with:

```toml
async_uws = { version = "0.2.0", default-features = false, features = ["vendored"] }
```

Enabling `tls` compiles TLS support. To serve HTTPS, also configure a certificate and key using `App::tls` and `TlsConfig`. The quickstart listener uses plain HTTP even with the default features.

## Install a system archive

Use this route if you manage the native library separately. Start with the [build prerequisites](quickstart.html#install-the-prerequisites), Git, Python 3.9+ and `ar`. The following commands check out the exact sys revision used by 0.2.0 and install a plain build into a dedicated prefix.

```bash
git clone https://github.com/GenrikhFetischev/libuwebsockets-sys.git
cd libuwebsockets-sys
git checkout ddde50c1129c9d3f17395a53b786c75bb1f1b21a
git submodule update --init --recursive
prefix="$HOME/.local/uws-020-plain"
python3 scripts/install-native.py --prefix "$prefix" --mode plain
export PKG_CONFIG_PATH="$prefix/lib/pkgconfig${PKG_CONFIG_PATH:+:$PKG_CONFIG_PATH}"
pkg-config --cflags --libs uwebsockets
```

Return to your application in the same shell and use this dependency line. Run `cargo build`. This combination selects a system archive without TLS.

```toml
async_uws = { version = "0.2.0", default-features = false }
```

For a TLS build, use a separate prefix, install with `--mode tls` and add `features = ["tls"]`. To bypass discovery of the archive, set both `UWS_LIB_DIR` and `UWS_INCLUDE_DIR` to its `lib` and `include` directories.

## Respect the FFI boundary

The sys types carry raw pointers. The caller must enforce object lifetimes, thread affinity and matching TLS flags. Keep request pointers within their callback, avoid unwinding through a C callback and release an owned loop handle exactly once after its final use. The [sync wrapper](sync.html) encodes many of these constraints in Rust types.

@ref libuwebsockets-sys
