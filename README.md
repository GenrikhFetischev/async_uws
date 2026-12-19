# uWS Rust documentation

[Open the guide](https://genrikhfetischev.github.io/async_uws/)

This branch hosts the shared 0.2.0 guide for async_uws, uwebsockets_rs and libuwebsockets-sys. GitHub Pages serves the static files in `docs/` from this branch. Crate development stays on its own branches.

## Contributing

Edit Markdown files in `src/`. The page order, titles and navigation live in `build.mjs`. An `@include hello.rs` line embeds the tested source from `examples/`. The `@ref` and `@cards` directives generate reference links and the crate selector.

Use Node.js 24 and npm. The example checks also need Python 3, Rust, the native dependencies described in the quickstart and available loopback ports 8080 and 8081.

```sh
npm ci --ignore-scripts
npm run build
python3 smoke.py
python3 -m http.server 8000 --bind 127.0.0.1 --directory docs
```

Preview at http://127.0.0.1:8000/. Include the generated `docs/` files alongside source changes in your commit. Relative links work under the project prefix. No build tools or third-party scripts run in the reader’s browser.

## Links for repository maintainers

- [Async quickstart](https://genrikhfetischev.github.io/async_uws/quickstart.html)
- [Synchronous callbacks](https://genrikhfetischev.github.io/async_uws/sync.html)
- [Native builds and FFI](https://genrikhfetischev.github.io/async_uws/native.html)
