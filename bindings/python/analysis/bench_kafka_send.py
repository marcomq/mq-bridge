"""Send JSON records to a Kafka topic, one at a time with a confirmation each, or in batches.

- `*-single`: one record per call, each call waits for the broker's confirmation.
  confluent-kafka: `produce()` + `flush()`; FastStream: `await broker.publish()`;
  mq-bridge: `Publisher.send_json()`; `mqb-single-linger0` sets `linger.ms=0` instead of the
  default 1 ms, which on a real network costs little but here dominates a lone send.
- `*-batch`: 1000 records per call, which returns once the broker confirmed all of them.
  confluent-kafka: 1000 x `produce()` + `flush()`; FastStream: `await broker.publish_batch()`;
  mq-bridge: `Publisher.send_batch()` with `Message.from_json()`. FastStream's aiokafka
  backend gets `max_batch_size=1 MiB`; its 16 KiB default refuses a 1000-record batch.

Every variant runs in its own process against the same topic and reports records/s from the
first send to the last confirmation. Producer settings stay at each library's defaults.

Usage (Kafka from tests/integration/docker-compose/kafka.yml on localhost:9092):
    python analysis/bench_kafka_send.py --single 5000 --batch 200000 --repeats 2
"""

from __future__ import annotations

import argparse
import json
import statistics
import subprocess
import sys
import time

BROKER = "localhost:9092"
TOPIC = "pybench.send"
PARTITIONS = 4
BATCH = 1000
VARIANTS = [
    "confluent-single", "confluent-batch",
    "faststream-aiokafka-single", "faststream-aiokafka-batch",
    "faststream-confluent-single", "faststream-confluent-batch",
    "mqb-single", "mqb-single-linger0", "mqb-batch",
]


def record(i: int) -> dict:
    return {"id": i, "sensor": f"s-{i % 5000:04d}", "temp": round(15 + (i % 1000) / 50, 2), "status": "ok"}


def ensure_topic() -> None:
    from confluent_kafka.admin import AdminClient, NewTopic

    admin = AdminClient({"bootstrap.servers": BROKER})
    if TOPIC not in admin.list_topics(timeout=10).topics:
        for f in admin.create_topics([NewTopic(TOPIC, PARTITIONS, 1)]).values():
            f.result()


def run_confluent(n: int, batch: bool) -> float:
    from confluent_kafka import Producer

    errors = []
    # Only failures reach the callback, so a successful send doesn't pay for a Python call.
    p = Producer({"bootstrap.servers": BROKER, "delivery.report.only.error": True,
                  "on_delivery": lambda err, _msg: errors.append(err)})
    values = [json.dumps(record(i)).encode() for i in range(n)]
    start = time.perf_counter()
    step = BATCH if batch else 1
    for i in range(0, n, step):
        for v in values[i:i + step]:
            p.produce(TOPIC, v)
        p.flush()
    elapsed = time.perf_counter() - start
    if errors:
        raise SystemExit(f"{len(errors)} of {n} records not delivered, first error: {errors[0]}")
    return n / elapsed


def run_faststream(n: int, backend: str, batch: bool) -> float:
    import asyncio

    import uvloop

    if backend == "confluent":
        from faststream.confluent import KafkaBroker
    else:
        from faststream.kafka import KafkaBroker

    async def main() -> float:
        extra = {"max_batch_size": 1 << 20} if backend == "aiokafka" else {}
        broker = KafkaBroker(BROKER, logger=None, **extra)
        await broker.start()
        records = [record(i) for i in range(n)]
        try:
            start = time.perf_counter()
            if batch:
                for i in range(0, n, BATCH):
                    await broker.publish_batch(*records[i:i + BATCH], topic=TOPIC)
            else:
                for r in records:
                    await broker.publish(r, topic=TOPIC)
            return n / (time.perf_counter() - start)
        finally:
            await broker.stop()

    return uvloop.run(main())


def run_mqb(n: int, batch: bool, linger0: bool = False) -> float:
    from mq_bridge import Message, Publisher

    cfg: dict = {"url": BROKER, "topic": TOPIC}
    if linger0:
        cfg["producer_options"] = [["linger.ms", "0"]]
    pub = Publisher.from_config({"kafka": cfg})
    records = [record(i) for i in range(n)]
    start = time.perf_counter()
    if batch:
        for i in range(0, n, BATCH):
            pub.send_batch([Message.from_json(r) for r in records[i:i + BATCH]])
    else:
        for r in records:
            pub.send_json(r)
    return n / (time.perf_counter() - start)


def child(variant: str, n: int) -> None:
    batch = variant.endswith("-batch")
    if variant.startswith("confluent-"):
        rate = run_confluent(n, batch)
    elif variant.startswith("faststream-"):
        rate = run_faststream(n, variant.split("-")[1], batch)
    elif variant.startswith("mqb-"):
        rate = run_mqb(n, batch, linger0=variant.endswith("-linger0"))
    else:
        raise SystemExit(f"unknown variant {variant}")
    print(json.dumps({"variant": variant, "rate": rate}))


def main() -> None:
    p = argparse.ArgumentParser()
    p.add_argument("mode", nargs="?", default="run", choices=["run", "child"])
    p.add_argument("variant", nargs="?")
    p.add_argument("--single", type=int, default=5000, help="records per *-single run")
    p.add_argument("--batch", type=int, default=200_000, help="records per *-batch run")
    p.add_argument("--repeats", type=int, default=2)
    p.add_argument("--variants", default=",".join(VARIANTS))
    p.add_argument("--timeout", type=float, default=90)
    a = p.parse_args()
    if a.mode == "child":
        child(a.variant, a.single if not a.variant.endswith("-batch") else a.batch)
        return

    ensure_topic()
    variants = a.variants.split(",")
    rows: dict[str, list[float]] = {v: [] for v in variants}
    for rep in range(a.repeats):
        for v in variants:
            n = a.batch if v.endswith("-batch") else a.single
            try:
                proc = subprocess.run([sys.executable, __file__, "child", v, "--single", str(a.single),
                                       "--batch", str(a.batch)], capture_output=True, text=True,
                                      timeout=a.timeout)
            except subprocess.TimeoutExpired:
                print(f"{v}: TIMEOUT after {a.timeout:.0f}s", flush=True)
                continue
            if proc.returncode != 0:
                print(f"{v}: FAILED\n{proc.stderr[-2000:]}", flush=True)
                continue
            rate = json.loads(proc.stdout.strip().splitlines()[-1])["rate"]
            rows[v].append(rate)
            print(f"rep {rep + 1} {v:28} {n:>8,} records  {rate:>11,.0f}/s", flush=True)

    print("\n| Variant | records/s (median) |")
    print("| :--- | ---: |")
    for v in sorted(variants, key=lambda v: -statistics.median(rows[v] or [0])):
        print(f"| {v} | {statistics.median(rows[v]):,.0f} |" if rows[v] else f"| {v} | failed |")


if __name__ == "__main__":
    main()
