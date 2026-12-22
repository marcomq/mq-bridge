"""Publishes the orders the smoke test checks."""
from mq_bridge import Publisher

orders = Publisher.from_config({"kafka": {"url": "127.0.0.1:9092", "topic": "orders"}})
for order in [
    {"order_id": 1, "customer_id": 1, "amount": 40.0},
    {"order_id": 2, "customer_id": 2, "amount": 15.0},
    {"order_id": 3, "customer_id": 9, "amount": 20.0},  # no such customer
    {"order_id": 4, "customer_id": 1, "amount": 0.0},  # refused by the handler
    {"order_id": 1, "customer_id": 1, "amount": 40.0},  # the same order again
    {"order_id": 5, "customer_id": 2},  # no amount: the handler raises KeyError
]:
    orders.send_json(order)
