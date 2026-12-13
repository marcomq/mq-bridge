<!-- description: Build microservices in Rust and Python on one library: separate processes, the same route config, gRPC, HTTP or NATS between them, and a service you can move from Python to Rust without touching its callers. -->

# Microservices in Rust and Python

mq-bridge is the same engine in Rust and in Python. Services in both languages can therefore
share one config format, one message model and one way to handle errors, and talk to each other
without a hand-written client:

- **Each service runs in its own process.** Python services don't share a GIL with each other
  or with a Rust service. A crash or a memory leak stays in one service, and each one is
  deployed and scaled on its own.
- **The language is a detail of one service.** Callers know an address and a message. Write a
  service in Python, and move it to Rust later if it needs the speed; nobody else changes.
- **The transport is a detail of the config.** The same handler answers over gRPC, HTTP or
  NATS.

To speed up one slow function inside a single Python process, this is the wrong tool: use
PyO3 for that.

## Example: one service, two languages

Two services in a chain: `orders` completes an order, `pricing` adds the total, and the answer
goes back to the client. `pricing` exists in Rust and in Python. The code is in
[`examples/rust-and-python`](https://github.com/marcomq/mq-bridge/tree/main/examples/rust-and-python).

```text
client ◀── HTTP ──▶ orders (Python) ◀── gRPC ──▶ pricing (Rust or Python)
```

Every service is a route: an input, a handler and an output. The output of `orders` is the
address of `pricing`, so the config connects the services and the handlers contain only the
work. All services read the same file:

```yaml
# Read by both services. The addresses are the contract between them, not the language.
routes:
  # client -> orders -> pricing, and the answer goes back the same way
  orders:
    input:
      http: { url: "127.0.0.1:8080" }
    output:
      grpc: { url: "http://127.0.0.1:50051", topic: "pricing" }

  # Adds the price. `response` answers the caller.
  pricing:
    input:
      grpc: { url: "127.0.0.1:50051", server_mode: true, topic: "pricing" }
    output:
      response: {}
```

`orders` in Python. What the handler returns goes to the output of its route:

```python
"""The `orders` service: completes an order. The route then sends it to `pricing`."""

from mq_bridge import Route


def complete(message):
    order = message.json()
    order.setdefault("quantity", 1)
    return order


if __name__ == "__main__":
    Route.from_file("routes.yaml", "orders").with_handler(complete).run()
```

`pricing` in Python:

```python
"""The `pricing` service in Python. `src/main.rs` is the same service in Rust."""

from mq_bridge import Message, Route

MAX_QUANTITY = (2**64 - 1) // 250  # the total fits a u64, as in Rust


def price(message):
    order = message.json()
    quantity = order.get("quantity")
    if type(quantity) is not int or not 0 <= quantity <= MAX_QUANTITY:
        # A reply, not an exception: that would fail the whole gRPC call of `orders`.
        return Message.from_json({"error": "invalid quantity"}, {"http_status_code": "400"})
    order["total_cents"] = quantity * 250
    order["priced_by"] = "python"
    return order


if __name__ == "__main__":
    Route.from_file("routes.yaml", "pricing").with_handler(price).run()
```

`pricing` in Rust:

```rust,ignore
//! The `pricing` service in Rust. `python/pricing.py` is the same service in Python.

use mq_bridge::{CanonicalMessage, Handled, HandlerError, Route, anyhow, plugin};
use serde_json::{Value, json};

async fn price(message: CanonicalMessage) -> Result<Handled, HandlerError> {
    let mut order: Value = message
        .parse()
        .map_err(|error| HandlerError::NonRetryable(error.into()))?;
    let Some(total) = order["quantity"]
        .as_u64()
        .and_then(|quantity| quantity.checked_mul(250))
    else {
        // A reply, not an error: an error would fail the whole gRPC call of `orders`.
        let rejection = CanonicalMessage::from(json!({ "error": "invalid quantity" }))
            .with_metadata_kv("http_status_code", "400");
        return Ok(Handled::Publish(rejection));
    };
    order["total_cents"] = total.into();
    order["priced_by"] = "rust".into();
    Ok(Handled::Publish(CanonicalMessage::from(order)))
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // Provides the gRPC endpoint. With the feature `grpc` instead of `plugin`, remove this line
    // and the `plugin` import.
    plugin::load_installed_plugin("full")?;

    let route = Route::from_file("routes.yaml", "pricing")?.with_handler(price);
    let service = route.run("pricing").await?;
    tokio::signal::ctrl_c().await?;
    service.stop().await;
    service.join().await?;
    Ok(())
}
```

```toml
# Cargo.toml
[dependencies]
mq-bridge = { version = "2", default-features = false, features = ["plugin", "yaml"] }
serde_json = "1"
tokio = { version = "1", features = ["macros", "rt-multi-thread", "signal"] }
```

The Rust build compiles no connectors and loads them from the full plugin, as in the
[minimal host](plugin-host.md#get-the-plugin). It uses `plugin` instead of `plugin-host`,
because the `response` output and `Route::from_file` need the typed configuration.

To build without a plugin, compile the gRPC endpoint in: replace the feature `plugin` with `grpc`,
and remove the `load_installed_plugin` line and `plugin` from the `use mq_bridge::{...}` line. The
binary then needs no plugin at runtime, but the first build takes longer. Every other
transport needs its own feature, such as `http` or `nats`, and TLS also needs `rustls-aws-lc`.

```toml
mq-bridge = { version = "2", default-features = false, features = ["grpc", "yaml"] }
```

Start `orders` and one of the two `pricing` services, and send an order:

```console
$ python python/orders.py &
$ cargo run --release &
$ curl -X POST localhost:8080 -d '{"id": 1, "quantity": 3}'
{"id":1,"quantity":3,"total_cents":750,"priced_by":"rust"}
```

Now stop the Rust service and start `python python/pricing.py`. `orders` keeps running:

```console
$ curl -X POST localhost:8080 -d '{"id": 1, "quantity": 3}'
{"id":1,"quantity":3,"total_cents":750,"priced_by":"python"}
```

If `pricing` is down, the client gets a 500. The `orders` route then reconnects, and its HTTP
port is closed for a few seconds meanwhile.

Don't raise in `orders` to reject an order: a message that fails in the handler is dropped, and
the client gets a 202. Put checks that need an error response into the service that answers
with `response: {}`, and return the error as a reply with an `http_status_code`, as `pricing`
does for an invalid quantity. An exception there fails the gRPC call, with the same effect on
`orders` as an outage.

### When a handler needs the answer itself

A chain fits when each service passes its result on. If a handler has to ask another service
and continue with the answer, use a `Publisher` as the client:

```python
customers = Publisher.from_config({"http": {"url": "http://127.0.0.1:8082"}})

def complete(message):
    order = message.json()
    order["customer"] = customers.request_json({"id": order["customer_id"]}).json()
    return order
```

`request_json` waits for the answer; `send_json` only delivers the message.

## Which transport?

Use **gRPC** between your own services, **HTTP** towards browsers and services without
mq-bridge, and a **broker** when a message must not be lost while a service is down.

| | Answers | Many callers at once | Batch in one call | TLS | Use it for |
| :--- | :---: | :---: | :---: | :---: | :--- |
| `grpc` | yes | yes | yes | yes | calls between your own services |
| `http` | yes | yes | no, one request per message | yes | browsers, webhooks, services without mq-bridge |
| `nats` with `request_reply` | yes | yes | no | yes | calls to several instances without a load balancer |
| `kafka`, `amqp`, `nats` (JetStream) | no | yes | yes | yes | events and jobs that survive a restart |
| `zeromq` (`req` / `rep`) | yes | no, one exchange at a time | with `format: json` | no | one caller with large batches on a trusted host |
| `memory` with `ipc://` | no | no, one publisher | yes | no | a one-way stream on one host |

- **gRPC** needs no `.proto` file between mq-bridge services. A service in another language
  can use the published one, see [gRPC](../connectors/grpc.md).
- **ZeroMQ** is fast for a single caller. A `rep` socket finishes one request before it reads
  the next, so many callers wait for each other, and it has neither encryption nor
  authentication.
- **Kafka, AMQP and MQTT** can answer a request that names a reply topic or queue, but an
  mq-bridge output to them doesn't wait for the answer.

To switch, change both ends in `routes.yaml` and leave the code alone. For HTTP:

```yaml
routes:
  orders:
    input:
      http: { url: "127.0.0.1:8080" }
    output:
      http: { url: "http://127.0.0.1:50051", pass_through_status: true }

  pricing:
    input:
      http: { url: "127.0.0.1:50051" }
    output:
      response: {}
```

With `pass_through_status`, an outage of `pricing` becomes a 502 and the port of `orders` stays
open.

## Calls or events

A call couples two services: when `pricing` is down, `orders` can't answer. Where the caller
doesn't need the result at once, publish an event and let the other service consume it at its
own pace. The input and the output are then both broker endpoints, and retries and a
[dead-letter queue](../cookbook/dlq.md) are part of the config:

```yaml
routes:
  invoices:                     # this service can be Rust or Python, too
    input:
      kafka: { url: "localhost:9092", topic: "orders.priced", group_id: "invoices" }
    output:
      middlewares:
        - retry: { max_attempts: 5 }
        - dlq: { endpoint: { kafka: { url: "localhost:9092", topic: "invoices.failed" } } }
      kafka: { url: "localhost:9092", topic: "invoices.created" }
```

Such messages can arrive more than once, so a handler must tolerate repeats, see
[Delivery guarantees](../engine/delivery.md).

## Scaling

- **More instances of a consumer**: start the same service again with the same Kafka
  `group_id` or on the same queue. This is also how a Python service uses several cores.
- **More instances behind a call**: a gRPC or HTTP address needs a load balancer in front, for
  example a Kubernetes service. gRPC keeps its connection open, so the balancer must distribute
  requests and not connections. With NATS, the instances share a subject and need no balancer.
- **Batches**: `with_batch_handler` in Python gets the waiting requests in one call, see the
  [Python guide](python.md#batches-for-models-and-databases).

## See also

- [Python guide](python.md) and [Embed the library](embedding.md)
- [Request / reply](request-reply.md)
- [Transactional outbox](../use-cases/transactional-outbox-postgres-kafka.md) for events that
  belong to a database change
