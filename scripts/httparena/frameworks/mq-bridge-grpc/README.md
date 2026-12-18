# mq-bridge-grpc

gRPC server mode of [mq-bridge](https://github.com/marcomq/mq-bridge) (Rust): h2c on 8080 and, when `/certs` is mounted, HTTP/2 over TLS on 8443.

`build.rs` compiles `benchmark.proto` to a descriptor set. The library decodes each `GetSum` call with it to proto3 JSON, calls the handler and encodes the reply. There is no generated service code.

Settings other than the defaults: mimalloc as the allocator, fat LTO and `-C target-cpu=native`.
