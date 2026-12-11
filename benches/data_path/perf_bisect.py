#!/usr/bin/env python3
"""Finds since when a data-path case got slower: builds `mq-bridge-app` per commit and times it with run.py.

    perf_bisect.py compare HEAD~5 HEAD --only '^B2 .*narrow.* b1024'      A/B in the same rounds
    perf_bisect.py range v1.7.1..HEAD --step 5 --only '^B2 .*narrow.* b1024'
                                                    every 5th commit, each against the first
    perf_bisect.py bisect GOOD BAD --only '^B2 .*narrow.* b1024' --threshold 10
                                                    the first commit at least 10 % slower than GOOD
    perf_bisect.py build SHA...                     only build (or fetch) the binaries

`--only` and `--part` select cases as in run.py; run `run.py data` once before. Each commit is
exported with `git archive` (the working tree and the repository stay untouched) and built without
LTO into the shared target/, the binary kept under target/perf-bins/<sha>-<features> (the newest
20). `--from-ci` first tries the binary the nightly benchmark workflow kept for that commit (`gh`);
it is built like this with the default `--features full`.
Timing goes through run.py, so its idle check, hard budget and results folder apply; the results
of one invocation land in results/bisect-<time>.
"""
import argparse
import csv
import math
import os
import platform
import shutil
import statistics
import subprocess
import sys
import tempfile
import time
from datetime import datetime
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
TARGET = ROOT / "target"
BINS = TARGET / "perf-bins"
KEEP = 20
APP = "apps/mq-bridge-app/Cargo.toml"
CI_FEATURES = "full"


def git(*args):
    return subprocess.run(["git", "-C", str(ROOT), *args], capture_output=True, text=True, check=True).stdout.strip()


def resolve(rev):
    return git("rev-parse", "--verify", f"{rev}^{{commit}}")


def subject(sha):
    return git("log", "-1", "--format=%s", sha)[:60]


def binary_path(sha, features):
    return BINS / f"{sha}-{features.replace(',', '+')}" / "mq-bridge-app"


def from_ci(sha):
    """The nightly benchmark workflow uploads `perf-bin-<sha>`, a Linux x86_64 binary; None if
    there is none or this host can't run it."""
    if not shutil.which("gh") or sys.platform != "linux" or platform.machine() != "x86_64":
        return None
    found = subprocess.run(
        ["gh", "api", f"repos/{{owner}}/{{repo}}/actions/artifacts?name=perf-bin-{sha}",
         "--jq", ".artifacts[0].archive_download_url // empty"],
        cwd=ROOT, capture_output=True, text=True)
    url = found.stdout.strip()
    if found.returncode or not url:
        return None
    with tempfile.TemporaryDirectory() as tmp:
        archive = Path(tmp) / "bin.zip"
        with open(archive, "wb") as out:
            if subprocess.run(["gh", "api", url], cwd=ROOT, stdout=out).returncode:
                return None
        shutil.unpack_archive(archive, tmp)
        built = next(Path(tmp).rglob("mq-bridge-app"), None)
        if not built:
            return None
        binary = binary_path(sha, CI_FEATURES)
        binary.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(built, binary)
    binary.chmod(0o755)
    print(f"{sha[:10]}: binary from the nightly benchmark run", flush=True)
    return binary


def build(sha, features, use_ci):
    """The commit's release binary without LTO; None if it does not build."""
    binary = binary_path(sha, features)
    if binary.exists():
        binary.parent.touch()
        return binary
    if use_ci and features == CI_FEATURES and (fetched := from_ci(sha)):
        return fetched
    source = TARGET / "perf-src" / sha
    shutil.rmtree(source, ignore_errors=True)
    source.mkdir(parents=True)
    archive = subprocess.Popen(["git", "-C", str(ROOT), "archive", sha], stdout=subprocess.PIPE)
    subprocess.run(["tar", "-x", "-C", str(source)], stdin=archive.stdout, check=True)
    if archive.wait():
        sys.exit(f"git archive {sha} failed")
    if not (source / APP).exists():
        shutil.rmtree(source, ignore_errors=True)
        print(f"{sha[:10]}: no {APP}, skipped", flush=True)
        return None
    print(f"{sha[:10]}: building ({subject(sha)})", flush=True)
    started = time.monotonic()
    env = os.environ | {"CARGO_TARGET_DIR": str(TARGET), "CARGO_PROFILE_RELEASE_LTO": "false"}
    command = ["cargo", "build", "--release", "--manifest-path", str(source / APP), "-p", "mq-bridge-app",
               "--bin", "mq-bridge-app", "--no-default-features", "--features", features]
    # From the repository root: the app folder's own cargo config is meant for app-cwd builds only.
    result = subprocess.run(command, cwd=ROOT, env=env, capture_output=True, text=True)
    shutil.rmtree(source, ignore_errors=True)
    if result.returncode:
        print(f"{sha[:10]}: build failed, skipped\n{result.stderr[-2000:]}", flush=True)
        return None
    binary.parent.mkdir(parents=True, exist_ok=True)
    shutil.copy2(TARGET / "release" / "mq-bridge-app", binary)
    print(f"{sha[:10]}: built in {time.monotonic() - started:.0f} s", flush=True)
    return binary


def prune(needed=()):
    """Keeps the newest KEEP binaries, and every one in `needed`."""
    if not BINS.exists():
        return
    needed = {Path(binary).parent for binary in needed}
    kept = sorted(BINS.iterdir(), key=lambda d: d.stat().st_mtime, reverse=True)
    for stale in kept[KEEP:]:
        if stale not in needed:
            shutil.rmtree(stale, ignore_errors=True)


def measure(bins, args):
    """Median seconds per (case, label) from one run.py invocation over every binary."""
    results = f"bisect-{datetime.now():%Y%m%d-%H%M%S}"
    command = [sys.executable, str(HERE / "run.py"), "time", "--rounds", str(args.rounds),
               "--scale", str(args.scale), "--budget", str(args.budget), "--only", args.only, "--part", *args.part]
    command += [arg for label, path in bins.items() for arg in ("--bin", f"{label}={path}")]
    if subprocess.run(command, env=os.environ | {"RESULTS": results}).returncode:
        sys.exit("run.py failed")
    path = HERE / "results" / results / ("trial.csv" if args.scale != 1 else "time.csv")
    seconds = {}
    with open(path) as f:
        for row in csv.DictReader(f):
            if not row["error"]:
                seconds.setdefault((f"{row['case']} b{row['batch']}", row["bin"]), []).append(float(row["seconds"]))
    return {key: statistics.median(values) for key, values in seconds.items()}, path


def speed(times, label, reference):
    """How fast `label` runs against `reference`, as a geometric mean over the cases both ran."""
    ratios = [times[(case, reference)] / t for (case, l), t in times.items() if l == label and (case, reference) in times]
    if not ratios:
        return None
    return math.exp(sum(map(math.log, ratios)) / len(ratios))


def report(times, labels, reference):
    cases = sorted({case for case, _ in times})
    for case in cases:
        print(f"\n{case}")
        for label in labels:
            if (case, label) in times:
                delta = times[(case, label)] / times[(case, reference)] - 1 if (case, reference) in times else 0
                print(f"  {label:12} {times[(case, label)]:8.3f} s  {delta:+7.1%}  {subject(label)}")


def built(revs, args):
    bins = {}
    for rev in revs:
        sha = resolve(rev)
        if binary := build(sha, args.features, args.from_ci):
            bins[sha[:10]] = binary
    prune(bins.values())
    return bins


def compare(args):
    bins = built([args.a, args.b], args)
    if len(bins) < 2:
        sys.exit("both commits must build")
    times, path = measure(bins, args)
    report(times, list(bins), next(iter(bins)))
    print(f"\nrows in {path}")


def range_(args):
    first, _, last = args.revs.partition("..")
    shas = git("rev-list", "--first-parent", "--reverse", f"{first}..{last or 'HEAD'}").split()
    picked = [resolve(first)] + shas[args.step - 1::args.step]
    if shas and picked[-1] != shas[-1]:
        picked.append(shas[-1])
    bins = built(picked, args)
    times, path = measure(bins, args)
    report(times, list(bins), next(iter(bins)))
    print(f"\nrows in {path}")


def bisect(args):
    """Binary search over the first-parent commits after GOOD up to BAD. Each step times the
    candidate against GOOD in the same rounds, so a drift of the machine cancels out."""
    good, bad = resolve(args.good), resolve(args.bad)
    commits = git("rev-list", "--first-parent", "--reverse", f"{good}..{bad}").split()
    if not commits:
        sys.exit("BAD must come after GOOD on the first-parent line")
    limit = 1 / (1 + args.threshold / 100)
    good_bin = build(good, args.features, args.from_ci) or sys.exit("GOOD must build")
    needed = [good_bin]
    low, high = 0, len(commits) - 1  # commits[high] is slow; everything before low is fast
    verdicts = {}
    while low < high:
        mid = (low + high) // 2
        sha = commits[mid]
        candidate = build(sha, args.features, args.from_ci)
        if not candidate:
            commits.pop(mid)
            high -= 1
            continue
        needed.append(candidate)
        times, _ = measure({good[:10]: good_bin, sha[:10]: candidate}, args)
        ratio = speed(times, sha[:10], good[:10])
        if ratio is None:
            sys.exit(f"no timings for {sha[:10]}: check --only and --part")
        verdicts[sha] = ratio
        slow = ratio < limit
        print(f"{sha[:10]}: {ratio:.2f}x of GOOD -> {'slow' if slow else 'fast'}  {subject(sha)}", flush=True)
        if slow:
            high = mid
        else:
            low = mid + 1
    prune(needed)
    first = commits[high]
    seen = f" ({verdicts[first]:.2f}x of GOOD)" if first in verdicts else " (BAD itself, not timed)"
    print(f"\nfirst slow commit: {first[:10]}{seen}  {subject(first)}")


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = parser.add_subparsers(dest="mode", required=True)
    modes = {
        "compare": (compare, ["a", "b"]),
        "range": (range_, ["revs"]),
        "bisect": (bisect, ["good", "bad"]),
    }
    for name, (_, positional) in modes.items():
        mode = sub.add_parser(name)
        for arg in positional:
            mode.add_argument(arg)
        if name == "range":
            mode.add_argument("--step", type=int, default=1, help="every N-th commit")
        if name == "bisect":
            mode.add_argument("--threshold", type=float, default=10, help="percent slower than GOOD that counts")
        mode.add_argument("--only", required=True, help="regex on '<case> b<batch>', as in run.py")
        mode.add_argument("--part", nargs="+", default=["files", "parquet", "sqlite", "null"])
        mode.add_argument("--rounds", type=int, default=3)
        mode.add_argument("--scale", type=float, default=1, help="share of the rows, as in run.py")
        mode.add_argument("--budget", type=float, default=600, help="seconds for each run.py call")
        mode.add_argument("--features", default=CI_FEATURES, help="app features to build with")
        mode.add_argument("--from-ci", action="store_true", help="use the nightly run's binary when there is one")
    only_build = sub.add_parser("build")
    only_build.add_argument("revs", nargs="+")
    only_build.add_argument("--features", default=CI_FEATURES)
    only_build.add_argument("--from-ci", action="store_true")
    args = parser.parse_args()
    if args.mode == "build":
        for label, binary in built(args.revs, args).items():
            print(f"{label}  {binary}")
        return
    modes[args.mode][0](args)


if __name__ == "__main__":
    main()
