"""the-benchmarker/web-frameworks server for mq-bridge (Python).

Implements the suite's v2 scenario on ``0.0.0.0:3000``:

======  ========================  ===========================================
Method  Path                      Response
======  ========================  ===========================================
GET     ``/``                     200, empty body
GET     ``/user/:id``             ``{"id":"00000042"}``
POST    ``/user``                 200, empty body
GET     ``/serialization?seed=``  array of 100 ``{"seed":"abcdefgh"}``
POST    ``/deserialization``      ``{"count":100,"checksum":4950}``
POST    ``/upload``               first byte, last byte and SHA-256 of a file
======  ========================  ===========================================

A single ``http -> response`` route (no path/method filter) reaches the handler,
which dispatches on the request's ``http_method`` / ``http_path`` metadata and
extracts ``:id`` as the suffix after ``/user/``. The inline-response fast path
keeps all HTTP framing in Rust (off the GIL).

One process per CPU shares the port through ``SO_REUSEPORT``, because a process
runs Python on one core at a time.
"""

from __future__ import annotations

import os
import re
import signal
from hashlib import sha256
from urllib.parse import parse_qsl, unquote

from mq_bridge import Message, Route
from python_multipart import MultipartParser
from python_multipart.exceptions import MultipartParseError
from python_multipart.multipart import parse_options_header

LISTEN = os.environ.get("MQB_LISTEN", "0.0.0.0:3000")
USER_PREFIX = "/user/"

CONFIG = {
    "concurrency": 1,
    "batch_size": 512,
    "input": {
        "http": {
            "url": LISTEN,
            # Accept loops per process. With 1 the port is bound without SO_REUSEPORT.
            "workers": 2,
            "concurrency_limit": 65536,
            "internal_buffer_size": 16384,
            "inline_response_fast_path": True,
            "server_protocol": "http1_only",
            # The only request header the handler reads; no other becomes metadata.
            "forward_headers": ["content-type"],
        }
    },
    "output": {"response": {}},
}

JSON_TYPES = {"application/json", "text/x-json", "application/jsonrequest"}
MAX_ID = 1_000_000

is_user_id = re.compile(r"[0-9]{8}").fullmatch
is_seed = re.compile(r"[a-z]{8}").fullmatch


class HttpError(Exception):
    def __init__(self, status: int) -> None:
        self.status = status


def json_reply(data) -> Message:
    return Message.from_json(data, {"content-type": "application/json"})


def get_user(raw_id: str) -> Message:
    user_id = unquote(raw_id)
    if not is_user_id(user_id):
        raise HttpError(400)
    return json_reply({"id": user_id})


def serialization(query: str) -> Message:
    params = parse_qsl(query, keep_blank_values=True)
    if len(params) != 1 or params[0][0] != "seed" or not is_seed(params[0][1]):
        raise HttpError(400)
    seed = params[0][1]
    return json_reply([{"seed": seed} for _ in range(100)])


def valid_id(value) -> bool:
    # `type` rather than `isinstance`, because `bool` is an `int`.
    integral = type(value) is int or (type(value) is float and value.is_integer())
    return integral and 0 <= value <= MAX_ID


def deserialization(message: Message, content_type: str, query: str) -> Message:
    media_type = content_type.partition(";")[0].strip().lower()
    if media_type not in JSON_TYPES and not media_type.endswith("+json"):
        raise HttpError(415)
    if query:
        raise HttpError(400)
    try:
        ids = [item["id"] for item in message.json()["items"]]
    except (ValueError, TypeError, KeyError):
        raise HttpError(400) from None
    if len(ids) != 100 or not all(map(valid_id, ids)):
        raise HttpError(400)
    return json_reply({"count": len(ids), "checksum": int(sum(ids))})


class UploadForm:
    """Collects the uploaded files named ``file`` from a multipart body."""

    def __init__(self, boundary: bytes, body: bytes) -> None:
        self.files: list[bytes] = []
        self.complete = False
        self._name = self._value = b""
        self._disposition = b""
        self._data: list[bytes] = []
        parser = MultipartParser(
            boundary,
            {
                "on_part_begin": self._part_begin,
                "on_header_field": self._header_field,
                "on_header_value": self._header_value,
                "on_header_end": self._header_end,
                "on_part_data": self._part_data,
                "on_part_end": self._part_end,
                "on_end": self._end,
            },
        )
        parser.write(body)
        parser.finalize()

    def _part_begin(self) -> None:
        self._disposition = b""
        self._data = []

    def _header_field(self, data: bytes, start: int, end: int) -> None:
        self._name += data[start:end]

    def _header_value(self, data: bytes, start: int, end: int) -> None:
        self._value += data[start:end]

    def _header_end(self) -> None:
        if self._name.lower() == b"content-disposition":
            self._disposition = self._value
        self._name = self._value = b""

    def _part_data(self, data: bytes, start: int, end: int) -> None:
        self._data.append(data[start:end])

    def _part_end(self) -> None:
        options = parse_options_header(self._disposition)[1]
        filename = options.get(b"filename")
        # An empty filename is a file input without a selected file.
        if options.get(b"name") != b"file" or filename == b"":
            return
        if filename is None:
            raise HttpError(400)
        self.files.append(b"".join(self._data))

    def _end(self) -> None:
        self.complete = True


def upload(message: Message, content_type: str) -> Message:
    media_type, options = parse_options_header(content_type)
    if media_type != b"multipart/form-data":
        raise HttpError(415)
    boundary = options.get(b"boundary")
    if not boundary:
        raise HttpError(400)
    try:
        form = UploadForm(boundary, message.payload)
    except MultipartParseError:
        raise HttpError(400) from None
    if not form.complete or len(form.files) != 1:
        raise HttpError(400)
    data = form.files[0]
    return json_reply(
        {
            "first_byte": data[0] if data else None,
            "last_byte": data[-1] if data else None,
            "checksum": sha256(data).hexdigest(),
        }
    )


def dispatch(message: Message) -> Message:
    metadata = message.metadata
    method = metadata.get("http_method", "")
    path = metadata.get("http_path", "")

    if method == "GET":
        if path == "/":
            return Message(b"")
        if path.startswith(USER_PREFIX):
            return get_user(path[len(USER_PREFIX) :])
        if path == "/serialization":
            return serialization(metadata.get("http_query", ""))
    elif method == "POST":
        if path == "/user":
            return Message(b"")
        content_type = metadata.get("content-type", "")
        if path == "/deserialization":
            return deserialization(message, content_type, metadata.get("http_query", ""))
        if path == "/upload":
            return upload(message, content_type)
    raise HttpError(404)


def handle(message: Message) -> Message:
    try:
        return dispatch(message)
    except HttpError as error:
        return Message(b"", {"http_status_code": str(error.status)})


def serve() -> None:
    Route.from_config(CONFIG, "the-benchmarker").with_handler(handle).run()


def cpu_count() -> int:
    # The CPUs this container may run on; `os.cpu_count()` reports the host's.
    if hasattr(os, "sched_getaffinity"):
        return len(os.sched_getaffinity(0))
    return os.cpu_count() or 1


def main() -> None:
    # Fork before mq-bridge starts its runtime: threads don't survive a fork.
    children: list[int] = []
    for _ in range(int(os.environ.get("MQB_WORKERS", "0")) or cpu_count()):
        pid = os.fork()
        if pid == 0:
            serve()
            os._exit(0)
        children.append(pid)

    def stop(_signum=None, _frame=None) -> None:
        for pid in children:
            try:
                os.kill(pid, signal.SIGTERM)
            except ProcessLookupError:
                pass
        raise SystemExit(0)

    signal.signal(signal.SIGTERM, stop)
    signal.signal(signal.SIGINT, stop)
    # If one worker dies, stop the rest too instead of serving with fewer.
    os.wait()
    stop()


if __name__ == "__main__":
    main()
