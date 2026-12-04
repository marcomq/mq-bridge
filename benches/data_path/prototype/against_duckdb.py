#!/usr/bin/env python3
"""CSV -> typed JSONL: DuckDB, mqb 1.7.0 and the prototype on the same data, whole process each.

    uvx --no-build --no-python-downloads --python 3.13 --with duckdb==2.0.1 \
        python -u -B against_duckdb.py [--rounds 5] [--limit 240]

First checks that the outputs have the same values, then measures in shuffled rounds. DuckDB's time
includes starting Python and importing duckdb; "start only" shows how long that takes."""
import argparse
import random
import statistics
import sys
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))
import compare  # noqa: E402
import run  # noqa: E402

TYPES = {"integer": "BIGINT", "number": "DOUBLE", "boolean": "BOOLEAN", "string": "VARCHAR"}


def duckdb_run(shape, rows, threads, keep_order):
    """Types come from the same list as the other routes; nothing is detected."""
    def command():
        target = run.fresh(compare.OUT)
        types = ", ".join(f"'{c['name']}': '{TYPES[c['type']]}'" for c in compare.columns(shape))
        sql = (f"SET threads = {threads}; SET preserve_insertion_order = {keep_order}; "
               f"COPY (SELECT * FROM read_csv('{compare.csv_source(shape, rows)}', auto_detect = false, "
               f"header = true, delim = ',', quote = '\"', escape = '\"', columns = {{{types}}})) "
               f"TO '{target}' (FORMAT json)")
        return [sys.executable, "-c", f"import duckdb; duckdb.connect().execute({sql!r})"], target
    return command


def route_run(binary, build):
    def command():
        route, target = build()
        return (binary, route), target
    return command


def contestants(shape, rows):
    found = {name: route_run(binary, build) for name, (binary, build) in compare.variants(shape, rows).items()
             if name.startswith("JSONL")}
    for threads in (1, 4, 8):
        found[f"DuckDB, {threads} threads"] = duckdb_run(shape, rows, threads, "true")
    found["DuckDB, 8 threads, any order"] = duckdb_run(shape, rows, 8, "false")
    return found


def execute(command, timeout=60):
    if isinstance(command, tuple):
        return run.execute(*command, timeout)
    return run.timed(command, timeout)


def check():
    good = True
    for shape, rows in (("narrow", 20_000), ("wide", 5_000)):
        expected = None
        text = [c["name"] for c in compare.columns(shape) if c["type"] == "string" and c.get("nullable")]
        for name, prepare in contestants(shape, rows).items():
            command, target = prepare()
            execute(command)
            result = compare.rows_of(target)
            expected = expected or result
            found, intended = compare.differences(expected, result, text)
            good &= compare.report(f"{shape}: {name} ({intended} intended)", found)
    return good


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--rounds", type=int, default=5)
    parser.add_argument("--limit", type=int, default=240, help="hard limit in seconds for everything")
    args = parser.parse_args()
    run.hard_limit(args.limit)
    if not check():
        return 1
    jobs = [((shape, rows, name), prepare) for shape, rows in (("narrow", run.NARROW), ("wide", run.WIDE))
            for name, prepare in contestants(shape, rows).items()]
    jobs.append((("-", 0, "DuckDB, start only"), lambda: ([sys.executable, "-c", "import duckdb; duckdb.connect()"], None)))
    rng, results, started = random.Random(42), {}, time.monotonic()
    for round_no in range(args.rounds + 1):  # Round 0 is the warm-up.
        run.wait_until_idle(check_load=round_no == 0)
        rng.shuffle(jobs)
        for key, prepare in jobs:
            command, target = prepare()
            r = execute(command)
            if target and compare.count_rows(target) != key[1]:
                sys.exit(f"{key}: wrong number of rows")
            run.fresh(compare.OUT)
            if round_no:
                results.setdefault(key, []).append(r)
        print(f"{time.monotonic() - started:5.0f} s  round {round_no}/{args.rounds} done", flush=True)
    print("| Data | Variant | Median s (min–max) | SD | CPU s | Peak RSS MiB |\n|---|---|---|--:|--:|--:|")
    for (shape, _, name), runs in sorted(results.items(), key=lambda item: (item[0][0], statistics.median(
            r["seconds"] for r in item[1]))):
        seconds = [r["seconds"] for r in runs]
        median = statistics.median(seconds)
        spread = statistics.stdev(seconds) / median if len(seconds) > 1 else 0
        cpu = statistics.median(r["user_s"] + r["sys_s"] for r in runs)
        rss = statistics.median(r["max_rss"] for r in runs) / 2**20
        print(f"| {shape} | {name} | {median:.3f} ({min(seconds):.3f}–{max(seconds):.3f}) "
              f"| {spread:.1%}{' (noisy)' if spread > 0.1 else ''} | {cpu:.2f} | {rss:.0f} |")
    return 0


if __name__ == "__main__":
    sys.exit(main())
