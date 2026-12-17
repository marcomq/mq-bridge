"""The asyncio loop that runs ``async def`` route handlers.

One loop per process on a daemon thread, so handlers of every route can share
loop-bound objects such as a connection pool. Used by the native extension.
"""

import asyncio
import logging
import os
import threading
from typing import Any, Awaitable, Optional

_lock = threading.Lock()
_loop: Optional[asyncio.AbstractEventLoop] = None


def get_loop() -> asyncio.AbstractEventLoop:
    """Return the running handler loop, starting it on first use."""
    global _loop
    with _lock:
        if _loop is None:
            loop = asyncio.new_event_loop()
            threading.Thread(
                target=_run, args=(loop,), name="mq-bridge-py-async", daemon=True
            ).start()
            _loop = loop
        return _loop


async def await_result(awaitable: Awaitable[Any]) -> Any:
    """Wrap a future or other awaitable, as a task can only run a coroutine."""
    return await awaitable


def _run(loop: asyncio.AbstractEventLoop) -> None:
    asyncio.set_event_loop(loop)
    while not loop.is_closed():
        try:
            loop.run_forever()
        except BaseException:
            # `SystemExit` in one handler must not strand the calls of the others.
            logging.getLogger("mq_bridge").exception("async handler interrupted its event loop")


def _reset_after_fork() -> None:
    """The loop's thread does not exist in a forked child, so it starts its own."""
    global _lock, _loop
    _lock = threading.Lock()
    _loop = None


if hasattr(os, "register_at_fork"):
    os.register_at_fork(after_in_child=_reset_after_fork)
