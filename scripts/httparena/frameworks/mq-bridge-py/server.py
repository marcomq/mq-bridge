"""HttpArena entry "mq-bridge-py": the mq-bridge Python bindings (PyPI package
``mq-bridge``, imported as ``mq_bridge``).

One catch-all ``http -> response`` route per listener, dispatching on the
request's ``http_method`` / ``http_path`` / ``http_query`` metadata. ``/echo``
is its own route on the same listener and never reaches Python; ``/spec/headers``
is its own route because it needs every request header. mq-bridge
keeps all HTTP framing in Rust (hyper-util's auto connection builder negotiates
HTTP/1.1 and h2 prior knowledge on the plaintext port) and the inline-response
fast path keeps the reply on the Rust side, so the Python handler runs only the
per-request dispatch.

===============================  ==========================  =====================
Endpoint                         Reply                       Profiles
===============================  ==========================  =====================
``GET  /baseline11?a=&b=``       ``a+b``                     baseline
``POST /baseline11?a=&b=``+body  ``a+b+body``                baseline
``GET  /baseline2?a=&b=``        ``a+b``                     baseline-h2, -h2c
``GET  /json/{count}?m=``        processed dataset           json-comp, json-tls,
                                                             json-h2c
``POST /json?k=`` + JSON         arrays reordered by ``k``   json
``POST /echo`` + body            the body, unchanged         8gbit
``GET  /delay/{ms}``             ``{ms}`` after waiting      async
``GET  /async-db?min=&max=``     ``items`` rows              async-db
``GET  /fortunes``               rendered HTML table         fortunes
``/spec``, ``/spec/headers``     compliance contract         spec h1, h2
``GET  /static/{file}``          ``mq_bridge.StaticFiles``     static-tls, static-h2
===============================  ==========================  =====================

Listeners: 8080 HTTP/1.1 + h2c (auto), 8082 h2c-only, 8443 h2-over-TLS, 8081
HTTP/1.1-over-TLS. The TLS ports bind only when certs are mounted.

Harness inputs: ``DATASET_PATH``, ``STATIC_DIR``, ``DATABASE_URL``,
``DATABASE_MAX_CONN``. A missing database is non-fatal — the
DB-backed endpoints degrade rather than blocking the cleartext profiles.

``json-comp`` is served by mq-bridge's own response compression
(``compression_enabled``): bodies over the threshold are encoded per request
from the client's ``Accept-Encoding``, identity otherwise.
"""

from __future__ import annotations

import asyncio
import json as _json
import os
import signal
import threading
from pathlib import Path
from urllib.parse import parse_qs

from jinja2 import Environment, FileSystemLoader, select_autoescape
from mq_bridge import Message, Route, StaticFiles
from psycopg_pool import AsyncConnectionPool

LISTEN = os.environ.get("MQB_LISTEN", "0.0.0.0:8080")
H2C_LISTEN = os.environ.get("MQB_H2C_LISTEN", "0.0.0.0:8082")
TLS_LISTEN = os.environ.get("MQB_TLS_LISTEN", "0.0.0.0:8443")
H1TLS_LISTEN = os.environ.get("MQB_H1TLS_LISTEN", "0.0.0.0:8081")
TLS_CERT = os.environ.get("TLS_CERT", "/certs/server.crt")
TLS_KEY = os.environ.get("TLS_KEY", "/certs/server.key")
DATASET_PATH = os.environ.get("DATASET_PATH", "/data/dataset.json")
STATIC_DIR = Path(os.environ.get("STATIC_DIR", "/data/static")).resolve()
TEMPLATE_DIR = Path(os.environ.get("TEMPLATE_DIR", Path(__file__).parent / "templates"))

SERVER = "mq-bridge-py"
JSON_META = {"content-type": "application/json"}
TEXT_META = {"content-type": "text/plain; charset=utf-8"}
HTML_META = {"content-type": "text/html; charset=utf-8"}


def _status(code: int, reason: bytes) -> tuple[bytes, dict]:
    return reason, dict(TEXT_META, http_status_code=str(code))


NOT_FOUND = _status(404, b"Not Found")
BAD_REQUEST = _status(400, b"Bad Request")
SERVER_ERROR = _status(500, b"Internal Server Error")
UNAVAILABLE = _status(503, b"Service Unavailable")


# ---------- route configuration ----------

def _tls_available() -> bool:
    return Path(TLS_CERT).is_file() and Path(TLS_KEY).is_file()


def _http_route(listen: str, **extra) -> dict:
    http = {
        "url": listen,
        "workers": 2,  # accept loops in each process
        "concurrency_limit": 65536,
        "internal_buffer_size": 16384,
        "inline_response_fast_path": True,
        "compression_enabled": True,
        "compression_threshold_bytes": 256,
        # The only request header a handler reads (/static).
        "forward_headers": ["accept-encoding"],
        "custom_headers": {"Server": SERVER},
        **extra,
    }
    return {
        "concurrency": 1,
        "batch_size": 1024,
        "input": {"http": http},
        # A handler's reply always carries a `correlation_id`; the profiles have no use for it.
        "output": {
            "response": {},
            "middlewares": [{"metadata": {"remove": ["correlation_id"]}}],
        },
    }


def _echo_route(body: dict) -> dict:
    """`/echo` on the listener of `body`, answered in Rust without a handler.
    A route with a path wins over the catch-all."""
    http = body["input"]["http"]
    return {
        "input": {"http": dict(http, path="/echo", method="POST")},
        "output": {"response": {}},
    }


def _spec_headers_route(body: dict) -> dict:
    """`/spec/headers` on the listener of `body`, forwarding every request header."""
    http = {k: v for k, v in body["input"]["http"].items() if k != "forward_headers"}
    return dict(body, input={"http": dict(http, path="/spec/headers")})


def _routes() -> dict[str, dict]:
    """Route bodies by name."""
    routes = {
        "httparena": _http_route(LISTEN),
        # h2c prior knowledge only (baseline-h2c / json-h2c): the port has to
        # refuse HTTP/1.1, a dual-serving one fails the h2c-only anti-cheat.
        "httparena-h2c": _http_route(H2C_LISTEN, server_protocol="http2_only"),
    }
    # TLS listeners only when the harness has mounted certs, so a local
    # plaintext-only run still works.
    if _tls_available():
        tls = {"required": True, "cert_file": TLS_CERT, "key_file": TLS_KEY}
        # 8443: ALPN `h2` (baseline-h2 / static-h2).
        routes["httparena-tls"] = _http_route(TLS_LISTEN, tls=tls)
        # 8081: ALPN `http/1.1` only (json-tls / static-tls), so wrk does not
        # negotiate h2.
        routes["httparena-h1-tls"] = _http_route(
            H1TLS_LISTEN, tls=tls, server_protocol="http1_only"
        )
    return routes


# ---------- static ----------
#
# The profile allows serving files from memory only out of the framework's own
# static handler: `StaticFiles` is mq-bridge's, and it compares a cached file with
# the disk at most once per second. With gzip accepted it sends an existing `.gz`
# beside the original, a file read rather than compression.

STATIC_FILES = StaticFiles(STATIC_DIR)


def _accepts_gzip(message: Message) -> bool:
    header = message.metadata.get("accept-encoding", "").lower()
    for directive in header.split(","):
        token, _, params = directive.strip().partition(";")
        if token != "gzip":
            continue
        # Honour an explicit q-value: q=0 means "not acceptable".
        for param in params.split(";"):
            key, _, value = param.strip().partition("=")
            if key == "q":
                try:
                    return float(value) > 0
                except ValueError:
                    return False
        return True
    return False


# ---------- dataset (json profile) ----------

def _load_dataset() -> list[dict]:
    try:
        with open(DATASET_PATH, "rb") as f:
            data = _json.load(f)
        return data if isinstance(data, list) else []
    except (OSError, ValueError):
        return []


DATASET = _load_dataset()


def _query_int(qs: dict[str, list[str]], key: str, default: int) -> int:
    try:
        return int(qs[key][0])
    except (KeyError, IndexError, ValueError):
        return default


def _dumps(obj) -> bytes:
    return _json.dumps(obj, separators=(",", ":")).encode()


def _reject_constant(name: str):
    raise ValueError(name)


def _reorder(value, k: int) -> None:
    if type(value) is list:
        value.reverse()
        n = len(value)
        if n > 1 and k % n:
            r = k % n
            value[:] = value[-r:] + value[:-r]
        for item in value:
            _reorder(item, k)
    elif type(value) is dict:
        for item in value.values():
            _reorder(item, k)


def _json_round_trip(message: Message, qs: dict[str, list[str]]) -> tuple[bytes, dict]:
    """Every array, at every depth, reversed and then rotated right by `k`. Strict JSON
    only: `NaN`/`Infinity` are refused on the way in, and on the way out."""
    try:
        doc = _json.loads(
            bytes(message.payload).decode(), parse_constant=_reject_constant
        )
        _reorder(doc, max(0, _query_int(qs, "k", 0)))
        body = _json.dumps(
            doc, ensure_ascii=False, allow_nan=False, separators=(",", ":")
        )
        return body.encode(), JSON_META
    except (ValueError, RecursionError):
        return BAD_REQUEST


def _build_json(qs: dict[str, list[str]], count: int) -> tuple[bytes, dict]:
    """Serialized fresh per request — no response caching. mq-bridge compresses
    it per request when the client advertises an encoding, so `json` and
    `json-comp` both measure real serialization and compression work."""
    m = _query_int(qs, "m", 1)
    count = max(0, min(count, len(DATASET)))
    items = [
        {
            "id": d["id"],
            "name": d["name"],
            "category": d["category"],
            "price": d["price"],
            "quantity": d["quantity"],
            "active": d["active"],
            "tags": d["tags"],
            "rating": {"score": d["rating"]["score"], "count": d["rating"]["count"]},
            "total": d["price"] * d["quantity"] * m,
        }
        for d in DATASET[:count]
    ]
    return _dumps({"items": items, "count": count}), JSON_META


# ---------- database ----------

_POOL = None


def _init_pool():
    url = os.environ.get("DATABASE_URL")
    if not url:
        return None
    # One pool per process, so they share the budget; a few connections are the superuser's.
    budget = int(os.environ.get("DATABASE_MAX_CONN", "256")) - 8
    max_conn = max(1, budget // _worker_count())
    return AsyncConnectionPool(url, min_size=1, max_size=max_conn, open=False)


async def _fetch(sql: str, params: tuple = ()) -> list[tuple]:
    # Opened here, as the pool belongs to the handlers' event loop; a no-op once open.
    await _POOL.open()
    async with _POOL.connection() as conn:
        return await (await conn.execute(sql, params)).fetchall()


_DB_ITEM_SQL = (
    "SELECT id, name, category, price, quantity, active, tags,"
    " rating_score, rating_count FROM items WHERE price BETWEEN %s AND %s LIMIT %s"
)


async def _async_db(qs: dict[str, list[str]]) -> tuple[bytes, dict]:
    params = (
        _query_int(qs, "min", 10),
        _query_int(qs, "max", 50),
        max(1, min(_query_int(qs, "limit", 50), 50)),
    )
    # The profile wants an empty list without a database; a failing one is a 500 from `_reply`.
    rows = await _fetch(_DB_ITEM_SQL, params) if _POOL else []
    items = [
        {
            "id": r[0],
            "name": r[1],
            "category": r[2],
            "price": r[3],
            "quantity": r[4],
            "active": r[5],
            "tags": r[6],
            "rating": {"score": r[7], "count": r[8]},
        }
        for r in rows
    ]
    return _dumps({"count": len(items), "items": items}), JSON_META


# ---------- fortunes ----------

RUNTIME_FORTUNE = (0, "Additional fortune added at request time.")


# Loaded before the fork, so the processes share it copy-on-write.
FORTUNES_TEMPLATE = Environment(
    loader=FileSystemLoader(TEMPLATE_DIR), autoescape=select_autoescape(["html"])
).get_template("fortunes.html")


async def _fortunes() -> tuple[bytes, dict]:
    """Query, append the runtime row in memory, sort by ordinal byte order
    (never locale-aware — that reorders per runtime), then render per request."""
    rows = await _fetch("SELECT id, message FROM fortune")
    rows.append(RUNTIME_FORTUNE)
    # Python compares str by code point, which is the same ordering as UTF-8
    # byte order, so this is the ordinal sort the profile asks for.
    rows.sort(key=lambda r: r[1])
    return FORTUNES_TEMPLATE.render(fortunes=rows).encode(), HTML_META


# ---------- async delay ----------

async def _delay(raw: str) -> tuple[bytes, dict]:
    try:
        ms = int(raw)
    except ValueError:
        return NOT_FOUND
    if ms > 0:
        await asyncio.sleep(ms / 1000.0)
    return str(ms).encode(), TEXT_META


# ---------- compliance (/spec) ----------

SPEC_OK = (b"spec ok", TEXT_META)
SPEC_ALLOW = "GET, HEAD, POST, OPTIONS"
SPEC_OPTIONS = (b"", dict(TEXT_META, Allow=SPEC_ALLOW))
OCTET_META = {"content-type": "application/octet-stream"}
_KNOWN_METHODS = {"PUT", "DELETE", "PATCH", "TRACE", "CONNECT"}
_SENSITIVE_PREFIX = "mqb.src.http_"


def _spec_other(method: str) -> tuple[bytes, dict]:
    if method in _KNOWN_METHODS:
        body, meta = _status(405, b"Method Not Allowed")
        return body, dict(meta, Allow=SPEC_ALLOW)
    return _status(501, b"Not Implemented")


def _spec_headers(message: Message, qs: dict[str, list[str]]) -> tuple[bytes, dict]:
    """The request headers, one `Name: Value` per line, without the request line."""
    lines = []
    for key, value in message.metadata.items():
        if key.startswith(_SENSITIVE_PREFIX):
            key = key[len(_SENSITIVE_PREFIX):]
        elif key.startswith(("http_", "tls_", "mqb.")):
            continue
        lines.append(f"{key}: {value}\n")
    return "".join(lines).encode(), TEXT_META


# ---------- dispatch ----------

def _baseline(message: Message, qs: dict[str, list[str]]) -> tuple[bytes, dict]:
    return str(_query_int(qs, "a", 0) + _query_int(qs, "b", 0)).encode(), TEXT_META


def _baseline_post(message: Message, qs: dict[str, list[str]]) -> tuple[bytes, dict]:
    total = _query_int(qs, "a", 0) + _query_int(qs, "b", 0)
    try:
        total += int(bytes(message.payload).decode().strip())
    except (ValueError, UnicodeDecodeError):
        pass
    return str(total).encode(), TEXT_META


# Exact (method, path) matches. Every handler takes (message, query) and returns
# (body, metadata), a finished `Message`, or a coroutine of (body, metadata).
EXACT_ROUTES = {
    ("GET", "/baseline11"): _baseline,
    ("GET", "/baseline2"): _baseline,
    ("POST", "/baseline11"): _baseline_post,
    ("GET", "/fortunes"): lambda m, qs: _fortunes(),
    ("GET", "/async-db"): lambda m, qs: _async_db(qs),
    ("POST", "/json"): _json_round_trip,
    ("GET", "/spec"): lambda m, qs: SPEC_OK,
    ("HEAD", "/spec"): lambda m, qs: SPEC_OK,
    ("POST", "/spec"): lambda m, qs: (bytes(m.payload), OCTET_META),
    ("OPTIONS", "/spec"): lambda m, qs: SPEC_OPTIONS,
    ("GET", "/spec/headers"): _spec_headers,
    ("POST", "/spec/headers"): _spec_headers,
}

# Prefix matches, checked only when no exact route matched. The prefixes are
# disjoint, so order carries no meaning; the tail is passed to the handler.
PREFIX_ROUTES = (
    ("GET", "/json/", lambda m, qs, t: _build_json(qs, _int_or(t, 0))),
    ("GET", "/static/", lambda m, qs, t: STATIC_FILES.serve(t, _accepts_gzip(m))),
    ("GET", "/delay/", lambda m, qs, t: _delay(t)),
)


def _int_or(text: str, default: int) -> int:
    try:
        return int(text)
    except ValueError:
        return default


async def _reply(result) -> Message:
    """Finishes the routes that wait; mq-bridge runs it on its asyncio loop."""
    try:
        return Message(*await result)
    except Exception:  # noqa: BLE001 - without a database only its routes fail
        return Message(*(SERVER_ERROR if _POOL else UNAVAILABLE))


def handle(message: Message):
    meta = message.metadata
    method = meta.get("http_method", "")
    path = meta.get("http_path", "")
    qs = parse_qs(meta.get("http_query", ""))

    route = EXACT_ROUTES.get((method, path))
    if route is not None:
        result = route(message, qs)
    else:
        for verb, prefix, fn in PREFIX_ROUTES:
            if method == verb and path.startswith(prefix):
                result = fn(message, qs, path[len(prefix):])
                break
        else:
            result = _spec_other(method) if path == "/spec" else NOT_FOUND

    if type(result) is tuple:
        return Message(*result)
    return result if type(result) is Message else _reply(result)


# ---------- process model ----------

def _run_secondary_listener(route: Route) -> None:
    try:
        route.run()
    finally:
        os.kill(os.getpid(), signal.SIGTERM)


def _run_worker() -> None:
    global _POOL
    _POOL = _init_pool()
    routes = []
    for name, body in _routes().items():
        routes.append(Route.from_config(body, name).with_handler(handle))
        routes.append(
            Route.from_config(
                _spec_headers_route(body), f"{name}-spec-headers"
            ).with_handler(handle)
        )
        routes.append(Route.from_config(_echo_route(body), f"{name}-echo"))
    # Keep every port fail-fast: if any secondary listener exits, signal this
    # worker so the parent supervisor restarts a clean set instead of leaving a
    # partially serving process behind.
    for route in routes[1:]:
        threading.Thread(
            target=_run_secondary_listener,
            args=(route,),
            daemon=False,
        ).start()
    routes[0].run()


def _worker_count() -> int:
    """`MQB_WORKERS`, or one process per CPU this container may run on: each has one GIL."""
    workers = int(os.environ.get("MQB_WORKERS", "0"))
    return workers if workers > 0 else len(os.sched_getaffinity(0))


def main() -> None:
    """Supervises one serving process per core; SO_REUSEPORT spreads the connections.
    Forks before the pool and the Rust runtime exist, as neither survives a fork."""
    children = []
    for _ in range(_worker_count()):
        pid = os.fork()
        if pid == 0:
            _run_worker()
            os._exit(1)
        children.append(pid)

    def shutdown(*_):
        for child in children:
            try:
                os.kill(child, signal.SIGTERM)
            except ProcessLookupError:
                pass
        raise SystemExit

    signal.signal(signal.SIGTERM, shutdown)
    signal.signal(signal.SIGINT, shutdown)
    # A dead worker takes the group down, for a clean restart instead of a degraded one.
    os.wait()
    shutdown()


if __name__ == "__main__":
    main()
