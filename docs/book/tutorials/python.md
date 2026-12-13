<!-- description: Use mq-bridge from Python: routes with handlers, batch handlers for models, publishers and callers in FastAPI, errors and dead-letter queues, tests without a broker, and worker processes. -->

# Python guide

`pip install mq-bridge` installs the whole engine: broker I/O, batching, retries and JSON run
in Rust outside the GIL, and Python runs your function. This page goes from the first route to
a deployed service. The [package README](https://github.com/marcomq/mq-bridge/blob/main/bindings/python/README.md)
has the wheel variants, the benchmarks and the tuning variables.

## Pick a class

| You want to | Use |
| :--- | :--- |
| process every message of a topic, queue, table or file | `Route` with a handler |
| move or reshape data without Python code per message | `Route` without a handler |
| send messages from existing code | `Publisher` |
| fetch batches in your own loop and acknowledge them yourself | `Consumer` |
| call a route like a function, also with `await` | `Caller` |

Each one is built with `from_config` (a dict), `from_file` (YAML or JSON) or `from_str`.

## A route with a handler

```python
from mq_bridge import NonRetryableError, Route

config = {
    "input": {"kafka": {"url": "localhost:9092", "topic": "orders", "group_id": "checker"}},
    "output": {
        "middlewares": [{"dlq": {"endpoint": {"file": {"path": "failed.jsonl"}}}}],
        "mongodb": {"url": "mongodb://localhost:27017", "database": "shop", "collection": "orders"},
    },
}

def check(message):
    order = message.json()
    if order["amount"] <= 0:
        raise NonRetryableError("invalid amount")   # goes to the dlq
    return message.with_json({**order, "checked": True})

Route.from_config(config, "orders").with_handler(check).run()
```

`run()` blocks until the route ends or you press Ctrl-C. `start()` returns at once, and
`with route:` starts and stops the route around a block.

What the handler does decides what happens to the message:

| Handler | Result |
| :--- | :--- |
| returns a `Message`, dict, `str` or `bytes` | published to the output |
| returns `None` | acknowledged and dropped |
| raises `RetryableError` | the source delivers it again if it can, so the handler must tolerate repeats. A `memory` input with `enable_nack: false` drops it |
| raises anything else | goes to the [`dlq`](../cookbook/dlq.md), or is logged and dropped without one |

A returned dict, `str` or `bytes` keeps the metadata of the incoming message, and so does
`message.with_json(data)`. A new `Message` has only its own: `Message.from_json(data, metadata)`
replaces the metadata, and without the second argument it is empty. A `kind` that a later
handler dispatches on is then gone.

The `dlq` line matters: without it, an unexpected `KeyError` loses the message. Call
`init_logging()` at startup to see such errors in Python's `logging`; by default the engine
logs nothing.

## Batches for models and databases

`with_batch_handler` gets every message of a batch in one call, so a model or a database sees
many rows at once. Return one result per message, in the same order:

```python
def score(messages):
    rows = [m.json() for m in messages]
    scores = model.predict([row["features"] for row in rows])
    return [
        m.with_json({**row, "score": float(s)})
        for m, row, s in zip(messages, rows, scores)
    ]

route = Route.from_config({**config, "batch_size": 256}, "scoring").with_batch_handler(score)
```

`batch_size` is an upper limit: a route takes what is already waiting and doesn't wait for a
full batch. For whole DataFrames without JSON per row, a Python sink can take
[Arrow blocks](https://github.com/marcomq/mq-bridge/blob/main/bindings/python/README.md#custom-endpoints-and-middleware).

## In a web app

Create publishers and callers once per process, for example in FastAPI's lifespan:

```python
from contextlib import asynccontextmanager

from fastapi import FastAPI
from mq_bridge import Caller, Publisher


@asynccontextmanager
async def lifespan(app):
    app.state.orders = Publisher.from_config({"nats": {"url": "nats://localhost:4222", "subject": "orders"}})
    with Caller.from_file("routes.yaml", "customer") as customer:
        app.state.customer = customer
        yield


app = FastAPI(lifespan=lifespan)


@app.post("/orders")
def create_order(order: dict):   # plain `def`: FastAPI runs it in a thread
    app.state.orders.send_json(order, {"kind": "order.created"})
    return {"accepted": True}


@app.get("/customers/{customer_id}")
async def get_customer(customer_id: int):
    return await app.state.customer.acall(customer_id=customer_id)
```

- `Publisher` blocks until the broker accepts the message. In `async def` code, call it with
  `await asyncio.to_thread(publisher.send_json, order)`.
- `Caller.acall()` is made for asyncio. Calls awaited at the same time reach the route as one
  batch, so a [`lookup`](batching.md) answers them with one query.

mq-bridge can also serve HTTP itself, without a web framework: use `http` as the input and
`response` as the output, see [Request / reply](request-reply.md).

## Worker processes

Create mq-bridge objects in the process that uses them. Threads don't survive a `fork`, so a
`Publisher` made before it hangs in the child. With `multiprocessing`, Celery or gunicorn's
`--preload`, create it in the worker (a lifespan or worker-start hook does that), or use the
`spawn` start method.

To spread a topic over several processes, start the same route in each of them with the same
Kafka `group_id`, or on the same queue.

## Test without a broker

Swap the endpoints for `memory` and keep the handler:

```python
from mq_bridge import Consumer, Publisher, Route

IN = {"memory": {"topic": "orders.in"}}
OUT = {"memory": {"topic": "orders.out"}}


def test_orders_are_checked():
    results = Consumer.from_config(OUT)
    with Route.from_config({"input": IN, "output": OUT}, "orders").with_handler(check):
        Publisher.from_config(IN).send_json({"id": 1, "amount": 5})
        [message] = results.poll(max=10, timeout_ms=5000)
    assert message.json() == {"id": 1, "amount": 5, "checked": True}
```

More in [Test message handlers without a broker](../use-cases/test-without-a-broker.md).

## Where to go next

- [Microservices in Rust and Python](rust-and-python.md): services in both languages that call
  each other, and which transport to use.
- [Batching lookups behind one call](batching.md) and [Request / reply](request-reply.md).
- [Custom endpoints in Python](../engine/extending.md#python) for a system that only has a
  Python SDK.
- [Language bindings API](../reference/bindings.md) and the
  [connector pages](../connectors/README.md) for every endpoint's fields.
