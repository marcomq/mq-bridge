"""Read orders from Kafka, add the customer from Postgres, write the result to Postgres.

Each order `{order_id, customer_id, amount}` gets its customer row (`id, name, tier`) from a
100k-row `customers` table and is written to `orders_enriched` with an upsert on `order_id`.
A run ends when every order is in the table; records/s count from the start of the process.

- `mqb-lookup`: the route of `examples/kafka-enrich-python`: a Python handler that checks each
  order's amount, a batched `lookup` (`IN (...)`), `retry`, `dlq` and a `sqlx` sink with
  `columns: auto` and `key: order_id`.
- `faststream-batch`: a FastStream subscriber with `batch=True, max_records=256` and
  `ack_policy=NACK_ON_ERROR`, one `= ANY($1)` query per batch and one `executemany` upsert,
  on asyncpg pools.
- `faststream-single`: a FastStream subscriber per record, one `fetchrow` and one `execute`
  per record, the way a handler is usually written.

Usage (Kafka and Postgres from tests/integration/docker-compose/{kafka,postgres}.yml):
    python analysis/bench_kafka_enrich.py seed --orders 200000
    python analysis/bench_kafka_enrich.py run --orders 200000 --repeats 2
"""

from __future__ import annotations

import argparse
import asyncio
import json
import statistics
import subprocess
import sys
import time
import uuid

BROKER = "localhost:9092"
TOPIC = "pybench.orders"
PARTITIONS = 4
PG = "postgres://testuser:testpass@localhost:5432/testdb"
CUSTOMERS = 100_000
BATCH = 256
VARIANTS = ["mqb-lookup", "faststream-batch", "faststream-single"]
UPSERT = (
    "INSERT INTO orders_enriched (order_id, customer_id, amount, customer) VALUES ($1, $2, $3, $4) "
    "ON CONFLICT (order_id) DO UPDATE SET customer_id = EXCLUDED.customer_id, "
    "amount = EXCLUDED.amount, customer = EXCLUDED.customer"
)


def order(i: int) -> dict:
    return {"order_id": i, "customer_id": (i * 7919) % CUSTOMERS, "amount": round(5 + (i % 500) / 10, 2)}


async def pg_setup(reset_orders_only: bool) -> None:
    import asyncpg

    conn = await asyncpg.connect(PG)
    try:
        if not reset_orders_only:
            await conn.execute("DROP TABLE IF EXISTS customers")
            await conn.execute("CREATE TABLE customers (id int PRIMARY KEY, name text, tier text)")
            await conn.copy_records_to_table(
                "customers",
                records=[(i, f"customer_{i}", ("gold", "silver", "bronze")[i % 3]) for i in range(CUSTOMERS)],
            )
        await conn.execute("DROP TABLE IF EXISTS orders_enriched")
        await conn.execute(
            "CREATE TABLE orders_enriched (order_id bigint PRIMARY KEY, customer_id int, "
            "amount float8, customer jsonb)"
        )
    finally:
        await conn.close()


def seed(n: int) -> None:
    from confluent_kafka import Producer
    from confluent_kafka.admin import AdminClient, NewTopic

    asyncio.run(pg_setup(reset_orders_only=False))
    admin = AdminClient({"bootstrap.servers": BROKER})
    if TOPIC in admin.list_topics(timeout=10).topics:
        for f in admin.delete_topics([TOPIC]).values():
            f.result()
        time.sleep(2)
    for f in admin.create_topics([NewTopic(TOPIC, PARTITIONS, 1)]).values():
        f.result()
    delivered = 0
    errors = []

    def on_delivery(err, _msg) -> None:
        nonlocal delivered
        if err is None:
            delivered += 1
        else:
            errors.append(err)

    p = Producer({"bootstrap.servers": BROKER, "linger.ms": 20, "on_delivery": on_delivery})
    for i in range(n):
        while True:
            try:
                p.produce(TOPIC, json.dumps(order(i)).encode())
                break
            except BufferError:
                p.poll(0.05)
    p.flush()
    if delivered != n:
        raise SystemExit(f"only {delivered} of {n} orders delivered, first error: {errors[0] if errors else None}")
    print(f"seeded {CUSTOMERS} customers and {delivered} orders")


async def wait_rows(n: int, timeout: float) -> None:
    import asyncpg

    conn = await asyncpg.connect(PG)
    try:
        deadline = time.perf_counter() + timeout
        while await conn.fetchval("SELECT count(*) FROM orders_enriched") < n:
            if time.perf_counter() > deadline:
                raise TimeoutError("not all orders written")
            await asyncio.sleep(0.05)
    finally:
        await conn.close()


def check(message):
    from mq_bridge import NonRetryableError

    if message.json()["amount"] <= 0:
        raise NonRetryableError("invalid amount")
    return message


def run_mqb(n: int, timeout: float) -> None:
    from mq_bridge import Route

    route = Route.from_config({
        "batch_size": BATCH,
        "input": {"kafka": {"url": BROKER, "topic": TOPIC, "group_id": f"bench-{uuid.uuid4()}"}},
        "output": {
            "middlewares": [
                {"lookup": {
                    "from": {"sqlx": {
                        "url": PG,
                        "table": "customers",
                        "lookup_query": "SELECT id, name, tier FROM customers "
                                        "WHERE id IN (%{payload:customer_id}::int)",
                    }},
                    "into": "customer",
                }},
                {"retry": {"max_attempts": 5}},
                {"dlq": {"endpoint": {"kafka": {"url": BROKER, "topic": f"{TOPIC}.failed"}}}},
            ],
            "sqlx": {"url": PG, "table": "orders_enriched", "columns": "auto", "key": "order_id"},
        },
    })
    route.with_handler(check)
    route.start()
    try:
        asyncio.run(wait_rows(n, timeout))
    finally:
        route.stop()


def run_faststream(n: int, batch: bool, timeout: float) -> None:
    import asyncpg
    import uvloop
    from faststream import AckPolicy
    from faststream.kafka import KafkaBroker

    async def main() -> None:
        crm = await asyncpg.create_pool(PG, min_size=4, max_size=8)
        shop = await asyncpg.create_pool(PG, min_size=4, max_size=8)
        broker = KafkaBroker(BROKER, logger=None)
        group = {"group_id": f"bench-{uuid.uuid4()}", "auto_offset_reset": "earliest"}

        if batch:
            @broker.subscriber(TOPIC, batch=True, max_records=BATCH,
                               ack_policy=AckPolicy.NACK_ON_ERROR, **group)
            async def enrich_batch(orders: list[dict]) -> None:
                ids = list({o["customer_id"] for o in orders})
                rows = await crm.fetch("SELECT id, name, tier FROM customers WHERE id = ANY($1)", ids)
                customers = {r["id"]: dict(r) for r in rows}
                await shop.executemany(UPSERT, [
                    (o["order_id"], o["customer_id"], o["amount"], json.dumps(customers.get(o["customer_id"])))
                    for o in orders
                ])
        else:
            @broker.subscriber(TOPIC, **group)
            async def enrich(o: dict) -> None:
                row = await crm.fetchrow("SELECT id, name, tier FROM customers WHERE id = $1", o["customer_id"])
                await shop.execute(UPSERT, o["order_id"], o["customer_id"], o["amount"],
                                   json.dumps(dict(row) if row else None))

        await broker.start()
        try:
            await wait_rows(n, timeout)
        finally:
            await broker.stop()
            await crm.close()
            await shop.close()

    uvloop.run(main())


def child(variant: str, n: int, timeout: float) -> None:
    start = time.perf_counter()
    if variant == "mqb-lookup":
        run_mqb(n, timeout)
    elif variant == "faststream-batch":
        run_faststream(n, batch=True, timeout=timeout)
    elif variant == "faststream-single":
        run_faststream(n, batch=False, timeout=timeout)
    else:
        raise SystemExit(f"unknown variant {variant}")
    print(json.dumps({"variant": variant, "rate": n / (time.perf_counter() - start)}))


def run(n: int, repeats: int, variants: list[str], timeout: float) -> None:
    rows: dict[str, list[float]] = {v: [] for v in variants}
    for rep in range(repeats):
        for v in variants:
            asyncio.run(pg_setup(reset_orders_only=True))
            try:
                proc = subprocess.run([sys.executable, __file__, "child", v, "--orders", str(n),
                                       "--timeout", str(timeout)],
                                      capture_output=True, text=True, timeout=timeout)
            except subprocess.TimeoutExpired:
                print(f"{v}: TIMEOUT after {timeout:.0f}s", flush=True)
                continue
            if proc.returncode != 0:
                print(f"{v}: FAILED\n{proc.stderr[-2000:]}", flush=True)
                continue
            rate = json.loads(proc.stdout.strip().splitlines()[-1])["rate"]
            rows[v].append(rate)
            print(f"rep {rep + 1} {v:18} {rate:>11,.0f} orders/s", flush=True)

    print("\n| Variant | orders/s (median) |")
    print("| :--- | ---: |")
    for v in sorted(variants, key=lambda v: -statistics.median(rows[v] or [0])):
        print(f"| {v} | {statistics.median(rows[v]):,.0f} |" if rows[v] else f"| {v} | failed |")


def main() -> None:
    p = argparse.ArgumentParser()
    p.add_argument("mode", choices=["seed", "run", "child"])
    p.add_argument("variant", nargs="?")
    p.add_argument("--orders", type=int, default=200_000)
    p.add_argument("--repeats", type=int, default=2)
    p.add_argument("--variants", default=",".join(VARIANTS))
    p.add_argument("--timeout", type=float, default=130)
    a = p.parse_args()
    if a.mode == "seed":
        seed(a.orders)
    elif a.mode == "child":
        child(a.variant, a.orders, a.timeout)
    else:
        run(a.orders, a.repeats, a.variants.split(","), a.timeout)


if __name__ == "__main__":
    main()
