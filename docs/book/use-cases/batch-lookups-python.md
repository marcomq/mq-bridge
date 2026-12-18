<!-- description: Batch the database lookups of an asyncio service (FastAPI, Strawberry GraphQL) into one query per batch with one awaited call per request: no batch function, no loader per request, and about twice the throughput of a DataLoader up to a few hundred concurrent requests. Runnable example. -->

# Batch database lookups in Python: faster than a DataLoader at everyday traffic

Every request of a FastAPI or GraphQL service awaits one call, and the calls awaited at the
same moment are answered by one query. Batching like this needs no batch function in your code
and no loader per request: the query is part of an mq-bridge route, and
`await customers.acall(id=key)` is all a request does.

Measured against Strawberry's DataLoader and aiodataloader, the caller answers about twice as
many requests per second from one to a few hundred concurrent requests, where most services
spend most of their time. From about a thousand concurrent requests on, the DataLoader is ahead.

Runnable example: [`examples/batch-lookups-python`](https://github.com/marcomq/mq-bridge/tree/main/examples/batch-lookups-python).

## The problem: one query per request, or batching code of your own

A GraphQL list query whose items each need a row from another table, orders with their
customer, calls one resolver per order. A REST service under load does the same across
requests. There are two common answers:

- **One query per request** is simple and fast for a single request. Under load every request
  pays its own round trip to the database, and the pool runs out: in the measurement below it
  stays at about 11,000 lookups per second however many requests wait.
- **A DataLoader** collects the keys of one event-loop iteration and sends one
  `WHERE id = ANY($1)` query. That scales, and the batching is code you write: a batch function
  that queries, maps the rows back to the keys in order and fills the gaps for missing keys, and
  a loader per request.

With Strawberry the DataLoader version looks like this:

```python
import asyncpg
import strawberry
from strawberry.dataloader import DataLoader
from strawberry.fastapi import GraphQLRouter


@strawberry.type
class Customer:
    id: int
    name: str
    tier: str


async def load_customers(ids: list[int]) -> list[Customer | None]:
    rows = await pool.fetch("SELECT id, name, tier FROM customers WHERE id = ANY($1)", ids)
    by_id = {r["id"]: Customer(**dict(r)) for r in rows}
    return [by_id.get(i) for i in ids]          # same order as the keys, None for gaps


async def get_context():
    return {"customers": DataLoader(load_fn=load_customers)}   # one loader per request


@strawberry.type
class Order:
    id: int
    customer_id: int

    @strawberry.field
    async def customer(self, info: strawberry.Info) -> Customer | None:
        return await info.context["customers"].load(self.customer_id)


graphql = GraphQLRouter(schema, context_getter=get_context)   # pool created at startup
```

## The solution: a route that answers calls

The query goes into a route:

```yaml
# routes.yaml
customers:
  batch_size: 256
  input:
    middlewares:
      - lookup:
          from:
            sqlx:
              url: "postgres://app:app@127.0.0.1:5432/app"
              table: customers
              lookup_query: "SELECT id, name, tier FROM customers WHERE id IN (%{payload:id}::bigint)"
          into: $
```

The resolver awaits the caller:

```python
@strawberry.type
class Order:
    id: int
    customer_id: int

    @strawberry.field
    async def customer(self) -> Customer | None:
        row = await state["customers"].acall(id=self.customer_id)
        return Customer(**row) if row else None
```

And a REST endpoint awaits the same caller:

```python
@app.get("/customers/{customer_id}")
async def get_customer(customer_id: int):
    row = await state["customers"].acall(id=customer_id)
    if row is None:
        raise HTTPException(status_code=404)
    return row
```

The caller is created once in FastAPI's lifespan:

```python
@asynccontextmanager
async def lifespan(app):
    with Caller.from_file("routes.yaml", "customers") as customers:
        state["customers"] = customers
        yield
```

What the route does for you:

- **One query per batch.** The calls awaited at the same moment reach the route as one batch.
  The `IN (…)` around the placeholder collects their keys, and on Postgres it runs as
  `= ANY($1)` with an array, so every batch size shares one prepared statement. In the example,
  the five customers of a GraphQL query usually take one query; the first call may go out
  alone, before the others are queued.
- **No waiting for a batch.** A call that arrives alone is sent at once. The route batches only
  what is already waiting.
- **Rows back to their callers.** Each caller gets its own row. A missing key gives `None`, and a
  key that two callers ask for in the same batch answers both.
- **Across requests.** A DataLoader per request batches the resolvers of one GraphQL request.
  The caller batches everything awaited at the same moment in the process, so concurrent
  requests share queries too.
- **Another database:** replace the `sqlx` block. The same caller asks MySQL, SQLite, MongoDB,
  ClickHouse or an HTTP service; see [Enrichment & lookups](../cookbook/lookup.md).

## Runnable example

[`examples/batch-lookups-python`](https://github.com/marcomq/mq-bridge/tree/main/examples/batch-lookups-python)
is a FastAPI app with the REST endpoint and the GraphQL API above, against Postgres in Docker:

```bash
pip install -r requirements.txt
docker compose up -d --wait
uvicorn app:app --port 8000
```

`./test.sh` checks the answers, the 404 for an unknown customer, the `null` customer of an order
without one, and that the GraphQL request with five orders sends fewer than five queries to `customers`. CI
runs it.

## Measured

Each client fetches one row per request by primary key from a 1M-row Postgres table and awaits
the answer before its next request; every answer is checked. All variants use a pool of eight
connections and batches of at most 256.

Lookups per second:

| Concurrent requests | one query per request | Strawberry DataLoader | aiodataloader | mq-bridge `acall` (tuned) |
|---:|---:|---:|---:|---:|
| 1 | 2,700 | 2,400 | 2,300 | **4,900** (3,700) |
| 16 | 11,600 | 33,200 | 32,500 | **38,300** (37,400) |
| 64 | 11,400 | 44,800 | 48,000 | **103,200** (100,600) |
| 256 | 10,700 | 85,300 | 79,200 | **153,800** (210,800) |
| 1,024 | 9,900 | 322,400 | **356,500** | 159,100 (294,800) |

- **`acall`** is the route above, with its defaults.
- **In parentheses, the tuned route:** it adds `concurrency: 4` and a
  `parallel: { max_in_flight: 16 }` middleware, so several batches run at once. That pays off
  from a few hundred concurrent requests on and costs a little below.
- **At 1,024 concurrent requests** the DataLoaders are ahead: with that many calls in each
  event-loop iteration, their batches fill up completely.

MacBook (M5), Postgres 17 in Docker, mq-bridge 2.1.0, strawberry-graphql 0.347, aiodataloader
0.4, asyncpg 0.32, uvloop, median of two runs of five seconds. The script is
[`bindings/python/analysis/bench_dataloader.py`](https://github.com/marcomq/mq-bridge/blob/main/bindings/python/analysis/bench_dataloader.py).

## When not to use mq-bridge for this

- **A GraphQL schema that already uses DataLoaders everywhere,** with their cache per request:
  the DataLoader is part of the framework there, and a caller would replace only the batch
  function.
- **A thousand and more requests waiting at the same moment** in one process: the DataLoaders
  got more out of that load in this measurement.
- **Lookups that depend on each other** within one request, such as a customer and then the
  customer's region: each step is its own call, and each one waits for its own batch.

## Alternatives

- **One query per request** on an asyncpg pool: the simplest code, and enough while traffic is
  low. Past the size of the pool, requests queue for a connection.
- **Strawberry's DataLoader or aiodataloader:** the standard for GraphQL, with a cache per
  request; you write and maintain the batch function.
- **A cache in front of the database** (Redis, an in-process LRU): fewer queries for keys that
  repeat, at the price of stale data and invalidation. It combines with either approach.
