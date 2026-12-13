"""The `pricing` service in Python. `src/main.rs` is the same service in Rust."""

from mq_bridge import Route


def price(message):
    order = message.json()
    order["total_cents"] = order.get("quantity", 0) * 250
    order["priced_by"] = "python"
    return order


if __name__ == "__main__":
    Route.from_file("routes.yaml", "pricing").with_handler(price).run()
