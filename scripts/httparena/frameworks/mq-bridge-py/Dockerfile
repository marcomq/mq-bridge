# HttpArena image for the mq-bridge-py (Python) entry.
#
# "mq-bridge-py" is only this entry's name: the PyPI package is `mq-bridge`
# (imported as `mq_bridge`). Installs its prebuilt wheel and runs server.py on port
# 8080. The wheel is abi3 (cp38+) manylinux2014, so it works on this base image
# without compiling from source. requirements.txt pins every version.
FROM python:3.12-slim

RUN groupadd --system appuser \
    && useradd --system --gid appuser --create-home --home-dir /home/appuser --shell /usr/sbin/nologin appuser \
    && mkdir -p /app \
    && chown -R appuser:appuser /app
# psycopg powers /async-db and /fortunes; absent DATABASE_URL it is unused. Jinja2 renders
# the page — the fortunes profile requires a real template engine, not string
# concatenation in the handler.
COPY requirements.txt /app/requirements.txt
RUN pip install --no-cache-dir -r /app/requirements.txt
WORKDIR /app
COPY --chown=appuser:appuser server.py /app/server.py
# The fortunes template is a separate artifact, as the profile requires.
COPY --chown=appuser:appuser templates /app/templates
EXPOSE 8080
# Take CPython's cyclic GC off the request hot path: the JSON handlers allocate
# many short-lived dicts/lists per request (no reference cycles), so disabling
# the periodic collector removes its scan overhead with no leak. `count` is the
# safe alternative if a handler ever introduces cycles.
ENV MQ_BRIDGE_PY_GC_MODE=off
# Scale Python across cores with one process per core (single GIL each),
# co-binding port 8080 via SO_REUSEPORT. Unset/0 => all cores; set 1 to disable.
ENV MQB_WORKERS=0
USER appuser:appuser
CMD ["python", "server.py"]
