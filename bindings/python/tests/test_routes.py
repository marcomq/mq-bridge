"""Brokerless end-to-end tests for the route/publisher runtime surface.

These exercise the actual compiled extension (not just internal Rust units)
over in-memory endpoints, so no Docker services are required.
"""

import asyncio
import gc
import json
import threading
import time
import uuid
import weakref
from pathlib import Path

import pytest

from mq_bridge import (
    Caller,
    Consumer,
    MemoryDrainer,
    Message,
    NonRetryableError,
    Publisher,
    RetryableError,
    Route,
    StaticFiles,
)


def _unique(prefix: str) -> str:
    return f"{prefix}.{uuid.uuid4().hex}"


def _transform_config(in_topic: str, out_topic: str) -> dict:
    return {
        "routes": {
            "transform_route": {
                "batch_size": 64,
                "input": {"memory": {"topic": in_topic, "capacity": 4096}},
                "output": {"memory": {"topic": out_topic, "capacity": 4096}},
            }
        },
        "publishers": {
            "pub": {"memory": {"topic": in_topic, "capacity": 4096}}
        },
    }


@pytest.mark.parametrize("executor", ["worker", "direct"])
def test_from_config_round_trip(monkeypatch: pytest.MonkeyPatch, executor: str) -> None:
    monkeypatch.setenv("MQ_BRIDGE_PY_HANDLER_EXECUTOR", executor)

    in_topic = _unique("pytest.in")
    out_topic = _unique("pytest.out")
    config = _transform_config(in_topic, out_topic)

    route = Route.from_config(config, "transform_route")
    publisher = Publisher.from_config(config, "pub")
    drainer = MemoryDrainer.from_topic(out_topic, 4096)

    def transform(data):
        data["value"] += 1
        return data

    route.add_handler("bench.tick", transform)
    route.start()
    try:
        for value in range(50):
            publisher.send_json({"value": value}, {"kind": "bench.tick"})
        drained = drainer.drain(50, timeout=10.0)
    finally:
        route.stop()
        route.join()

    assert drained == 50


def test_context_manager_starts_and_stops() -> None:
    in_topic = _unique("pytest.cm.in")
    out_topic = _unique("pytest.cm.out")
    config = _transform_config(in_topic, out_topic)

    route = Route.from_config(config, "transform_route").add_handler(
        "bench.tick", lambda data: data
    )
    publisher = Publisher.from_config(config, "pub")
    drainer = MemoryDrainer.from_topic(out_topic, 4096)

    with route:
        for value in range(10):
            publisher.send_json({"value": value}, {"kind": "bench.tick"})
        assert drainer.drain(10, timeout=10.0) == 10


def test_start_rejects_double_start() -> None:
    in_topic = _unique("pytest.dup.in")
    out_topic = _unique("pytest.dup.out")
    route = Route.from_config(_transform_config(in_topic, out_topic), "transform_route")
    route.add_handler("bench.tick", lambda data: data)

    route.start()
    try:
        with pytest.raises(RuntimeError):
            route.start()
    finally:
        route.stop()
        route.join()


def test_run_blocks_until_stop() -> None:
    """run() must not return until another thread calls stop() — this is the
    blocking contract that start() exists to avoid."""
    in_topic = _unique("pytest.run.in")
    out_topic = _unique("pytest.run.out")
    route = Route.from_config(_transform_config(in_topic, out_topic), "transform_route")
    route.add_handler("bench.tick", lambda data: data)

    returned = threading.Event()

    def run() -> None:
        route.run()
        returned.set()

    thread = threading.Thread(target=run, daemon=True)
    thread.start()

    # Give run() a moment; it should still be blocking.
    time.sleep(0.3)
    assert not returned.is_set()

    route.stop()
    assert returned.wait(timeout=5.0)
    thread.join(timeout=5.0)


def test_stop_frees_the_name_for_a_route_started_right_after() -> None:
    """stop() returns once the name is free, so a new route of that name starts at once."""
    config = _transform_config(_unique("pytest.again.in"), _unique("pytest.again.out"))
    out_topic = config["routes"]["transform_route"]["output"]["memory"]["topic"]
    publisher = Publisher.from_config(config, "pub")
    drainer = MemoryDrainer.from_topic(out_topic, 4096)

    first = Route.from_config(config, "transform_route").add_handler("bench.tick", lambda d: d)
    for _ in range(5):
        first.start()
        first.stop()
    first.join()

    second = Route.from_config(config, "transform_route").add_handler("bench.tick", lambda d: d)
    with second:
        for value in range(10):
            publisher.send_json({"value": value}, {"kind": "bench.tick"})
        assert drainer.drain(10, timeout=10.0) == 10


def test_a_deleted_publisher_leaves_another_on_its_shared_pool_working(tmp_path: Path) -> None:
    """Two publishers on one SQLite file share a pool; it must outlive the one that opened it."""
    endpoint = {
        "sqlite": {
            "url": f"sqlite://{tmp_path / 'shared.db'}",
            "table": "events",
            "auto_create_table": True,
        }
    }
    first = Publisher.from_config(endpoint)
    second = Publisher.from_config(endpoint)
    first.send_json({"value": 0})
    del first
    gc.collect()
    second.send_json({"value": 1})

    reader = Consumer.from_config({"sqlite": {**endpoint["sqlite"], "cursor_column": "id"}})
    received = []
    deadline = time.monotonic() + 10
    while len(received) < 2 and time.monotonic() < deadline:
        received.extend(reader.poll(max=10, timeout_ms=1000))
    # A row comes back with its columns; the payload column is a BLOB, shown as hex.
    values = [json.loads(bytes.fromhex(m.json()["payload"]))["value"] for m in received]
    assert sorted(values) == [0, 1]


def _threads() -> "int | None":
    status = Path("/proc/self/status")
    if not status.exists():
        return None
    line = next(l for l in status.read_text().splitlines() if l.startswith("Threads:"))
    return int(line.split()[1])


def test_many_objects_share_one_runtime() -> None:
    """Each object must not bring its own thread pool: 1.7 started one per object."""
    if _threads() is None:
        pytest.skip("counts threads through /proc")
    endpoint = {"memory": {"topic": _unique("pytest.threads"), "capacity": 4096}}
    warm = Publisher.from_config(endpoint)
    warm.send_json({"value": 0})
    before = _threads()

    publishers = [Publisher.from_config(endpoint) for _ in range(50)]
    consumers = [Consumer.from_config({"memory": {"topic": _unique("pytest.t"), "capacity": 8}}) for _ in range(20)]
    for publisher in publishers:
        publisher.send_json({"value": 1})

    grown = _threads() - before
    assert grown < 10, f"{grown} threads for 70 objects"
    del publishers, consumers


def test_consumer_poll_and_commit_round_trip() -> None:
    topic = _unique("pytest.consumer")
    endpoint = {"memory": {"topic": topic, "capacity": 4096}}

    publisher = Publisher.from_config(endpoint)
    consumer = Consumer.from_config(endpoint)

    for value in range(5):
        publisher.send_json({"value": value}, {"kind": "bench.tick"})

    received = []
    while len(received) < 5:
        batch = consumer.poll(max=10, timeout_ms=5000)
        assert batch, "poll timed out before all messages arrived"
        received.extend(batch)
    consumer.commit()

    assert [m.json()["value"] for m in received] == list(range(5))
    assert received[0].metadata["kind"] == "bench.tick"


def test_consumer_poll_batch_ack_round_trip() -> None:
    topic = _unique("pytest.consumer.pollbatch")
    endpoint = {"memory": {"topic": topic, "capacity": 4096}}

    publisher = Publisher.from_config(endpoint)
    consumer = Consumer.from_config(endpoint)

    for value in range(3):
        publisher.send_json({"value": value})

    received = []
    while len(received) < 3:
        messages, token = consumer.poll_batch(max=10, timeout_ms=5000)
        assert messages, "poll_batch timed out before all messages arrived"
        assert token is not None
        received.extend(messages)
        consumer.ack(token)  # ack just this batch by token

    assert [m.json()["value"] for m in received] == list(range(3))


def test_consumer_poll_batch_timeout_returns_none_token() -> None:
    topic = _unique("pytest.consumer.pollbatch.empty")
    consumer = Consumer.from_config({"memory": {"topic": topic, "capacity": 16}})

    messages, token = consumer.poll_batch(max=4, timeout_ms=200)
    assert messages == []
    assert token is None


def test_consumer_nack_token_redelivers_batch() -> None:
    topic = _unique("pytest.consumer.nack")
    # Since 2.0, the in-memory endpoint redelivers nacked messages by default.
    endpoint = {"memory": {"topic": topic, "capacity": 4096}}

    publisher = Publisher.from_config(endpoint)
    consumer = Consumer.from_config(endpoint)

    publisher.send_json({"value": 1})

    messages, token = consumer.poll_batch(max=10, timeout_ms=5000)
    assert [m.json()["value"] for m in messages] == [1]
    consumer.nack(token)  # release for redelivery instead of acking

    messages, token = consumer.poll_batch(max=10, timeout_ms=5000)
    assert [m.json()["value"] for m in messages] == [1], "nacked batch was not redelivered"
    consumer.ack(token)


def test_consumer_nack_all_redelivers() -> None:
    topic = _unique("pytest.consumer.nackall")
    endpoint = {"memory": {"topic": topic, "capacity": 4096}}

    publisher = Publisher.from_config(endpoint)
    consumer = Consumer.from_config(endpoint)

    publisher.send_json({"value": 1})
    publisher.send_json({"value": 2})

    # Two separate outstanding batches, neither acked.
    first, _ = consumer.poll_batch(max=1, timeout_ms=5000)
    second, _ = consumer.poll_batch(max=1, timeout_ms=5000)
    assert {m.json()["value"] for m in first + second} == {1, 2}

    consumer.nack()  # nack every outstanding batch

    redelivered = []
    while len(redelivered) < 2:
        messages, token = consumer.poll_batch(max=10, timeout_ms=5000)
        assert messages, "nack-all batch was not redelivered"
        redelivered.extend(messages)
        consumer.ack(token)
    assert {m.json()["value"] for m in redelivered} == {1, 2}


def test_consumer_ack_unknown_token_raises() -> None:
    topic = _unique("pytest.consumer.badtoken")
    consumer = Consumer.from_config({"memory": {"topic": topic, "capacity": 16}})

    with pytest.raises(ValueError):
        consumer.ack(123)
    with pytest.raises(ValueError):
        consumer.nack(123)


def test_consumer_poll_timeout_returns_empty() -> None:
    topic = _unique("pytest.consumer.empty")
    consumer = Consumer.from_config({"memory": {"topic": topic, "capacity": 16}})

    assert consumer.poll(max=4, timeout_ms=200) == []
    assert consumer.exhausted is False


def test_consumer_status_reports_endpoint() -> None:
    topic = _unique("pytest.consumer.status")
    consumer = Consumer.from_config({"memory": {"topic": topic, "capacity": 16}})

    status = consumer.status()
    assert isinstance(status, dict)
    assert status["healthy"] is True
    # `pending` is present for the memory backend (channel depth); on transports
    # without a backlog concept it may be absent/None.
    assert "pending" in status


def test_consumer_close_is_idempotent_and_blocks_use() -> None:
    topic = _unique("pytest.consumer.close")
    consumer = Consumer.from_config({"memory": {"topic": topic, "capacity": 16}})

    consumer.close()
    consumer.close()  # idempotent

    with pytest.raises(RuntimeError):
        consumer.poll(max=1, timeout_ms=50)
    with pytest.raises(RuntimeError):
        consumer.status()


def test_consumer_context_manager_closes() -> None:
    topic = _unique("pytest.consumer.cm")
    with Consumer.from_config({"memory": {"topic": topic, "capacity": 16}}) as consumer:
        assert consumer.poll(max=1, timeout_ms=50) == []

    # Closed on exit.
    with pytest.raises(RuntimeError):
        consumer.poll(max=1, timeout_ms=50)


def test_publisher_request_json_echoes_via_config() -> None:
    publisher = Publisher.from_config({"response": {}}, "echo")

    reply = publisher.request_json({"order_id": 7, "status": "ok"})

    assert reply.json() == {"order_id": 7, "status": "ok"}
    assert reply.id is not None


def test_publisher_from_config_without_name_uses_bare_endpoint() -> None:
    # No name => the mapping is a single bare endpoint body.
    publisher = Publisher.from_config({"response": {}})

    reply = publisher.request(b"ping")

    assert reply.payload == b"ping"


def test_route_from_config_without_name_uses_bare_route() -> None:
    in_topic = _unique("pytest.in")
    out_topic = _unique("pytest.out")

    # No name => the mapping is a single bare route body.
    route = Route.from_config(
        {
            "input": {"memory": {"topic": in_topic, "capacity": 4096}},
            "output": {"memory": {"topic": out_topic, "capacity": 4096}},
        }
    ).with_handler(lambda msg: msg)
    publisher = Publisher.from_config({"memory": {"topic": in_topic, "capacity": 4096}})
    drainer = MemoryDrainer.from_topic(out_topic, 4096)

    route.start()
    try:
        publisher.send(b"hello")
        assert drainer.drain(1, timeout=5.0) == 1
    finally:
        route.stop()
        route.join()


def test_publisher_from_str_echoes() -> None:
    publisher = Publisher.from_str(
        """
        publishers:
          echo:
            response: {}
        """,
        "echo",
    )

    reply = publisher.request(b"ping")

    assert reply.payload == b"ping"


def test_from_yaml_str_alias_is_deprecated_but_works() -> None:
    with pytest.warns(DeprecationWarning):
        publisher = Publisher.from_yaml_str("response: {}")

    reply = publisher.request(b"ping")

    assert reply.payload == b"ping"


def _answering_route(prefix: str) -> Route:
    return Route.from_config(
        {
            "input": {"memory": {"topic": _unique(f"pytest.{prefix}")}},
            "output": {"response": {}},
        },
        _unique(prefix),
    )


@pytest.mark.parametrize("executor", ["worker", "direct"])
def test_async_handler_calls_overlap(monkeypatch: pytest.MonkeyPatch, executor: str) -> None:
    monkeypatch.setenv("MQ_BRIDGE_PY_HANDLER_EXECUTOR", executor)
    loops = set()

    async def handler(msg):
        loops.add(asyncio.get_running_loop())
        data = msg.json()
        await asyncio.sleep(0.2)
        if data["n"] < 0:
            raise NonRetryableError("negative input")
        return msg.with_json({"double": data["n"] * 2})

    with Caller.from_route(_answering_route("async").with_handler(handler)) as caller:
        started = time.monotonic()
        answers = caller.call_many([{"n": n} for n in range(50)])
        assert time.monotonic() - started < 2.0  # one after the other would take 10 s
        assert answers == [{"double": n * 2} for n in range(50)]
        with pytest.raises(RuntimeError, match="negative input"):
            caller.call(n=-1)
    assert len(loops) == 1


def test_async_batch_handler_maps_results_and_fails_the_whole_batch() -> None:
    async def handler(messages):
        await asyncio.sleep(0.01)
        numbers = [m.json()["n"] for m in messages]
        if min(numbers) < 0:
            raise NonRetryableError("negative input")
        return [{"double": n * 2} for n in numbers]

    with Caller.from_route(_answering_route("abatch").with_batch_handler(handler)) as caller:
        assert caller.call_many([{"n": n} for n in range(5)]) == [
            {"double": n * 2} for n in range(5)
        ]
        with pytest.raises(RuntimeError, match="negative input"):
            caller.call(n=-1)


def test_a_handler_may_return_any_awaitable() -> None:
    class Later:
        def __init__(self, value):
            self.value = value

        def __await__(self):
            yield from asyncio.sleep(0.01).__await__()
            return self.value

    def done(value):
        loop = asyncio.new_event_loop()
        future = loop.create_future()
        future.set_result(value)
        loop.close()
        return future

    for kind, wrap in (("later", Later), ("future", done)):
        route = _answering_route(f"await_{kind}")
        with Caller.from_route(route.with_handler(lambda m: wrap(m.json()))) as caller:
            assert caller.call(n=1) == {"n": 1}
        route = _answering_route(f"await_batch_{kind}")
        handler = route.with_batch_handler(lambda ms: wrap([m.json() for m in ms]))
        with Caller.from_route(handler) as caller:
            assert caller.call_many([{"n": n} for n in range(3)]) == [{"n": n} for n in range(3)]


def test_a_waiting_async_handler_is_not_garbage_collected() -> None:
    async def handler(msg):
        loop = asyncio.get_running_loop()
        answer = loop.create_future()
        # Nothing but the handler's own task refers to the future it waits for.
        waiting = weakref.ref(answer)

        def finish():
            gc.collect()
            if (future := waiting()) is not None:
                future.set_result(True)

        loop.call_later(0.05, finish)
        return msg.with_json({"ok": await answer})

    with Caller.from_route(_answering_route("agc").with_handler(handler)) as caller:
        assert caller.call(n=1) == {"ok": True}


def test_async_handlers_survive_system_exit_in_one_of_them() -> None:
    async def handler(msg):
        if msg.json()["n"] < 0:
            raise SystemExit("bye")
        return msg.with_json({"ok": True})

    with Caller.from_route(_answering_route("aexit").with_handler(handler)) as caller:
        with pytest.raises(RuntimeError, match="bye"):
            caller.call(n=-1)
        assert caller.call(n=1) == {"ok": True}


def test_static_files_follow_the_disk(tmp_path: Path) -> None:
    (tmp_path / "app.js").write_bytes(b"plain")
    (tmp_path / "app.js.gz").write_bytes(b"zipped")
    files = StaticFiles(tmp_path, revalidate_after=0)

    plain = files.serve("app.js")
    assert plain.payload == b"plain"
    assert "javascript" in plain.metadata["content-type"]
    gzip = files.serve("app.js", accepts_gzip=True)
    assert gzip.payload == b"zipped"
    assert gzip.metadata["content-encoding"] == "gzip"

    (tmp_path / "app.js").write_bytes(b"replaced")
    assert files.serve("app.js").payload == b"replaced"
    assert files.serve("../app.js").metadata["http_status_code"] == "404"
    with pytest.raises(ValueError, match="revalidate_after"):
        StaticFiles(tmp_path, revalidate_after=-1)


def test_caller_returns_the_answer_and_raises_a_handler_error() -> None:
    def handler(msg):
        data = msg.json()
        if data["n"] < 0:
            raise NonRetryableError("negative input")
        return msg.with_json({"double": data["n"] * 2})

    route = Route.from_config(
        {
            "input": {"memory": {"topic": _unique("pytest.caller")}},
            "output": {"response": {}},
        },
        _unique("caller"),
    ).with_handler(handler)

    with Caller.from_route(route) as caller:
        results = []
        threads = [
            threading.Thread(target=lambda n=n: results.append(caller.call({"n": n})))
            for n in range(8)
        ]
        for thread in threads:
            thread.start()
        for thread in threads:
            thread.join()
        assert sorted(r["double"] for r in results) == [n * 2 for n in range(8)]

        started = time.monotonic()
        with pytest.raises(RuntimeError, match="negative input"):
            caller.call(n=-1)
        assert time.monotonic() - started < 5.0

        assert caller.call(n=4, fields="a field, not the mapping") == {"double": 8}
        assert caller.call_message(b'{"n": 5}').json() == {"double": 10}

        first, failed, last = caller.call_many([{"n": 1}, {"n": -1}, {"n": 3}])
        assert first == {"double": 2}
        assert isinstance(failed, RuntimeError) and "negative input" in str(failed)
        assert last == {"double": 6}

        [message] = caller.call_many_messages([b'{"n": 6}'])
        assert message.json() == {"double": 12}

        async def acalls():
            calls = [caller.acall(n=n) for n in range(8)] + [caller.acall({"n": -1})]
            return await asyncio.gather(*calls, return_exceptions=True)

        *answers, failed = asyncio.run(acalls())
        assert [a["double"] for a in answers] == [n * 2 for n in range(8)]
        assert isinstance(failed, RuntimeError) and "negative input" in str(failed)
        with pytest.raises(RuntimeError, match="no running event loop"):
            caller.acall(n=1)


def test_caller_from_str_answers_with_the_message() -> None:
    text = f"input: {{ memory: {{ topic: {_unique('pytest.str_caller')} }} }}"
    with Caller.from_str(text, _unique("str_caller")) as caller:
        assert caller.call(n=1) == {"n": 1}


def test_acall_answers_after_its_caller_is_gone() -> None:
    async def call_a_temporary_caller():
        config = {"input": {"memory": {"topic": _unique("pytest.tmp_caller")}}}
        return await Caller.from_config(config, _unique("tmp_caller")).acall(n=1)

    assert asyncio.run(asyncio.wait_for(call_a_temporary_caller(), 10)) == {"n": 1}



def _handled_route(name: str, concurrency: int) -> tuple:
    in_topic = _unique(f"pytest.{name}.in")
    out_topic = _unique(f"pytest.{name}.out")
    dlq_topic = _unique(f"pytest.{name}.dlq")
    config = {
        "routes": {
            name: {
                "concurrency": concurrency,
                "batch_size": 8,
                "reconnect_interval_ms": 50,
                "input": {"memory": {"topic": in_topic, "capacity": 4096}},
                "output": {
                    "memory": {"topic": out_topic, "capacity": 4096},
                    "middlewares": [
                        {"dlq": {"endpoint": {"memory": {"topic": dlq_topic, "capacity": 4096}}}}
                    ],
                },
            }
        },
        "publishers": {"pub": {"memory": {"topic": in_topic, "capacity": 4096}}},
    }
    return (
        Route.from_config(config, name),
        Publisher.from_config(config, "pub"),
        Consumer.from_config({"memory": {"topic": out_topic, "capacity": 4096}}),
        Consumer.from_config({"memory": {"topic": dlq_topic, "capacity": 4096}}),
    )


def _received(consumer: Consumer, count: int, timeout: float = 20.0) -> list:
    """The `n` of each message the consumer gets, until `count` arrived and a short wait
    brings no more."""
    received = []
    deadline = time.monotonic() + timeout
    while len(received) < count and time.monotonic() < deadline:
        batch = consumer.poll(max=count - len(received), timeout_ms=200)
        received.extend(m.json()["n"] for m in batch)
    received.extend(m.json()["n"] for m in consumer.poll(max=16, timeout_ms=300))
    consumer.commit()
    return sorted(received)


@pytest.mark.parametrize("concurrency", [1, 4])
@pytest.mark.parametrize("kind", ["sync", "async"])
def test_messages_a_handler_refuses_go_to_the_dlq_and_none_is_lost(kind: str, concurrency: int) -> None:
    def check(msg):
        if msg.json()["n"] % 5 == 0:
            raise NonRetryableError("refused")
        return msg

    async def check_async(msg):
        await asyncio.sleep(0)
        return check(msg)

    route, publisher, out, dlq = _handled_route(f"refuse_{kind}_{concurrency}", concurrency)
    route = route.with_handler(check if kind == "sync" else check_async)
    route.start()
    try:
        for n in range(100):
            publisher.send(Message(json.dumps({"n": n}).encode()))
        assert _received(out, 80) == [n for n in range(100) if n % 5 != 0]
        assert _received(dlq, 20) == [n for n in range(100) if n % 5 == 0]
    finally:
        route.stop()
        route.join()


@pytest.mark.parametrize("concurrency", [1, 4])
@pytest.mark.parametrize("kind", ["sync", "async"])
def test_a_retryable_handler_error_brings_the_message_back(kind: str, concurrency: int) -> None:
    failed_once = set()
    lock = threading.Lock()

    def check(msg):
        n = msg.json()["n"]
        with lock:
            first = n % 3 == 0 and n not in failed_once
            failed_once.add(n)
        if first:
            raise RetryableError("busy")
        return msg

    async def check_async(msg):
        await asyncio.sleep(0)
        return check(msg)

    route, publisher, out, dlq = _handled_route(f"retry_{kind}_{concurrency}", concurrency)
    route = route.with_handler(check if kind == "sync" else check_async)
    route.start()
    try:
        for n in range(60):
            publisher.send(Message(json.dumps({"n": n}).encode()))
        assert _received(out, 60) == list(range(60))
        assert _received(dlq, 0, timeout=0) == []
    finally:
        route.stop()
        route.join()
