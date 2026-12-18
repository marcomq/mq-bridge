FROM rust:1.94 AS build
WORKDIR /app
# git is needed for the pinned git dependency on mq-bridge.
# One set of flags for both builds, or the second one compiles every dependency again.
ENV RUSTFLAGS="-C target-cpu=native"
COPY Cargo.toml Cargo.lock build.rs ./
COPY proto ./proto
# Pre-cache dependencies against a stub so source edits don't refetch the graph.
RUN mkdir src && echo 'fn main() { let _ = include_bytes!(concat!(env!("OUT_DIR"), "/benchmark.bin")); }' > src/main.rs && \
    cargo build --release --locked && \
    rm -rf src target/release/httparena-mqbridge-grpc* target/release/deps/httparena_mqbridge_grpc*
COPY src ./src
RUN cargo build --release --locked

# Same Debian release as the build image: the binary links against its glibc.
FROM debian:trixie-slim
COPY --from=build /app/target/release/httparena-mqbridge-grpc /server
# 8080: gRPC over h2c.  8443: gRPC over h2 + TLS (certs mounted at /certs).
EXPOSE 8080 8443
CMD ["/server"]
