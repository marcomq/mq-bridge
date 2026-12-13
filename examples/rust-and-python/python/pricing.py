"""The `pricing` service in Python. `src/main.rs` is the same service in Rust."""

from mq_bridge import NonRetryableError, Route

MAX_QUANTITY = (2**64 - 1) // 250  # the total fits a u64, as in Rust


def price(message):
    order = message.json()
    quantity = order.get("quantity")
    if type(quantity) is not int or not 0 <= quantity <= MAX_QUANTITY:
        raise NonRetryableError("invalid quantity")
    order["total_cents"] = quantity * 250
    order["priced_by"] = "python"
    return order


if __name__ == "__main__":
    Route.from_file("routes.yaml", "pricing").with_handler(price).run()
