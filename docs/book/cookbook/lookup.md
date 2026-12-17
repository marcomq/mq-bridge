# Enrichment & lookups

The [`lookup`](../engine/reference.md#lookup) middleware asks another endpoint for each message
and writes the answer into the payload. Use it to join an event with master data, or to add
features such as a previous value (for counters and sums that need
no database, see [running aggregates](aggregate.md)). The endpoint asked must answer:
`http`, `static`, `mongodb` with `find`, `sqlx` or `clickhouse` with `lookup_query`, `nats` /
`memory` with `request_reply: true`, or `grpc` to an mq-bridge `grpc` input whose route replies.
For a model's answer or an embedding, see [LLM calls in a pipeline](llm.md).

## Enrich, then route on the result

On an output, the enriched message goes on to the next endpoint. `lookup.found` tells a
`switch` whether the record exists:

```yaml
orders_enrich:
  input: { kafka: { topic: "orders", url: "localhost:9092" } }
  output:
    middlewares:
      - lookup:
          from:
            sqlx:
              url: "postgres://localhost/crm"
              table: "customers"
              lookup_query: "SELECT id, name, tier FROM customers WHERE id IN (%{payload:customer_id}::int)"
          into: customer
    switch:
      metadata_key: "lookup.found"
      cases:
        "true":  { kafka: { topic: "orders.enriched", url: "localhost:9092" } }
        "false": { kafka: { topic: "orders.unknown_customer", url: "localhost:9092" } }
```

Because the key sits inside `IN (…)`, one query answers the whole batch and rows are matched
back to messages by `id`. Write `WHERE id = %{payload:customer_id}` instead for one query per
message. A failed lookup fails only its message; list `retry` / `dlq` after `lookup` to handle it.

## Attach all matching records as an array

`lookup_result: all` answers with every row instead of the first, as a JSON array. It works
the same on `sqlx`, `clickhouse` and `mongodb`:

```yaml
input:
  kafka: { topic: "tickets", url: "localhost:9092" }
  middlewares:
    - lookup:
        from:
          sqlx:
            url: "postgres://localhost/crm"
            table: "orders"
            lookup_query: "SELECT id, customer_id, status FROM orders WHERE customer_id IN (%{payload:customer_id}::int) ORDER BY id"
            lookup_result: all
        into: orders
```

`{"customer_id": 7}` becomes
`{"customer_id": 7, "orders": [{"id": 1, "customer_id": 7, "status": "open"}, …]}`. A customer
without orders gets `[]`, and `lookup.found` is `false`. Nothing limits the number of rows;
see [All records](../engine/reference.md#all-records-lookup_result-all) for how to cap them.

An `http` lookup needs no setting: a response that is an array is written as an array.

An array that a SQL query builds itself, with `json_agg(…)::text` (Postgres) or
`json_group_array(…)` (SQLite), arrives as a string. Decode it with
[`transform`](transform.md#decode-an-embedded-json-string).

## Several lookups, before the handler

On an input, the handler already sees the enriched message. Lookups in `entries` run in
parallel, so a batch waits for the slowest one, not the sum:

```yaml
input:
  kafka: { topic: "payments", url: "localhost:9092" }
  middlewares:
    - lookup:
        concurrency: 64
        entries:
          - into: features.user
            from:
              mongodb:
                url: "mongodb://localhost:27017"
                database: "features"
                collection: "users"
                find: '{"_id": "%{payload:user_id}"}'
          - into: features.card_avg
            from:
              sqlx:
                url: "postgres://localhost/payments"
                table: "payments"
                lookup_query: >-
                  SELECT avg(amount)::text AS avg20 FROM (SELECT amount FROM payments
                  WHERE card_id = %{payload:card_id} ORDER BY ts DESC LIMIT 20) t
```

Each entry sets `lookup.<into>.found`; `lookup.found` is `true` only when all of them found
something. On an input a temporary error nacks the whole batch, so the source redelivers it,
and reconnects the route. A permanent error (non-JSON payload, HTTP 4xx, a query error) is
logged and drops only its message.

## Many batches at once on an input

Input middlewares handle one batch at a time, so a slow lookup on an input holds up the next
read. A `parallel` marker below the lookup lets up to `max_in_flight` batches be enriched at
once, still handed on in read order. Entries below the marker sit nearer the source and run
first, one batch at a time. Anything that keeps state across batches, such as
`deduplication`, goes there:

```yaml
input:
  kafka: { topic: "orders", url: "localhost:9092" }
  middlewares:
    - lookup:
        from: { http: { url: "http://customers.internal" } }
        metadata: { http_path: "/customers/%{payload:customer_id}" }
        into: customer
    - parallel: { max_in_flight: 8 }
    - deduplication: { store: "memory://orders", ttl_seconds: 3600, key: "%{payload:order_id}" }
```

On an output, raise the route's `concurrency`. If the sink keeps source order (`file`,
`dir_spool`), also put `parallel: {}` below the `lookup`, or the lookups still run one batch
at a time; see [`parallel` on an output](../engine/reference.md#on-an-output).

## Postgres gotchas

- Cast placeholders to the column type: `WHERE id = %{payload:author_id}::int`. A field
  missing from the payload, e.g. on a CDC delete, is otherwise bound as text and fails.
- Cast `NUMERIC`, `TIMESTAMPTZ` and similar result columns to `::text`. They arrive as JSON
  strings.
- A `lookup_query` answers with the first row only, unless `lookup_result` is `all`; use
  `ORDER BY … LIMIT 1` for "the latest". A batched (`IN`) query takes no plain `LIMIT`.

A `lookup` combined with per-key totals from `aggregate`, as a runnable example:
[Enrich events and add per-key totals](../use-cases/enrich-and-aggregate-orders.md).
