FROM rust:1.94 AS build
WORKDIR /app
# git is needed for the pinned git dependency on mq-bridge.
# One set of flags for both builds, or the second one compiles every dependency again.
ENV RUSTFLAGS="-C target-cpu=native"
COPY Cargo.toml Cargo.lock ./
# Pre-cache dependencies against a stub so source edits don't refetch the graph.
RUN mkdir src && echo "fn main() {}" > src/main.rs && \
    cargo build --release --locked && \
    rm -rf src target/release/httparena-mqbridge* target/release/deps/httparena_mqbridge*
# askama compiles `templates/` at build time, steered by askama.toml.
COPY askama.toml .
COPY templates ./templates
COPY src ./src
RUN cargo build --release --locked

# Same Debian release as the build image: aws-lc links against its glibc.
FROM debian:trixie-slim
COPY --from=build /app/target/release/httparena-mqbridge /server
# 8080: HTTP/1.1 + h2c.  8443: HTTP/2 over TLS (certs mounted at /certs).
EXPOSE 8080 8443
CMD ["/server"]
