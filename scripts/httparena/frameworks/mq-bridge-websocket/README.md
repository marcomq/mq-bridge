# mq-bridge-websocket

WebSocket echo server of [mq-bridge](https://github.com/marcomq/mq-bridge) (Rust) on 8080, path `/ws`.

One `websocket -> response` route returns each text or binary frame on the connection it came from. On Linux the library serves each connection on one of its per-core threads.

Settings other than the defaults: `DirectOnly` as the execution mode, mimalloc as the allocator, thin LTO and `-C target-cpu=native`.
