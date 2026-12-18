"""Reads orders from Kafka, adds the customer from Postgres, upserts them into orders_enriched."""
from mq_bridge import NonRetryableError, Route


def check(message):
    order = message.json()
    if order["amount"] <= 0:
        raise NonRetryableError("invalid amount")
    return message


Route.from_file("routes.yaml", "orders_enrich").with_handler(check).run()
