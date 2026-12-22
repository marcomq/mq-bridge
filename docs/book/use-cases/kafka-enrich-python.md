<!-- description: Read orders from Kafka, add the customer from Postgres and upsert them into another table, from Python: the consumer you would write by hand, everything it has to get right, and the same job as one mq-bridge route with a Python handler. Runnable docker-compose example. -->

# Enrich Kafka events from Postgres in Python

Orders arrive on a Kafka topic. Each one carries a `customer_id`, and before it lands in the
`orders_enriched` table it needs the customer's name and tier from the `customers` table. It is
one of the most common jobs a Python service does with a broker, and it looks like ten lines of
code.

This page shows the version most teams write, what that version has to get right before it can
run in production, and the same job as one mq-bridge route, run from Python, 1.8 times as fast as
the careful hand-written version.

Runnable example: [`examples/kafka-enrich-python`](https://github.com/marcomq/mq-bridge/tree/main/examples/kafka-enrich-python).

## The problem: the consumer you would write

With FastStream and asyncpg, a careful version batches the lookup and the insert:

```python
import json

import asyncpg
from faststream import AckPolicy, FastStream
from faststream.kafka import KafkaBroker

broker = KafkaBroker("localhost:9092")
app = FastStream(broker)

UPSERT = """
    INSERT INTO orders_enriched (order_id, customer_id, amount, customer)
    VALUES ($1, $2, $3, $4)
    ON CONFLICT (order_id) DO UPDATE
    SET customer_id = EXCLUDED.customer_id, amount = EXCLUDED.amount, customer = EXCLUDED.customer
"""


@app.on_startup
async def connect():
    app.state.db = await asyncpg.create_pool("postgres://app:app@localhost:5432/app")


@broker.subscriber("orders", group_id="enricher", batch=True, max_records=256,
                   ack_policy=AckPolicy.NACK_ON_ERROR)
async def enrich(orders: list[dict]):
    ids = list({o["customer_id"] for o in orders})
    rows = await app.state.db.fetch(
        "SELECT id, name, tier FROM customers WHERE id = ANY($1)", ids)
    customers = {r["id"]: dict(r) for r in rows}
    await app.state.db.executemany(UPSERT, [
        (o["order_id"], o["customer_id"], o["amount"], json.dumps(customers.get(o["customer_id"])))
        for o in orders
    ])
```

About 35 lines, and each of them is there for a reason. Each point below is something the
author has to know. Miss one and the consumer still works in a test, and loses or duplicates
data later:

- **When the offset is committed.** FastStream's default for Kafka commits on receipt. A crash
  between receipt and insert loses the batch. `AckPolicy.NACK_ON_ERROR` commits after the
  handler, which is why it is set above.
- **What happens on an error.** `NACK_ON_ERROR` seeks back and reads the batch again at once.
  If Postgres is down for ten seconds, the consumer spins through thousands of attempts in that
  time. There is no backoff unless you write one.
- **One bad record.** A record without `customer_id` raises a `KeyError`, the whole batch is
  read again, raises again, and the partition stops. Keeping it apart needs a dead-letter topic
  and code that catches per record, not per batch.
- **Duplicates.** After a crash or a rebalance, Kafka delivers the records that were written
  but not yet committed a second time. Without `ON CONFLICT` and a unique key, those rows are in
  the table twice.
- **One query per batch, not per record.** One `fetchrow` and one `execute` per order is the
  obvious version, and it reaches 1,450 orders per second. The batch above reaches 26,000.
- **`= ANY($1)`, not `IN (…)`.** An `IN` list of a different length is a different statement
  for Postgres, so batches of 17 and 23 keys don't share a prepared statement. The array form
  is one statement for every batch size.
- **Mapping rows back.** The answer comes in any order and leaves out customers that don't
  exist. The `dict` by id and the `.get()` handle both.
- **The column types.** `customer` is a `jsonb` column, so the row has to be serialized by hand.

None of this is exotic. It is what a team learns after its first incident.

## The solution: one route, run from Python

```mermaid
flowchart LR
  K[(Kafka: orders)] --> B[Python: mq-bridge route]
  B -- "customers by id,<br/>one query per batch" --> C[(customers)]
  B -- "upsert by order_id" --> E[(orders_enriched)]
  B -- "refused orders" --> F[(Kafka: orders.failed)]
```

`routes.yaml`:

```yaml
orders_enrich:
  batch_size: 256
  input:
    kafka: { url: "localhost:9092", topic: "orders", group_id: "enricher" }
  output:
    # On an output the last middleware wraps the others: dlq catches what retry gave up on.
    middlewares:
      - lookup:
          from:
            sqlx:
              url: "postgres://app:app@localhost:5432/app"
              table: customers
              lookup_query: "SELECT id, name, tier FROM customers WHERE id IN (%{payload:customer_id}::bigint)"
          into: customer
      - retry: { max_attempts: 5 }
      - dlq: { endpoint: { kafka: { url: "localhost:9092", topic: "orders.failed" } } }
    sqlx: { url: "postgres://app:app@localhost:5432/app", table: orders_enriched, columns: auto, key: order_id }
```

`enrich.py`, with your own rule as a handler:

```python
from mq_bridge import NonRetryableError, Route


def check(message):
    order = message.json()
    if order["amount"] <= 0:
        raise NonRetryableError("invalid amount")
    return message


Route.from_file("routes.yaml", "orders_enrich").with_handler(check).run()
```

The handler runs on each order before the output. An order it refuses goes to `orders.failed`,
and so does one it fails on by accident: an order without `amount` raises a `KeyError` and lands
there too, instead of stopping the partition. The others are enriched and written. The engine runs in Rust: Kafka, the lookup and the writes
don't hold the GIL, only your handler does.

Here is where each point from the list above went:

| What the consumer had to get right | Where it is now |
|---|---|
| commit after the write | always: an offset is committed only after the output accepted the batch |
| backoff when Postgres is down | a connection error makes the route reconnect and read the uncommitted records again; `retry` backs off on other write errors |
| one bad record | goes to `orders.failed`; the rest of the batch is written |
| duplicates after a restart | `key: order_id` makes the insert an upsert |
| one query per batch | the `IN (…)` around the placeholder collects the keys of the whole batch |
| `= ANY($1)` | the lookup sends the `IN (…)` to Postgres as `= ANY($1)` with an array |
| mapping rows back | each row goes back to the orders with its id; an unknown customer leaves `customer` empty and sets `lookup.found: false`, which a [`switch`](../cookbook/lookup.md) can route elsewhere |
| column types | `columns: auto` reads the table's columns and casts each value, a nested object into `jsonb` |

## Does the route need special knowledge too?

Less, but some. These are the parts of the YAML above you have to know:

- **The order of the middlewares.** On an output, the last one wraps all the others. `dlq`
  comes last so it catches what `retry` gave up on.
- **The placeholder.** `%{payload:customer_id}` is the field of the message. The `IN (…)` around
  it is what makes the lookup one query per batch.
- **`key` and `columns: auto`.** Without `key` the insert is a plain `INSERT`; without
  `columns: auto` you write the statement yourself.

The difference is where this knowledge lives: in one place for every broker and every database,
documented once in the [reference](../reference/README.md), and checked when the route is
loaded.

## Runnable example

[`examples/kafka-enrich-python`](https://github.com/marcomq/mq-bridge/tree/main/examples/kafka-enrich-python)
starts Kafka and Postgres in Docker, publishes six orders (one for an unknown customer, one with
an invalid amount, one without an amount, one sent twice) and runs the route above:

```bash
cd examples/kafka-enrich-python
pip install -r python/requirements.txt
docker compose up -d --wait
python python/send_orders.py
python python/enrich.py
```

`./test.sh` checks that the three valid orders are in `orders_enriched` once each, with their
customer, and that the two the handler failed on are in `orders.failed`. CI runs it.

## Failure semantics

- **Restart or crash:** the route reads again from the last committed offset. Records that were
  written but not committed are written again; the upsert on `order_id` absorbs them.
- **Postgres or Kafka unavailable:** the route reconnects and reads the uncommitted records
  again. Nothing goes to the dead-letter topic for an outage.
- **Your handler refuses a record** (`NonRetryableError`, or any other exception except
  `RetryableError`): it goes straight to `orders.failed`, without retries.
- **A record can't be written:** a temporary error is retried first, and the record goes to
  `orders.failed` when the retries are used up. An error that a retry can't fix goes there at once.
- In both cases the rest of the batch is written.
- **Your handler raises `RetryableError`:** the record is read again, so the handler must
  tolerate seeing it twice.
- **Delivery is at least once,** made effectively once in the table by the upsert key.

## Measured

100,000 orders on a Kafka topic with four partitions, a 100,000-row `customers` table, the
same Postgres for all three. A run ends when `orders_enriched` holds 100,000 rows; the script
counts the rows and does not compare their contents:

| | orders per second | code you maintain |
|---|---:|---:|
| FastStream, one query and one insert per order | 1,450 | ~25 lines of Python |
| FastStream, batched by hand (the code above) | 26,000 | ~35 lines of Python |
| **mq-bridge route with the handler** | **44,000** | **16 lines of YAML, 12 of Python** |

The mq-bridge route is the one above, with the Python handler and the dead-letter queue.
MacBook (M5), Kafka 3.9 and Postgres 16 in Docker, median of three runs (two for one query
per order), mq-bridge 2.1.0,
FastStream 0.7.9. The script is
[`bindings/python/analysis/bench_kafka_enrich.py`](https://github.com/marcomq/mq-bridge/blob/main/bindings/python/analysis/bench_kafka_enrich.py).

## Another broker or database: replace one block

The route names Kafka and Postgres in one block each. Replace a block and the rest stays,
lookup, retries and dead-letter queue included:

```diff
   input:
-    kafka: { url: "localhost:9092", topic: "orders", group_id: "enricher" }
+    nats: { url: "nats://localhost:4222", subject: "orders.new", stream: "orders" }
   ...
-    sqlx: { url: "postgres://app:app@localhost:5432/app", table: orders_enriched, columns: auto, key: order_id }
+    mongodb: { url: "mongodb://localhost:27017", database: "shop", collection: "orders_enriched",
+               format: payload, id_field: order_id }
```

The MongoDB sink differs in one point: an order whose `order_id` already exists leaves the stored
document as it is, where the SQL upsert updates it. Redelivered orders are still absorbed, but a
changed order is not written. See [Upserts & insert-if-absent](../cookbook/upserts.md).

The lookup can ask MongoDB, ClickHouse, an HTTP service or a NATS service the same way; see
[Enrichment & lookups](../cookbook/lookup.md).

## When not to use mq-bridge for this

- **Joins of two streams over a time window,** such as orders with payments that arrive within
  five minutes: that needs a stream processor with windowed state.
- **Kafka topic to Kafka topic inside a Kafka transaction:** mq-bridge delivers at least once and
  relies on an upsert key, or [deduplication](../cookbook/deduplication.md), to absorb repeats.
- **The enrichment is most of your business logic,** with several queries that depend on each
  other: write it as a [batch handler](../tutorials/python.md#batches-for-models-and-databases)
  and keep the route for delivery.

## Alternatives

- **FastStream, aiokafka or confluent-kafka by hand:** full control in Python, and you own the
  list above. The batched version reaches about half the rate here.
- **Kafka Connect with a JDBC sink:** writes topics into tables without code, but the lookup
  needs a separate step (ksqlDB or a stream processor) and a JVM cluster to run it.
- **A stream processor (Flink, Kafka Streams):** the right tool for windows and
  stateful joins; a cluster and a programming model of its own for one lookup per order.
