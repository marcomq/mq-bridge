#!/usr/bin/env python3
"""File conversions against other tools: mqb, DuckDB, Polars (via uvx) and jq on the narrow data set.

    run.py data                    generate the inputs once
    tools.py [--small] [--runs 3]  one warm-up, then the median of the timed runs

Whole-process wall time, start included (Polars pays ~0.1 s for Python). MB/s is the size of the
CSV or JSONL side. Needs `duckdb`, `uvx` and `jq` on PATH; a missing tool shows up as ERROR.
"""
import argparse
import json
import os
import shutil
import statistics
import subprocess
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
WORK = HERE / ".work"
OUT = WORK / "tools_out"
TARGET = Path(os.environ.get("CARGO_TARGET_DIR", HERE.parents[1] / "target"))
POLARS = ["uvx", "--quiet", "--with", "polars", "python", "-I", "-c"]
SCHEMA = {"transform": {"schema": {"type": "object", "properties": {
    "id": {"type": "integer"}, "amount": {"type": "number"}, "active": {"type": "boolean"},
    "attributes": {"type": "string", "contentMediaType": "application/json"}}}}}
TYPED_COLS = ("{'id':'BIGINT','first_name':'VARCHAR','country':'VARCHAR','amount':'DOUBLE',"
              "'created_at':'VARCHAR','active':'BOOLEAN','attributes':'JSON'}")
PL_HEAD = ("import polars as pl\n"
           "A=pl.Struct({'tier':pl.String,'score':pl.Float64,'tags':pl.List(pl.String)})\n"
           "T={'id':pl.Int64,'amount':pl.Float64,'active':pl.Boolean}\n")


def file(path, fmt="raw"):
    return {"file": {"path": str(path), "format": fmt}}


def parquet(path):
    return {"object_store": {"url": f"file://{path}", "format": "parquet", "fsync": "off"}}


def duck(sql):
    return ["duckdb", "-no-agent", "-c", sql]


# Route options of the measured mqb runs, from the command line.
ROUTE_OPTIONS = {}


def mqb_cmd(binary, src, dst, typed=False, options=None):
    out = {"middlewares": [SCHEMA], **dst} if typed else dst
    # Left out, the app's defaults apply (one worker per core, batch size by sink): what an mqb user runs.
    route = {"input": src, "output": out, "exit_on_empty": True, **(options or {})}
    config = json.dumps({"log_level": "warn", "routes": {"r": route}})
    return [str(binary), "--drain", "--no-metrics", "--color", "never", "--config-str", config]


def first_rows(name, rows):
    source = WORK / name
    path = WORK / f"first_{rows}_{name}"
    if not path.exists():
        with open(source, "rb") as src, open(path, "wb") as dst:
            for n, line in enumerate(src):
                if n >= rows + name.endswith(".csv"):
                    break
                dst.write(line)
    return path


# The batch size the app gives an `object_store` sink, written out so the cache key says it.
DEFAULT_PARQUET_BATCH = 8192


def parquet_input(binary, jsonl, rows, batch=None):
    """Written by our own sink, as `run.py` does; every tool reads the same files. One object per batch."""
    batch = batch or DEFAULT_PARQUET_BATCH
    # Not run.py's `parquet_narrow_{rows}`: that one is written with another batch size.
    path = WORK / f"tools_parquet_narrow_{rows}_b{batch}"
    if not path.exists():
        building = WORK / "building_parquet"
        shutil.rmtree(building, ignore_errors=True)
        building.mkdir()
        options = {"batch_size": batch}
        subprocess.run(mqb_cmd(binary, file(jsonl), parquet(building), options=options),
                       check=True, capture_output=True)
        building.rename(path)
    return path


def cases(binary, csv, jsonl, pq):
    o_jsonl, o_csv, o_pq = OUT / "out.jsonl", OUT / "out.csv", OUT / "out_pq"
    mqb = lambda *a, **k: mqb_cmd(binary, *a, options=ROUTE_OPTIONS, **k)
    typed_pl = f"pl.scan_csv('{csv}',schema_overrides=T).with_columns(pl.col('attributes').str.json_decode(A))"
    yield "CSV → JSONL", "untyped", csv, {
        "mqb": mqb(file(csv, "csv"), file(o_jsonl)),
        "duckdb": duck(f"COPY (FROM read_csv('{csv}', all_varchar=true)) TO '{o_jsonl}' (FORMAT json)"),
        "polars": POLARS + [PL_HEAD + f"pl.scan_csv('{csv}',infer_schema=False).sink_ndjson('{o_jsonl}')"],
    }
    yield "CSV → JSONL", "typed", csv, {
        "mqb": mqb(file(csv, "csv"), file(o_jsonl), typed=True),
        "duckdb": duck(f"COPY (FROM read_csv('{csv}', columns={TYPED_COLS})) TO '{o_jsonl}' (FORMAT json)"),
        "polars": POLARS + [PL_HEAD + typed_pl + f".sink_ndjson('{o_jsonl}')"],
    }
    yield "JSONL → CSV", "-", jsonl, {
        "mqb": mqb(file(jsonl), file(o_csv, "csv")),
        "duckdb": duck(f"COPY (SELECT * REPLACE (to_json(attributes) AS attributes) FROM read_json('{jsonl}')) "
                       f"TO '{o_csv}'"),
        "polars": POLARS + [PL_HEAD + f"pl.scan_ndjson('{jsonl}').with_columns("
                            f"pl.col('attributes').struct.json_encode()).sink_csv('{o_csv}')"],
        "jq": ["sh", "-c", "jq -r '[.id,.first_name,.country,.amount,.created_at,.active,(.attributes|tojson)]"
                           f"|@csv' '{jsonl}' > '{o_csv}'"],
    }
    yield "CSV → Parquet", "untyped", csv, {
        "mqb": mqb(file(csv, "csv"), parquet(o_pq)),
        "duckdb": duck(f"COPY (FROM read_csv('{csv}', all_varchar=true)) TO '{o_pq}/x.parquet' (FORMAT parquet)"),
        "polars": POLARS + [PL_HEAD + f"pl.scan_csv('{csv}',infer_schema=False).sink_parquet('{o_pq}/x.parquet')"],
    }
    yield "CSV → Parquet", "typed", csv, {
        "mqb": mqb(file(csv, "csv"), parquet(o_pq), typed=True),
        "duckdb": duck(f"COPY (FROM read_csv('{csv}', columns={TYPED_COLS})) TO '{o_pq}/x.parquet' (FORMAT parquet)"),
        "polars": POLARS + [PL_HEAD + typed_pl + f".sink_parquet('{o_pq}/x.parquet')"],
    }
    yield "Parquet → JSONL", "-", pq, {
        "mqb": mqb(parquet(pq), file(o_jsonl)),
        "duckdb": duck(f"COPY (FROM read_parquet('{pq}/*.parquet')) TO '{o_jsonl}' (FORMAT json)"),
        "polars": POLARS + [PL_HEAD + f"pl.scan_parquet('{pq}/*.parquet').sink_ndjson('{o_jsonl}')"],
    }


def size(path):
    return sum(p.stat().st_size for p in path.rglob("*") if p.is_file()) if path.is_dir() else path.stat().st_size


def output(tool):
    """Rows and bytes of whatever the last run wrote; every CSV writer but jq writes a header line."""
    for name, header in (("out.jsonl", 0), ("out.csv", int(tool != "jq"))):
        path = OUT / name
        if path.exists():
            with open(path, "rb") as fh:
                return sum(1 for _ in fh) - header, size(path)
    files = [str(p) for p in (OUT / "out_pq").rglob("*.parquet")]
    if not files:
        return 0, 0
    counted = subprocess.run(duck(f"SELECT count(*) FROM read_parquet({files})"), capture_output=True, text=True)
    digits = [int(t) for t in counted.stdout.replace("│", " ").split() if t.isdigit()]
    return (digits[-1] if digits else -1), size(OUT / "out_pq")


def run(command, timeout):
    shutil.rmtree(OUT, ignore_errors=True)
    (OUT / "out_pq").mkdir(parents=True)
    started = time.perf_counter()
    done = subprocess.run(command, capture_output=True, text=True, timeout=timeout)
    seconds = time.perf_counter() - started
    if done.returncode:
        raise RuntimeError((done.stderr or done.stdout)[-400:])
    return seconds


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--small", action="store_true", help="2,000 rows (100,000 for Parquet): a trial")
    parser.add_argument("--runs", type=int, default=3)
    parser.add_argument("--bin", type=Path, default=TARGET / "release/mqb")
    parser.add_argument("--timeout", type=int, default=60, help="seconds per run")
    parser.add_argument("--concurrency", type=int, help="mqb route concurrency (default: the app's)")
    parser.add_argument("--batch", type=int, help="mqb route batch_size (default: the app's)")
    parser.add_argument("--parquet-batch", type=int,
                        help="batch_size that writes the Parquet input, one object per batch (default: the app's)")
    args = parser.parse_args()
    args.bin = args.bin.resolve()
    ROUTE_OPTIONS.update({key: value for key, value in
                          (("concurrency", args.concurrency), ("batch_size", args.batch)) if value})

    rows = 2_000 if args.small else 1_000_000
    csv = WORK / "narrow.csv" if rows == 1_000_000 else first_rows("narrow.csv", rows)
    jsonl = WORK / "narrow.jsonl" if rows == 1_000_000 else first_rows("narrow.jsonl", rows)
    pq_rows = 100_000 if args.small else 1_000_000
    pq_jsonl = WORK / "narrow.jsonl" if pq_rows == 1_000_000 else first_rows("narrow.jsonl", pq_rows)
    pq = parquet_input(args.bin, pq_jsonl, pq_rows, args.parquet_batch)
    counts = {csv: rows, jsonl: rows, pq: pq_rows}
    widths = {pq: size(pq_jsonl)}  # Parquet → JSONL: MB/s of the JSONL it becomes

    print(f"mqb: {subprocess.run([args.bin, '--version'], capture_output=True, text=True).stdout.strip()}")
    print("conversion | typing | tool | rows/s | MB/s | median s | rows out | MB out", flush=True)
    for conversion, typing, source, tools in cases(args.bin, csv, jsonl, pq):
        megabytes = widths.get(source, size(source) if source.exists() else 0) / 1e6
        for tool, command in tools.items():
            try:
                runs = 1 if tool == "jq" else args.runs  # jq takes seconds; no warm-up either
                if tool != "jq":
                    run(command, args.timeout)
                median = statistics.median(run(command, args.timeout) for _ in range(runs))
                rows_out, bytes_out = output(tool)
                print(f"{conversion} | {typing} | {tool} | {counts[source] / median:,.0f} | {megabytes / median:,.0f}"
                      f" | {median:.3f} | {rows_out:,} | {bytes_out / 1e6:.1f}", flush=True)
            except Exception as error:  # one broken tool must not stop the table
                print(f"{conversion} | {typing} | {tool} | ERROR {str(error).strip()[:300]!r}", flush=True)
    shutil.rmtree(OUT, ignore_errors=True)


if __name__ == "__main__":
    main()
