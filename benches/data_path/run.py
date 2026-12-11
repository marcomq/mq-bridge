#!/usr/bin/env python3
"""Runs the data-path cases with `mqb --drain`, one process per run; appends each run to a CSV file.

    run.py data                      generate the inputs once (fixed seed)
    run.py time  --part files        one warm-up and 5 timed rounds, in shuffled order
    run.py fixed --part files        the same cases with 16 rows: what starting and ending costs
    run.py summary                   Markdown tables of everything in the results folder

The time is the whole process, start included. Parts: files, parquet, sqlite, null, postgres, lookup. `--scale 0.05 --rounds 1 --no-warmup` is
a trial. `--bin label=path/to/mqb` (repeatable) compares versions within the same rounds.
"""
import argparse
import collections
import csv
import functools
import hashlib
import itertools
import json
import os
import random
import re
import shutil
import sqlite3
import statistics
import subprocess
import sys
import threading
import time
from datetime import datetime, timedelta, timezone
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
WORK = HERE / ".work"
RESULTS = HERE / "results" / os.environ.get("RESULTS", "current")
DEFAULT_BIN = f"1.7.0={WORK / 'mqb-1.7.0/mqb'}"
COMPOSE = ["docker", "compose", "-p", "data-path-bench", "-f", str(ROOT / "benches/lookup/docker-compose.yml")]
PG_URL = "postgres://bench:bench@127.0.0.1:55432/bench"  # local container, see the compose file
NARROW, WIDE = 1_000_000, 200_000
FIELDS = ["mode", "bin", "case", "part", "batch", "concurrency", "rows", "round", "seconds", "user_s",
          "sys_s", "max_rss", "rows_out", "checksum", "error"]

sys.path.insert(0, str(ROOT / "apps/mq-bridge-app/benches/etl"))

# --- Data -------------------------------------------------------------------------------------

NARROW_COLUMNS = ["id", "first_name", "country", "amount", "created_at", "active", "attributes"]
# (name, kind, nullable); kind is int, float, decimal, bool, time or text
WIDE_COLUMNS = [("id", "int", False)] + [
    (f"{prefix}{n}", kind, n % 2 == 0)
    for prefix, kind, count in [("i", "int", 7), ("f", "float", 6), ("d", "decimal", 4),
                                ("b", "bool", 3), ("ts", "time", 3), ("s", "text", 6)]
    for n in range(1, count + 1)
]


def wide_rows(rows, seed=42):
    """Typed Python values; about 5 % of the nullable cells are None."""
    rng = random.Random(seed)
    base = datetime(2020, 1, 1, tzinfo=timezone.utc)
    make = {
        "int": lambda: rng.randrange(-10**9, 10**9),
        "float": lambda: rng.uniform(-1e6, 1e6),
        "decimal": lambda: f"{rng.randrange(10**9)}.{rng.randrange(100):02}",
        "bool": lambda: rng.random() < 0.5,
        "time": lambda: (base + timedelta(seconds=rng.randrange(10**8))).isoformat().replace("+00:00", "Z"),
        "text": lambda: "".join(rng.choices("abcdefghijklmnop", k=rng.randint(4, 16))),
    }
    for i in range(1, rows + 1):
        yield [i] + [None if nullable and rng.random() < 0.05 else make[kind]()
                     for _, kind, nullable in WIDE_COLUMNS[1:]]


def as_text(value):
    if value is None:
        return ""
    return str(value).lower() if isinstance(value, bool) else str(value)


def write_shape(shape, names, rows):
    """`rows` yields (text cells, typed values); writes CSV, all-text JSONL and typed JSONL."""
    dump = functools.partial(json.dumps, separators=(",", ":"))
    with open(WORK / f"{shape}.csv", "w", newline="") as f_csv, \
         open(WORK / f"{shape}_text.jsonl", "w") as f_text, open(WORK / f"{shape}.jsonl", "w") as f_typed:
        out = csv.writer(f_csv, lineterminator="\n")
        out.writerow(names)
        for text, typed in rows:
            out.writerow(text)
            f_text.write(dump(dict(zip(names, text))) + "\n")
            f_typed.write(dump(dict(zip(names, typed))) + "\n")


def generate():
    from gen_bench_data import gen_rows
    WORK.mkdir(exist_ok=True)

    def narrow():
        for row in gen_rows(NARROW, 42):
            yield [str(cell) for cell in row], row[:5] + [row[5] == "true", json.loads(row[6])]

    write_shape("narrow", NARROW_COLUMNS, narrow())
    write_shape("wide", [name for name, _, _ in WIDE_COLUMNS],
                (([as_text(v) for v in row], row) for row in wide_rows(WIDE)))
    rng = random.Random(42)
    with open(WORK / "keys.jsonl", "w") as f:
        f.writelines(f'{{"path":"/u/{rng.randrange(1_000_000):06d}","event":"view"}}\n' for _ in range(NARROW))


def prefix(name, rows):
    """The first `rows` rows of a generated file."""
    source = WORK / name
    if rows >= (WIDE if name.startswith("wide") else NARROW):
        return source
    path = WORK / f"first_{rows}_{name}"
    if not path.exists():
        with open(source, "rb") as src, open(path, "wb") as dst:
            dst.writelines(itertools.islice(src, rows + name.endswith(".csv")))
    return path


def fresh(name):
    path = WORK / name
    if path.is_dir():
        shutil.rmtree(path)
    for stale in WORK.glob(f"{name}*"):
        stale.unlink()
    return path


# --- Tables -----------------------------------------------------------------------------------

SQLITE = {"int": "INTEGER", "float": "REAL", "decimal": "TEXT", "bool": "BOOLEAN", "time": "TEXT", "text": "TEXT"}
POSTGRES = {"int": "bigint", "float": "double precision", "decimal": "numeric(12,2)", "bool": "boolean",
            "time": "timestamptz", "text": "text", "json": "jsonb"}
NARROW_KINDS = ["int", "text", "text", "float", "time", "bool", "json"]


def ddl(table, shape, types):
    columns = ([(n, k) for n, k, _ in WIDE_COLUMNS] if shape == "wide" else zip(NARROW_COLUMNS, NARROW_KINDS))
    body = ", ".join(f"{n} {types.get(k, 'TEXT')}{' PRIMARY KEY' if n == 'id' else ''}" for n, k in columns)
    return f"CREATE TABLE {table} ({body})"


def mixed_value(i):
    """A column declared INTEGER that holds every SQLite storage class except BLOB."""
    return [i, i + 0.5, f"text {i}", None, str(i)][i % 5]


def sqlite_db(shape, rows):
    path = WORK / f"source_{shape}_{rows}.db"
    if path.exists():
        return path
    building = fresh(f"building_{shape}.db")
    db = sqlite3.connect(building)
    if shape == "mixed":
        db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, a INTEGER, b INTEGER, c TEXT)")
        db.executemany("INSERT INTO t VALUES (?, ?, ?, ?)",
                       ((i, mixed_value(i), mixed_value(i + 1), f"row {i}") for i in range(1, rows + 1)))
    else:
        db.execute(ddl("t", shape, SQLITE))
        width = len(WIDE_COLUMNS if shape == "wide" else NARROW_COLUMNS)
        with open(prefix(f"{shape}.jsonl", rows)) as f:
            db.executemany(f"INSERT INTO t VALUES ({','.join('?' * width)})",
                           ([json.dumps(v) if isinstance(v, dict) else v for v in json.loads(line).values()]
                            for line in f))
    db.commit()
    db.close()
    return building.rename(path)


def psql(sql, stdin=None):
    done = subprocess.run([*COMPOSE, "exec", "-T", "pg", "psql", "-U", "bench", "-qAt", "-v", "ON_ERROR_STOP=1",
                           "-c", sql], stdin=stdin, capture_output=True, text=True, check=False)
    if done.returncode:
        raise RuntimeError(done.stderr.strip())
    return done.stdout.strip()


def pg_table(shape, rows):
    table = f"source_{shape}_{rows}"
    if psql(f"SELECT to_regclass('{table}') IS NULL") == "t":
        psql(ddl(table, shape, POSTGRES))
        try:
            with open(prefix(f"{shape}.csv", rows)) as f:
                psql(f"COPY {table} FROM STDIN (FORMAT csv, HEADER)", stdin=f)
        except BaseException:
            psql(f"DROP TABLE {table}")  # or the next run would use the empty table
            raise
        psql(f"VACUUM ANALYZE {table}")
    return table


# --- Endpoints --------------------------------------------------------------------------------

def file(path, fmt="raw", **extra):
    return {"file": {"path": str(path), "format": fmt, **extra}}


def parquet(path):
    # Without fsync, so the disk and the one-second publish interval stay out of the numbers.
    return {"object_store": {"url": f"file://{path}", "format": "parquet", "fsync": "off"}}


def sql(url, table, **extra):
    return {"sqlx": {"url": url, "table": table, **extra}}


def with_steps(endpoint, *steps):
    return {"middlewares": list(steps), **endpoint}


def schema_step(shape, jsonb=False):
    """`jsonb`: the source already delivers `attributes` as an object."""
    if shape == "narrow":
        attributes = {"type": "object"} if jsonb else {"type": "string", "contentMediaType": "application/json"}
        types = {"id": {"type": "integer"}, "amount": {"type": "number"}, "active": {"type": "boolean"},
                 "attributes": attributes}
        return {"transform": {"schema": {"type": "object", "properties": types}}}
    json_type = {"int": "integer", "float": "number", "bool": "boolean"}
    types = {name: {"type": json_type.get(kind, "string"), "nullable": nullable}
             for name, kind, nullable in WIDE_COLUMNS}
    return {"transform": {"coerce_empty_as_null": True, "schema": {"type": "object", "properties": types}}}


def prototype_step(shape):
    """Rename, cast and default: the work the step 3 prototype will do."""
    if shape == "narrow":
        mapping = {"user_id": "$.id", "name": "$.first_name", "amount": "$.amount",
                   "region": {"path": "$.region", "default": "eu"}}
        types = {"user_id": {"type": "integer"}, "amount": {"type": "number"}}
    else:
        mapping = {"user_id": "$.id", "name": "$.s1", "amount": "$.f1", "count": "$.i1",
                   "region": {"path": "$.region", "default": "eu"}}
        types = {"user_id": {"type": "integer"}, "amount": {"type": "number"}, "count": {"type": "integer"}}
    return {"transform": {"mapping": mapping, "schema": {"type": "object", "properties": types}}}


def with_bad_row(shape, rows):
    """A copy of the CSV file whose middle row has an id that isn't a number."""
    path = WORK / f"bad_{rows}_{shape}.csv"
    if not path.exists():
        with open(prefix(f"{shape}.csv", rows), "rb") as src, open(path, "wb") as dst:
            for n, line in enumerate(src):
                dst.write(b"x" + line if n == rows // 2 + 1 else line)
    return path


# --- Cases ------------------------------------------------------------------------------------
# Each builder takes (shape, rows) and returns (input, output, check). `check` returns
# (rows, checksum) of what the run wrote, or None if there is nothing to read back.

def check_file(path, header=0):
    def check(_full):
        digest, lines = hashlib.sha256(), 0
        with open(path, "rb") as f:
            while chunk := f.read(1 << 20):
                digest.update(chunk)
                lines += chunk.count(b"\n")
        return lines - header, digest.hexdigest()[:16]
    return check


def check_parquet(path, binary):
    def check(_full):
        back = fresh("parquet_back.jsonl")
        execute(binary, {"input": parquet(path), "output": file(back), "batch_size": 1024}, 120)
        result = check_file(back)(True)
        back.unlink()
        return result
    return check


def check_sqlite(path):
    def check(full):
        with sqlite3.connect(path) as db:
            rows = db.execute("SELECT count(*) FROM t").fetchone()[0]
            digest = hashlib.sha256()
            if full:
                for row in db.execute("SELECT * FROM t ORDER BY id"):
                    digest.update(repr(row).encode())
        db.close()
        return rows, digest.hexdigest()[:16] if full else ""
    return check


def check_postgres(full):
    rows = int(psql("SELECT count(*) FROM sink"))
    return rows, psql("SELECT sum(hashtextextended(sink::text, 0)) FROM sink") if full else ""


def to_jsonl(source, *steps):
    out = fresh("out.jsonl")
    return source, with_steps(file(out), *steps), check_file(out)


def to_parquet(source, binary, *steps):
    out = fresh("out_parquet")
    out.mkdir()
    return source, with_steps(parquet(out), *steps), check_parquet(out, binary)


def parquet_source(shape, rows, binary):
    path = WORK / f"parquet_{shape}_{rows}"
    if not path.exists():
        building = fresh("building_parquet")
        building.mkdir()
        execute(binary, {"input": file(prefix(f"{shape}.jsonl", rows)), "output": parquet(building),
                         "batch_size": 1024}, 120)
        building.rename(path)
    return parquet(path)


def sqlite_source(shape, rows):
    return sql(f"sqlite://{sqlite_db(shape, rows)}", "t", cursor_column="id")


def pg_source(shape, rows):
    return sql(PG_URL, pg_table(shape, rows), cursor_column="id")


def bad_row_to_dlq(shape, rows, _):
    out, dlq = fresh("out.jsonl"), fresh("dlq.jsonl")
    sink = with_steps(file(out), prototype_step(shape), {"dlq": {"endpoint": file(dlq)}})

    def check(full):
        if not dlq.exists() or check_file(dlq)(full)[0] != 1:
            raise RuntimeError("expected exactly one row in the DLQ")
        return check_file(out)(full)
    return file(with_bad_row(shape, rows), "csv"), sink, check


def csv_to_csv(shape, rows, _):
    out = fresh("out.csv")
    return file(prefix(f"{shape}.csv", rows), "csv"), file(out, "csv"), check_file(out, header=1)


def to_sqlite(shape, rows, _):
    out = fresh("out.db")
    with sqlite3.connect(out) as db:
        db.execute(ddl("t", shape, SQLITE))
    db.close()
    return file(prefix(f"{shape}.jsonl", rows)), sql(f"sqlite://{out}", "t", columns="auto"), check_sqlite(out)


def to_postgres(shape, rows, _):
    psql(f"DROP TABLE IF EXISTS sink; {ddl('sink', shape, POSTGRES)}")
    return file(prefix(f"{shape}.jsonl", rows)), sql(PG_URL, "sink", columns="auto"), check_postgres


def csv_to_postgres_copy(shape, rows, _):
    psql(f"DROP TABLE IF EXISTS sink; {ddl('sink', shape, POSTGRES)}")
    sink = with_steps(sql(PG_URL, "sink", columns="auto", bulk_copy=True), schema_step(shape))
    return file(prefix(f"{shape}.csv", rows), "csv"), sink, check_postgres


def lookup(where):
    def build(_, rows, __):
        source = sql(PG_URL, "users", max_connections=16,
                     lookup_query=f"SELECT path, id, name, tier FROM users WHERE path {where}")
        return to_jsonl(file(prefix("keys.jsonl", rows)), {"lookup": {"from": source, "into": "user"}})
    return build


def to_null(*steps, **extra):
    """Nothing is written, so there is no row count to check; mqb's exit code has to do."""
    def build(shape, rows, _):
        return with_steps(file(prefix(f"{shape}_text.jsonl", rows), **extra), *steps), {"null": None}, None
    return build


READERS = [{"transform": {"schema": {"type": "object", "properties": {"id": {"type": "integer"}}}}},
           {"filter": "country != 'XX' and amount >= 0"}, {"id": "${payload:first_name}"}]

FILES = {1: 100_000, 128: NARROW, 1024: NARROW}
PARQUET = {1: 500, 128: 100_000, 1024: NARROW}
SQL_READ = {1: 20_000, 128: 500_000, 1024: NARROW}
SQL_WRITE = {1: 2_000, 128: 100_000, 1024: 300_000}

Case = collections.namedtuple("Case", "name part shape build batch rows concurrency lost")


def cases(batches=None, concurrencies=None):
    """`batches` and `concurrencies` replace each case's own, for runs outside the standard set."""
    def add(part, name, build, sizes, shapes=("narrow", "wide"), concurrency=(1,), lost=0):
        if batches:
            sizes = {b: sizes.get(b, NARROW) for b in batches}
        for shape in shapes:
            for batch, rows in sizes.items():
                if shape == "wide" and batch < 1024:
                    continue
                for c in concurrencies or concurrency:
                    label = f"{name} ({shape})" if len(shapes) > 1 else name
                    yield Case(label, part, shape, build, batch, min(rows, WIDE if shape == "wide" else rows),
                               c, lost)

    def text(shape, rows):
        return file(prefix(f"{shape}.csv", rows), "csv")

    everything = [
        add("files", "B1 JSONL → JSONL", lambda s, n, b: to_jsonl(file(prefix(f"{s}.jsonl", n))), FILES, ("narrow",)),
        add("files", "B2 CSV → JSONL", lambda s, n, b: to_jsonl(text(s, n)), FILES),
        add("files", "B3 CSV → CSV", csv_to_csv, FILES),
        add("files", "B4 CSV → schema → JSONL", lambda s, n, b: to_jsonl(text(s, n), schema_step(s)), FILES),
        add("files", "B4 JSONL → schema → JSONL",
            lambda s, n, b: to_jsonl(file(prefix(f"{s}_text.jsonl", n)), schema_step(s)), FILES),
        add("files", "B5 CSV → rename, cast, default → JSONL",
            lambda s, n, b: to_jsonl(text(s, n), prototype_step(s)), FILES),
        add("files", "B5 same, one bad row to a DLQ", bad_row_to_dlq, FILES, lost=1),
        add("parquet", "B6 JSONL → Parquet",
            lambda s, n, b: to_parquet(file(prefix(f"{s}.jsonl", n)), b), PARQUET),
        add("parquet", "B6 Parquet → JSONL", lambda s, n, b: to_jsonl(parquet_source(s, n, b)), PARQUET),
        add("parquet", "B6 CSV → schema → Parquet",
            lambda s, n, b: to_parquet(text(s, n), b, schema_step(s)), PARQUET),
        add("sqlite", "B7 SQLite → JSONL", lambda s, n, b: to_jsonl(sqlite_source(s, n)), SQL_READ),
        add("sqlite", "B7 SQLite, mixed types → JSONL",
            lambda s, n, b: to_jsonl(sqlite_source("mixed", n)), SQL_READ, ("narrow",)),
        add("sqlite", "B7 SQLite → schema → JSONL",
            lambda s, n, b: to_jsonl(sqlite_source(s, n), schema_step(s)), SQL_READ),
        add("sqlite", "B7 JSONL → SQLite", to_sqlite, SQL_WRITE),
        *(add("null", f"B8 JSONL → null, {label}", to_null(source_metadata=on), FILES, ("narrow",), (1, 8))
          for label, on in (("no metadata", False), ("source metadata", True))),
        *(add("null", f"B9 JSONL → {n} payload readers → null", to_null(*READERS[:n]), FILES, ("narrow",))
          for n in (1, 2, 3)),
        add("postgres", "B10 Postgres → JSONL", lambda s, n, b: to_jsonl(pg_source(s, n)), SQL_READ),
        add("postgres", "B10 Postgres → schema → Parquet",
            lambda s, n, b: to_parquet(pg_source(s, n), b, schema_step(s, jsonb=True)), PARQUET),
        add("postgres", "B10 JSONL → Postgres", to_postgres, SQL_WRITE),
        add("postgres", "B10 CSV → schema → Postgres COPY", csv_to_postgres_copy, SQL_WRITE),
        add("lookup", "B11 lookup, one query per message", lookup("= ${payload:path}"), {128: 50_000}, ("narrow",)),
        add("lookup", "B11 lookup, IN (…)", lookup("IN (${payload:path})"),
            {16: 100_000, 128: 300_000, 1000: 500_000}, ("narrow",)),
    ]
    return [case for group in everything for case in group]


# --- Running ----------------------------------------------------------------------------------

def execute(binary, route, timeout):
    """Runs one route until its source is empty."""
    config = json.dumps({"log_level": "warn", "routes": {"data_path": {**route, "exit_on_empty": True}}})
    return timed([binary, "--drain", "--no-metrics", "--color", "never", "--config-str", config], timeout)


def timed(command, timeout):
    """Runs a command; returns the wall time, CPU time and peak RSS of the whole process."""
    started = time.perf_counter()
    process = subprocess.Popen(command, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, cwd=WORK)
    timer = threading.Timer(timeout, process.kill)
    timer.start()
    try:
        output = process.stdout.read()
        _, status, usage = os.wait4(process.pid, 0)
        seconds = time.perf_counter() - started
    finally:
        timer.cancel()
    process.returncode = os.waitstatus_to_exitcode(status)
    if process.returncode:
        raise RuntimeError(f"exit {process.returncode} after {seconds:.1f} s: {output.strip()[-300:]}")
    rss = usage.ru_maxrss * (1 if sys.platform == "darwin" else 1024)
    return {"seconds": seconds, "user_s": usage.ru_utime, "sys_s": usage.ru_stime, "max_rss": rss}


def run_case(case, binary, rows, full_check, timeout):
    source, sink, check = case.build(case.shape, rows, binary)
    result = execute(binary, {"input": source, "output": sink, "batch_size": case.batch,
                              "concurrency": case.concurrency}, timeout)
    if check:
        result["rows_out"], result["checksum"] = check(full_check)
        if result["rows_out"] != rows - case.lost:
            raise RuntimeError(f"expected {rows - case.lost} rows, got {result['rows_out']}")
    return result


def busy_processes():
    """Other processes that use more than 30 % of a core. WindowServer, the macOS desktop, never
    goes away, so it's only reported by `wait_until_idle`."""
    listing = subprocess.run(["ps", "-Ao", "pid=,%cpu=,comm="], capture_output=True, text=True, check=True).stdout
    rows = [line.split(None, 2) for line in listing.splitlines()]
    busy = [(Path(comm).name, cpu) for pid, cpu, comm in rows if float(cpu) > 30 and int(pid) != os.getpid()]
    return ([f"{name} {cpu} %" for name, cpu in busy if name != "WindowServer"],
            [f"{name} {cpu} %" for name, cpu in busy if name == "WindowServer"])


def wait_until_idle(check_load, limit=60):
    """The load average includes our own runs, so it only counts before the first round."""
    started = time.monotonic()
    while True:
        (busy, desktop), load = busy_processes(), os.getloadavg()[0]
        state = f"load {load:.1f}, busy: {busy + desktop or 'nothing'}"
        if not busy and not (check_load and load >= 3):
            print(f"machine is idle: {state}", flush=True)
            return
        if time.monotonic() - started > limit:
            sys.exit(f"the machine didn't become idle within {limit} s: {state}")
        print(f"waiting for an idle machine: {state}", flush=True)
        time.sleep(5)


def hard_limit(seconds):
    """Ends everything after `seconds`, including waits, checks and the program being measured."""
    def stop():
        print(f"stopped: the hard limit of {seconds} s is used up", flush=True)
        subprocess.run(["pkill", "-KILL", "-P", str(os.getpid())])
        os._exit(124)
    timer = threading.Timer(seconds, stop)
    timer.daemon = True
    timer.start()


def measure(args):
    hard_limit(args.budget)
    RESULTS.mkdir(parents=True, exist_ok=True)
    bins = dict(b.split("=", 1) for b in args.bin or [DEFAULT_BIN])
    # The runs use another working directory. A bare name is still looked up in PATH.
    bins = {label: os.path.abspath(path) if "/" in path else path for label, path in bins.items()}
    chosen = [c for c in cases(args.batch, args.concurrency) if c.part in args.part and re.search(args.only, f"{c.name} b{c.batch}")]
    warmup = args.mode == "time" and not args.no_warmup
    rounds = args.rounds if args.mode == "time" else 1
    rng, started, failed, checked = random.Random(args.seed), time.time(), set(), set()
    with open(RESULTS / f"{'trial' if args.scale != 1 else args.mode}.csv", "a", newline="") as f:
        out = csv.DictWriter(f, FIELDS)
        if f.tell() == 0:
            out.writeheader()
        for round_no in range(0 if warmup else 1, rounds + 1):
            if not args.no_idle_check:
                wait_until_idle(check_load=round_no == (0 if warmup else 1))
            print(f"round {round_no}/{rounds} starts at {datetime.now():%H:%M:%S}", flush=True)
            jobs = [(c, label) for c in chosen for label in bins]
            rng.shuffle(jobs)
            for case, label in jobs:
                key = (case.name, case.batch, case.concurrency, label)
                if key in failed:
                    continue
                rows = 16 if args.mode == "fixed" else max(16, int(case.rows * args.scale))
                row = dict(mode=args.mode, bin=label, case=case.name, part=case.part, batch=case.batch,
                           concurrency=case.concurrency, rows=rows, round=round_no)
                try:
                    row |= run_case(case, bins[label], rows, key not in checked, args.timeout)
                    if round_no:  # the warm-up row isn't saved, so its checksum would be lost
                        checked.add(key)
                except (RuntimeError, OSError, sqlite3.Error) as error:
                    failed.add(key)
                    row["error"] = str(error)
                    print("FAILED", key, rows, error, flush=True)
                if round_no or row.get("error"):
                    out.writerow(row)
                    f.flush()
                for stale in ("out.jsonl", "dlq.jsonl", "out.csv", "out.db", "out_parquet"):
                    fresh(stale)
                if time.time() - started > args.budget:
                    sys.exit(f"stopped: the {args.budget} s budget is used up (round {round_no})")
            print(f"round {round_no}/{rounds} done after {time.time() - started:.0f} s", flush=True)
    print(f"{len(chosen)} cases, {len(failed)} failed")


# --- Summary ----------------------------------------------------------------------------------

def load(mode):
    path = RESULTS / f"{mode}.csv"
    groups = collections.defaultdict(list)
    if path.exists():
        with open(path) as f:
            for r in csv.DictReader(f):
                key = r["part"], r["case"], int(r["batch"]), int(r["concurrency"]), r["bin"], int(r["rows"])
                groups[key].append(r)
    return groups


def summary(_args):
    """One table per part and result file, `fixed.csv` only without timed ones. A trial row count
    gets rows of its own."""
    fixed = {key[:5]: rows for key, rows in load("fixed").items()}
    files = [(mode, timed) for mode in ("time", "trial") if (timed := load(mode))]
    if not files and fixed:
        files = [("fixed", load("fixed"))]
    if not files:
        print(f"no results in {RESULTS}")
    for mode, timed in files:
        summarise(mode, timed, fixed)


def summarise(mode, timed, fixed):
    for part in dict.fromkeys(key[0] for key in timed):
        print(f"\n### {part} ({mode}.csv)\n\n| Case | Batch | Conc. | Build | Rows | Median s (min–max) | SD | Rows/s | CPU s "
              "| 16 rows, ms | Peak RSS MiB | Runs |\n|---|--:|--:|---|--:|---|--:|--:|--:|--:|--:|--:|")
        for key in sorted(k for k in timed if k[0] == part):
            _, name, batch, concurrency, label, _ = key
            good = [r for r in timed[key] if not r["error"]]
            if not good:
                print(f"| {name} | {batch} | {concurrency} | {label} | failed: {timed[key][0]['error'][:80]} |")
                continue
            seconds = [float(r["seconds"]) for r in good]
            median = statistics.median(seconds)
            spread = statistics.stdev(seconds) / median if len(seconds) > 1 else 0
            cpu = statistics.median(float(r["user_s"]) + float(r["sys_s"]) for r in good)
            rss = statistics.median(int(r["max_rss"]) for r in good) / 2**20
            start = next((f"{float(r['seconds']) * 1000:.0f}" for r in fixed.get(key[:5], []) if not r["error"]), "–")
            rows = int(good[0]["rows"])
            noisy = " (noisy)" if spread > 0.1 else ""
            print(f"| {name} | {batch} | {concurrency} | {label} | {rows:,} | {median:.3f} "
                  f"({min(seconds):.3f}–{max(seconds):.3f}) | {spread:.1%}{noisy} | {rows / median:,.0f} | {cpu:.2f} "
                  f"| {start} | {rss:.0f} | {len(good)} |")


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("mode", choices=["data", "time", "fixed", "summary"])
    parser.add_argument("--part", nargs="+", default=["files", "parquet", "sqlite", "null"])
    parser.add_argument("--only", default="", help="regex on '<case> b<batch>'")
    parser.add_argument("--bin", action="append", help="label=path")
    parser.add_argument("--rounds", type=int, default=5)
    parser.add_argument("--scale", type=float, default=1, help="share of the rows; anything but 1 is a trial")
    parser.add_argument("--no-warmup", action="store_true")
    parser.add_argument("--no-idle-check", action="store_true", help="for a CI runner, where other load is not ours to wait out")
    parser.add_argument("--timeout", type=float, default=60, help="seconds per run")
    parser.add_argument("--budget", type=float, default=3600, help="seconds in total")
    parser.add_argument("--seed", type=int, default=42)
    parser.add_argument("--batch", type=int, nargs="+", help="batch sizes instead of each case's own")
    parser.add_argument("--concurrency", type=int, nargs="+", help="concurrencies instead of each case's own")
    args = parser.parse_args()
    {"data": lambda _: generate(), "summary": summary}.get(args.mode, measure)(args)


if __name__ == "__main__":
    main()
