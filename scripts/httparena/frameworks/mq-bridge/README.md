# mq-bridge

[mq-bridge](https://github.com/marcomq/mq-bridge) (Rust), a message-bridging library, run as an HTTP server. Each listener is an `http -> response` route.

## Listeners

| Port | Protocol |
|------|----------|
| 8080 | HTTP/1.1 and h2c |
| 8081 | HTTP/1.1 over TLS |
| 8082 | h2c only |
| 8443 | HTTP/2 over TLS |

The TLS listeners start only when `/certs` is mounted. The endpoints are listed at the top of `src/main.rs`.

## Settings other than the defaults

- `forward_headers: ["accept-encoding"]`: handlers read no other request header. `/spec/headers` is a route of its own on the same listeners, because it returns all of them.
- `compression_enabled` with a threshold of 256 bytes (default 1024). The library compresses each response itself.
- A `metadata` middleware on the output removes `correlation_id`, which would otherwise be sent as a response header.
- mimalloc as the allocator, fat LTO and `-C target-cpu=native`.

## Notes

- `POST /echo` is a route without a handler: the library reads the body and sends it back.
- Static files come from the library's `StaticFiles`, which fills its cache from requests and compares a cached file with the disk at most once per second.
- Postgres is reached through the sqlx that mq-bridge re-exports, with at most `DATABASE_MAX_CONN` connections.
