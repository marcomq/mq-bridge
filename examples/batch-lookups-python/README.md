# Batch database lookups in Python: FastAPI and GraphQL

A FastAPI app with a REST endpoint and a GraphQL API. Every request that needs a customer awaits
one call, `await customers.acall(id=...)`. The calls awaited at the same moment reach an
mq-bridge route as one batch, and one query answers them; a lone call is sent at once.

Explained in the book: [Batch database lookups in Python](https://marcomq.github.io/mq-bridge/use-cases/batch-lookups-python.html).

## Run it

Needs Docker and Python 3.10 or later.

```bash
pip install -r requirements.txt
docker compose up -d --wait
uvicorn app:app --port 8000
```

In a second terminal:

```bash
curl http://127.0.0.1:8000/customers/1
curl http://127.0.0.1:8000/graphql -H 'Content-Type: application/json' \
  -d '{"query": "{ orders { id customer { name } } }"}'
```

The GraphQL query resolves the customer of five orders with usually one query to `customers`.

`./test.sh` does all of this and checks the answers; CI runs it.

## Files

- [`routes.yaml`](routes.yaml): the route that answers the calls, with a batched `lookup`
- [`app.py`](app.py): FastAPI and Strawberry GraphQL, one `acall` per customer
- [`init.sql`](init.sql): customers and orders, one order for a customer that doesn't exist
