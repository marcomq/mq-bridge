FROM rust:1.94 AS build
WORKDIR /app
# One set of flags for both builds, or the second one compiles every dependency again.
ENV RUSTFLAGS="-C target-cpu=native"
COPY Cargo.toml Cargo.lock ./
RUN mkdir src && echo "fn main() {}" > src/main.rs && \
    cargo build --release --locked && \
    rm -rf src target/release/httparena-mqbridge-ws* target/release/deps/httparena_mqbridge_ws*
COPY src ./src
RUN cargo build --release --locked

FROM debian:bookworm-slim
COPY --from=build /app/target/release/httparena-mqbridge-ws /server
EXPOSE 8080
CMD ["/server"]
