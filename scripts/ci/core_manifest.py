#!/usr/bin/env python3
"""Keeps the core small: compares what `default-features = false` builds with core-manifest.txt.

The manifest lists the source files and crates of three builds, so it's also the reading list
for a review of the core. A new entry should be deliberate. `--update` rewrites the manifest.
"""

import difflib
import json
import re
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
MANIFEST = Path(__file__).with_name("core-manifest.txt")
# One target, so the list of crates is the same on every machine.
TARGET = "x86_64-unknown-linux-gnu"


def cargo(*args):
    command = ["cargo", *args, "--locked", "-p", "mq-bridge", "--no-default-features"]
    return subprocess.run(command, cwd=ROOT, check=True, text=True, stdout=subprocess.PIPE).stdout


def source_files(features):
    for line in cargo("check", "--lib", "--features", features, "--message-format", "json").splitlines():
        message = json.loads(line)
        if message["reason"] == "compiler-artifact" and message["target"]["name"] == "mq_bridge":
            library = Path(next(f for f in message["filenames"] if f.endswith(".rmeta")))
            deps = library.with_name(library.stem.removeprefix("lib") + ".d").read_text()
            return sorted(set(re.findall(r"\bsrc/[^\s:]+\.rs(?=[\s:])", deps)))
    raise SystemExit("cargo didn't report the library")


def crates(features):
    tree = cargo("tree", "--features", features, "--target", TARGET, "-e", "normal,build", "--prefix", "none")
    return sorted({line.split()[0] for line in tree.splitlines() if line.strip()})


def manifest():
    lines, known = [], set()
    for extra in ("", "plugin-host", "plugin-sdk"):
        features = extra or "compat-2-0"
        added = [e for e in source_files(features) + crates(features) if e not in known]
        known.update(added)
        lines += [f"# {'also with ' + extra if extra else 'without features'}", *added, ""]
    return "\n".join(lines)


current = manifest()
if "--update" in sys.argv:
    MANIFEST.write_text(current)
elif MANIFEST.read_text() != current:
    print(*difflib.unified_diff(MANIFEST.read_text().splitlines(), current.splitlines(), "manifest", "build", lineterm=""), sep="\n")
    sys.exit("The core changed. If that's intended, run scripts/ci/core_manifest.py --update.")
