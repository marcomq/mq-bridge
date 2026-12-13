# Microservices in Rust and Python

Two services in a chain: `orders` (Python) completes an order and sends it over gRPC to
`pricing`, which adds the total. `pricing` exists twice, in Rust and in Python. Both versions read the same
[`routes.yaml`](routes.yaml), and `orders` can't tell which one answers.

Explained in the book: [Microservices in Rust and Python](https://marcomq.github.io/mq-bridge/tutorials/rust-and-python.html).

| File | Service |
| :--- | :--- |
| [`python/orders.py`](python/orders.py) | `orders` |
| [`python/pricing.py`](python/pricing.py) | `pricing` in Python |
| [`src/main.rs`](src/main.rs) | `pricing` in Rust |

The Rust build has no connectors. It loads them from the full plugin: install it with
`mqb plugin install full` or `brew install marcomq/tap/mq-bridge-full`, or unpack
`mq-bridge-full-<version>-<target>.tar.gz` from the
[releases](https://github.com/marcomq/mq-bridge/releases) and set `MQB_PLUGIN_DIR` to its
directory. To build without the plugin, replace the feature `plugin` with `grpc` in
[`Cargo.toml`](Cargo.toml), and in `src/main.rs` remove the `load_installed_plugin` line and
`plugin` from the `use mq_bridge::{...}` line.

Then, in three terminals:

```bash
pip install -r python/requirements.txt
python python/orders.py

cargo run --release            # or: python python/pricing.py

curl -X POST localhost:8080 -d '{"id": 1, "quantity": 3}'
```

Stop `pricing` and start the other version: the next order shows a different `priced_by`.
