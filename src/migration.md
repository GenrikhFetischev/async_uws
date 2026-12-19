## Updating from 0.2.0

Version 0.2.1 keeps ABI 2 and the existing defaults. To build libuv, zlib and OpenSSL from source, enable `bundled` as shown in the [quickstart](quickstart.html). See [build modes](native.html#select-a-build-mode) for plain HTTP and individual library options.

The steps below cover the move from 0.1 to 0.2.

## Upgrade the dependency graph

Update every direct dependency on `async_uws`, `uwebsockets_rs` and `libuwebsockets-sys` to `0.2.1` together. Keep only the crates you use directly. Cargo treats 0.1 and 0.2 as incompatible, and a single graph can have only one provider with `links = "uwebsockets"`.

```bash
cargo build
cargo tree -i libuwebsockets-sys
cargo tree -e features -i libuwebsockets-sys
cargo test --locked
```

Review the resulting lockfile. You should see one `libuwebsockets-sys v0.2.1` shared by both wrappers if you use both. Cargo combines features across dependencies. If you intended a plain build, check that no dependency enables TLS.

## Rebuild native consumers

The high-level handler signatures stay the same. Rebuild binaries and native consumers against the new bindings. For a system installation, [install the archive and both headers](native.html#install-a-system-archive) together. The build no longer falls back to bundled headers for system libraries.

The expected ABI revision is **2**. In `libuwebsockets.h`, check `UWS_ABI_REVISION` and `UWS_ABI_TLS`. In `libusockets.h`, check `USOCKETS_ABI_REVISION` and `USOCKETS_ABI_TLS`. Both TLS flags must match the selected mode (0 plain, 1 TLS).

## Update raw pre-open callbacks

This step applies to direct users of `us_socket_context_on_pre_open`. The callback now takes the socket context, descriptor, IP pointer and IP length. It still returns the descriptor. Here is a pass-through C callback.

```c
static LIBUS_SOCKET_DESCRIPTOR pre_open(
    struct us_socket_context_t *context,
    LIBUS_SOCKET_DESCRIPTOR fd, char *ip, int ip_length
) {
    (void) context;
    (void) ip;
    (void) ip_length;
    return fd;
}
```

Update the signature at the source. Casting a descriptor-only function pointer leaves the calling convention mismatch in place.

## Diagnose build failures

| Symptom | First check |
| --- | --- |
| bindgen cannot find libclang | Install libclang or the Xcode tools. Point `LIBCLANG_PATH` at the library directory if discovery fails. |
| OpenSSL or libuv missing | Run `pkg-config --modversion openssl libuv` in the shell that runs Cargo. |
| ABI or TLS mismatch | Check the selected prefix, both headers, archive and Cargo features together. |
| Two crates link to uwebsockets | Upgrade any dependency still pulling in the 0.1 stack. Review workspace patches as well. |
| Address already in use | Stop the previous example or change the listener and client ports together. |

Use `cargo build -vv` for discovery details. If you need to roll back, restore the previous manifests and lockfile together, select the matching native installation and rebuild.

## Find the right repository

Report async handler or session issues in [async_uws](https://github.com/GenrikhFetischev/async_uws/issues), callback problems in [uwebsockets_rs](https://github.com/GenrikhFetischev/uwebsockets_rs/issues) and native build failures in [libuwebsockets-sys](https://github.com/GenrikhFetischev/libuwebsockets-sys/issues). Include the target, Rust version, crate versions and feature set.
