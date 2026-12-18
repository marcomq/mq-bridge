# mq-bridge-py

The Python bindings of [mq-bridge](https://github.com/marcomq/mq-bridge) (PyPI package `mq-bridge`), run as an HTTP server. HTTP is handled in Rust; the handlers are Python.

## Listeners

| Port | Protocol |
|------|----------|
| 8080 | HTTP/1.1 and h2c |
| 8081 | HTTP/1.1 over TLS |
| 8082 | h2c only |
| 8443 | HTTP/2 over TLS |

The TLS listeners start only when `/certs` is mounted. The endpoints are listed at the top of `server.py`.

## Settings other than the defaults

- One process per core on `SO_REUSEPORT`, as each process has one GIL.
- `MQ_BRIDGE_PY_GC_MODE=off` turns off CPython's cyclic garbage collector; the handlers create no reference cycles.
- `forward_headers: ["accept-encoding"]`: handlers read no other request header. `/spec/headers` is a route of its own on the same listeners, because it returns all of them.
- `compression_enabled` with a threshold of 256 bytes (default 1024). The library compresses each response itself.
- A `metadata` middleware on the output removes `correlation_id`, which would otherwise be sent as a response header.

## Notes

- `POST /echo` is a route without a handler: the library reads the body and sends it back, without calling Python.
- `/delay`, `/async-db` and `/fortunes` are `async def` handlers on one asyncio loop per process.
- Static files come from `mq_bridge.StaticFiles`, which compares a cached file with the disk at most once per second.
- The processes share `DATABASE_MAX_CONN` connections between their psycopg pools.
