## Share a counter

Use the [quickstart project](quickstart.html#create-a-project) and replace `src/main.rs`. This version registers one counter for the whole application and two routes.

@include routes.rs

`data` stores the counter by type. The GET handler retrieves that same type from each request. Registering a different type would make the lookup return `None`. Here `expect` checks an invariant established by the builder.

An atomic increment gives each request a distinct visit number. Relaxed ordering is enough for the counter because no other shared data depends on the order of those increments.

## Exercise both routes

Start the server with `cargo run`. In another terminal, try these requests in order.

```bash
curl -sS http://127.0.0.1:8080/visits; echo
curl -sS http://127.0.0.1:8080/visits; echo
curl -sS --data-binary 'hello' http://127.0.0.1:8080/echo; echo
```

Expect `Visit 1`, `Visit 2` and `hello`. Restarting the process resets the counter.

## Choose a body strategy

`collect().await` consumes the request and returns all body bytes or an `HttpError`. The handler returns that result directly. Both outcomes implement `IntoResponse`. Use this approach for small, bounded payloads.

For larger uploads, take the body once with `take_body()` and process chunks as they arrive. Read required headers before consuming the request. Header values can contain non-UTF-8 bytes, so handle conversion errors explicitly.

| Response type | When to use it |
| --- | --- |
| `String` or `Bytes` | You already have the complete payload. |
| `Body::stream` | The final size is unknown. The response uses chunked transfer. |
| `Body::sized_stream` | You know the exact byte count. A short stream closes the connection. |

## Handle cancellation

For long work, race the operation against `req.cancelled()` using `tokio::select!`. That future resolves on client disconnect or server shutdown. Drop pending work when it no longer has a consumer. Use `get_exchange` for direct response control and complete the exchange exactly once.

@ref async_uws
