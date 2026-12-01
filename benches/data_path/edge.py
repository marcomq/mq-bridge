#!/usr/bin/env python3
"""Shows what mqb does today with values that are easy to get wrong, as a Markdown table.

One value per run, so one failure can't hide another. `--postgres` adds the Postgres source
(start it as described in the README).
"""
import argparse
import sqlite3
import sys

import run
from run import file, fresh, parquet, sql, with_steps

DEFAULT = run.DEFAULT_BIN.split("=", 1)[1]


def schema(kind, **options):
    field = {"type": kind, "nullable": options.pop("nullable", False)}
    return {"transform": {"schema": {"type": "object", "properties": {"v": field}}, **options}}


def outcome(binary, source, sink, read):
    try:
        run.execute(binary, {"input": source, "output": sink, "batch_size": 16}, 20)
    except RuntimeError as error:
        return "error: " + str(error).rsplit("non-retryable error: ", 1)[-1].replace("\n", " ")[-160:]
    return read()


def to_file(binary, source, *steps, fmt="raw"):
    out = fresh("edge_out")
    return outcome(binary, source, with_steps(file(out, fmt), *steps),
                   lambda: out.read_text().strip().replace("\n", " ⏎ ") if out.exists() else "(nothing written)")


def via_parquet(binary, source):
    folder = fresh("edge_parquet")
    folder.mkdir()
    return outcome(binary, source, parquet(folder), lambda: to_file(binary, parquet(folder)))


def to_sqlite(binary, source, declared):
    path = fresh("edge.db")
    with sqlite3.connect(path) as db:
        db.execute(f"CREATE TABLE t (id INTEGER PRIMARY KEY, v {declared})")
    db.close()

    def read():
        with sqlite3.connect(path) as db:
            rows = db.execute("SELECT typeof(v), v FROM t").fetchall()
        db.close()
        return str(rows)
    return outcome(binary, source, sql(f"sqlite://{path}", "t", columns="auto"), read)


def json_cases(binary):
    values = ['{"v":9007199254740993}', '{"v":9223372036854775808}', '{"v":18446744073709551616}', '{"v":1.10}',
              '{"v":null}', '{}', '{"v":""}', '{"v":{"a":[1,"x"]}}', '{"v":1,"v":2}']
    for value in values:
        source = fresh("edge_in")
        source.write_text(value + "\n")
        yield value, "JSONL → JSONL", to_file(binary, file(source))
        yield value, "JSONL → schema integer → JSONL", to_file(binary, file(source), schema("integer"))
        yield value, "JSONL → CSV", to_file(binary, file(source), fmt="csv")
        yield value, "JSONL → Parquet → JSONL", via_parquet(binary, file(source))
        yield value, "JSONL → SQLite, column NUMERIC", to_sqlite(binary, file(source), "NUMERIC")
    source = fresh("edge_in")
    source.write_text('{"k":1,"v":null}\n{"k":2}\n{"k":3,"v":7}\n')
    yield "null, missing, 7", "JSONL → CSV", to_file(binary, file(source), fmt="csv")
    yield "null, missing, 7", "JSONL → Parquet → JSONL", via_parquet(binary, file(source))


def csv_cases(binary):
    cells = ["", "null", '""', "9007199254740993", "18446744073709551616", "1.10", "0.12345678901234567890",
             "NaN", " 7 ", "TRUE", "abc"]
    for cell in cells:
        source = fresh("edge_in")
        source.write_text(f"id,v\n1,{cell}\n")
        yield repr(cell), "CSV → JSONL", to_file(binary, file(source, "csv"))
        for kind in ("integer", "number", "boolean"):
            yield repr(cell), f"CSV → schema {kind} → JSONL", to_file(binary, file(source, "csv"), schema(kind))
        yield repr(cell), "CSV → nullable number, empty as null → JSONL", to_file(
            binary, file(source, "csv"), schema("number", nullable=True, coerce_empty_as_null=True))
    for name, data in [("short row", b"id,v\n1\n"), ("long row", b"id,v\n1,2,3\n"),
                       ("invalid UTF-8", b"id,v\n1,\xff\n")]:
        source = fresh("edge_in")
        source.write_bytes(data)
        yield name, "CSV → JSONL", to_file(binary, file(source, "csv"))


def sqlite_cases(binary):
    values = [("INTEGER", "NULL, then 5", [None, 5]), ("INTEGER", "'abc'", ["abc"]), ("INTEGER", "'42'", ["42"]),
              ("INTEGER", "2^53+1", [2**53 + 1]), ("NUMERIC", "'1.10'", ["1.10"]), ("TEXT", "'1.10'", ["1.10"]),
              ("REAL", "inf", [float("inf")]), ("BLOB", "x'00ff'", [b"\x00\xff"]), ("BOOLEAN", "1", [1])]
    for declared, label, rows in values:
        path = fresh("edge_source.db")
        with sqlite3.connect(path) as db:
            db.execute(f"CREATE TABLE t (id INTEGER PRIMARY KEY, v {declared})")
            db.executemany("INSERT INTO t (v) VALUES (?)", [(row,) for row in rows])
        db.close()
        source = sql(f"sqlite://{path}", "t", cursor_column="id")
        yield f"{declared}: {label}", "SQLite → JSONL", to_file(binary, source)


def postgres_cases(binary):
    values = [("numeric", "1.10"), ("numeric", "'NaN'"), ("numeric", "12345678901234567890.123"),
              ("bigint", "9007199254740993"), ("double precision", "'NaN'"), ("double precision", "'Infinity'"),
              ("real", "0.1"), ("bytea", "'\\x00ff'"), ("timestamptz", "'2020-01-02 03:04:05.678+02'"),
              ("timestamp", "'2020-01-02 03:04:05'"), ("date", "'2020-01-02'"), ("boolean", "true"),
              ("int[]", "'{1,NULL,3}'"), ("numeric[]", "'{1.10,NaN}'"), ("bytea[]", "ARRAY['\\x00ff'::bytea]"),
              ("int[]", "'{{1,2},{3,4}}'"), ("jsonb", "'{\"a\": 1.10}'"), ("text", "NULL"),
              ("uuid", "'00000000-0000-0000-0000-000000000001'"), ("interval", "'1 day'")]
    request = fresh("edge_request")
    request.write_text('{"id":1}\n')
    for kind, value in values:
        run.psql(f"DROP TABLE IF EXISTS edge; CREATE TABLE edge (id bigint PRIMARY KEY, v {kind}); "
                 f"INSERT INTO edge VALUES (1, {value})")
        label = f"{kind}: {value}"
        yield label, "Postgres → JSONL", to_file(
            binary, sql(run.PG_URL, "edge", cursor_column="id"))
        for shape, where in (("single", "= ${payload:id}::bigint"), ("IN (…)", "IN (${payload:id}::bigint)")):
            found = sql(run.PG_URL, "edge", lookup_query=f"SELECT id, v FROM edge WHERE id {where}")
            yield label, f"lookup, {shape}", to_file(
                binary, file(request), {"lookup": {"from": found, "into": "found"}})


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--bin", default=DEFAULT, help="path to mqb")
    parser.add_argument("--postgres", action="store_true", help="only the Postgres cases")
    args = parser.parse_args()
    groups = [postgres_cases] if args.postgres else [json_cases, csv_cases, sqlite_cases]
    print("| Input | Route | Result |\n|---|---|---|")
    for group in groups:
        for row in group(args.bin):
            print("| " + " | ".join(f"`{cell.replace('|', '¦')}`" if i != 1 else cell
                                    for i, cell in enumerate(row)) + " |", flush=True)
    for stale in ("edge_out", "edge_in", "edge_parquet", "edge.db", "edge_source.db", "edge_request"):
        fresh(stale)


if __name__ == "__main__":
    sys.exit(main())
