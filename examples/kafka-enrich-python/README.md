# Enrich Kafka orders from Postgres in Python

Orders arrive on a Kafka topic. A Python process runs one mq-bridge route that adds the customer
from Postgres to each order and upserts it into `orders_enriched`. A Python handler refuses
orders with an invalid amount; they go to the `orders.failed` topic.

Explained in the book: [Enrich Kafka events from Postgres in Python](https://marcomq.github.io/mq-bridge/use-cases/kafka-enrich-python.html).

```mermaid
flowchart LR
  K[(Kafka: orders)] --> B[Python: mq-bridge route]
  B -- "customers by id,<br/>one query per batch" --> C[(customers)]
  B -- "upsert by order_id" --> E[(orders_enriched)]
  B -- "refused orders" --> F[(Kafka: orders.failed)]
```

## Run it

Needs Docker and Python 3.9 or later.

```bash
pip install -r python/requirements.txt
docker compose up -d --wait
python python/send_orders.py
python python/enrich.py          # Ctrl-C to stop
```

In a second terminal:

```bash
docker compose exec postgres psql -U app -d app -c 'SELECT * FROM orders_enriched'
```

`./test.sh` does all of this and checks the result; CI runs it.

## Files

- [`routes.yaml`](routes.yaml): the route, with lookup, retry and dead-letter queue
- [`python/enrich.py`](python/enrich.py): runs the route with a handler
- [`python/send_orders.py`](python/send_orders.py): publishes six orders: one for an unknown customer,
  one with an invalid amount, one without an amount and one sent twice
- [`init.sql`](init.sql): the two tables
