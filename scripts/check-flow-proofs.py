#!/usr/bin/env python3
"""Run the Sleet Z3 models and compare every answer with the expected one.

A check-sat expects unsat unless a (set-info :status sat) line precedes it.
"""

import os
import re
import shutil
import subprocess
import sys
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

MODELS = Path(__file__).resolve().parent.parent / "engine/rust/backend/shaders/proofs"


def expected(source):
    answers, status = [], "unsat"
    for match in re.finditer(r"^\s*\((?:set-info :status (sat|unsat)|(check-sat))\)", source, re.MULTILINE):
        if match[2]:
            answers.append(status)
            status = "unsat"
        else:
            status = match[1]
    return answers


def check(z3, path):
    want = expected(path.read_text())
    try:
        run = subprocess.run([z3, "-T:120", path], capture_output=True, text=True, timeout=150)
    except subprocess.TimeoutExpired:
        return path.name, False, want, ["timeout"]
    got = run.stdout.split("\n")[:-1]
    return path.name, bool(want) and run.returncode == 0 and got == want, want, got


def main():
    z3 = os.environ.get("Z3") or shutil.which("z3")
    if not z3:
        sys.exit("check-flow-proofs: z3 not found, no proof was checked. Install z3 or set Z3=/path/to/z3.")
    paths = sorted(MODELS.glob("sleet_*.smt2"))
    if not paths:
        sys.exit(f"check-flow-proofs: no models in {MODELS}")
    with ThreadPoolExecutor() as pool:
        results = list(pool.map(lambda path: check(z3, path), paths))
    for name, passed, want, got in results:
        print(f"{'ok  ' if passed else 'FAIL'} {name}: " + (f"{len(want)} results" if passed else f"expected {want}, got {got}"))
    if not all(passed for _, passed, _, _ in results):
        sys.exit(1)


if __name__ == "__main__":
    main()
