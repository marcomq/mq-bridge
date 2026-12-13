"""The `pricing` service in Python. `src/main.rs` is the same service in Rust."""

from mq_bridge import Message, Route

MAX_QUANTITY = (2**64 - 1) // 250  # the total fits a u64, as in Rust


def price(message):
    order = message.json()
    quantity = order.get("quantity")
    if type(quantity) is not int or not 0 <= quantity <= MAX_QUANTITY:
        # A reply, not an exception: that would fail the whole gRPC call of `orders`.
        return Message.from_json({"error": "invalid quantity"}, {"http_status_code": "400"})
    order["total_cents"] = quantity * 250
    order["priced_by"] = "python"
    return order


if __name__ == "__main__":
    Route.from_file("routes.yaml", "pricing").with_handler(price).run()
