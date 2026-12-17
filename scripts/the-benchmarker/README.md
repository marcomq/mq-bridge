# the-benchmarker/web-frameworks entries for mq-bridge

Entries for [the-benchmarker/web-frameworks](https://github.com/the-benchmarker/web-frameworks),
shaped to drop straight into a fork of that repo. Both the Rust core
and the Python bindings are covered, both named `mq-bridge`.

The entries implement the suite's
[v2 scenario](https://github.com/the-benchmarker/web-frameworks/blob/develop/SCENARIO.md),
served on **port 3000**:

| Method | Path                   | Response                                    |
|--------|------------------------|---------------------------------------------|
| GET    | `/`                    | `200`, empty body                           |
| GET    | `/user/:id`            | `{"id":"00000042"}`                         |
| POST   | `/user`                | `200`, empty body                           |
| GET    | `/serialization?seed=` | array of 100 `{"seed":"abcdefgh"}`          |
| POST   | `/deserialization`     | `{"count":100,"checksum":4950}`             |
| POST   | `/upload`              | first byte, last byte and SHA-256 of a file |

## How it works

Each entry is a single catch-all `http -> response` route bound to
`0.0.0.0:3000` (no path/method filter). The handler dispatches on the request's
`http_method` / `http_path` metadata and extracts `:id` as the suffix after
`/user/`. mq-bridge keeps all HTTP framing in Rust; the inline-response fast path
keeps the reply on the Rust side.
For the Python entry that means the framing never touches the GIL; it runs one
process per CPU, which share the port through `SO_REUSEPORT`.

## Layout

```text
scripts/the-benchmarker/
  rust/mq-bridge/
    Cargo.toml        # binary MUST be named `server` (the engine runs target/release/server)
    config.yaml       # framework metadata (website / github / version)
    src/main.rs
  python/mq-bridge/
    config.yaml       # custom `mq-bridge` engine, runs `server.py` directly
    pyproject.toml    # installs `mq-bridge` from PyPI
    server.py
```

The suite supplies the language-level `Dockerfile` and shared `config.yaml`; per
framework you provide the directory above. The Rust binary must be named
`server` because the engine invokes `target/release/server`. The Python entry
declares a custom engine (`mq-bridge`, modeled on `robyn`), because mq-bridge
runs its own HTTP server.

## Submitting upstream

1. Set the version in the Rust `Cargo.toml`, the Python `pyproject.toml` and both
   `config.yaml` files to the release you want to benchmark.
2. Fork `the-benchmarker/web-frameworks` and copy:
   - `scripts/the-benchmarker/rust/mq-bridge/`      → `rust/mq-bridge/`
   - `scripts/the-benchmarker/python/mq-bridge/`    → `python/mq-bridge/`
3. Run their tooling (`make rust` / `bin/run`) to validate, then open the PR.

## Notes

- This suite has no DB, static-file, h2c or websocket profiles. Those are in the
  [HttpArena](../httparena/) entries.
