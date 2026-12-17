"""The `orders` service: completes an order. The route then sends it to `pricing`."""

from mq_bridge import Route


def complete(message):
    order = message.json()
    order.setdefault("quantity", 1)
    return order


if __name__ == "__main__":
    Route.from_file("routes.yaml", "orders").with_handler(complete).run()
