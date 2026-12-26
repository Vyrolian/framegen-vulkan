#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-only
# Copyright (C) 2026 Vyrolian
"""Runs inside scripts/sandbox.sh. Reads every mount from the kernel, and starts
the command only if nothing real can be written to."""
import os
import sys

ALLOWED = {"tmpfs", "proc", "devpts", "mqueue"}


def problems():
    if os.environ.get("FGVK_IN_SANDBOX") != "1":
        yield "not started by scripts/sandbox.sh"
    if os.listdir("/home") != ["sandbox"] or os.listdir("/home/sandbox"):
        yield "/home is not empty"
    for path in ("/run", "/mnt", "/media", "/root", "/var", "/srv", "/opt"):
        if os.path.exists(path):
            yield f"{path} exists"
    copies = 0
    with open("/proc/self/mountinfo") as mounts:
        for line in mounts:
            left, right = line.split(" - ")
            point, options = left.split()[4:6]
            kind = right.split()[0]
            if point == "/repo":
                if kind != "tmpfs":
                    yield "the checkout must be on a private tmpfs"
                copies += 1
            elif "ro" not in options.split(",") and kind not in ALLOWED and not point.startswith("/dev/"):
                yield f"{point} ({kind}) can be written to"
    if copies != 1:
        yield "/repo is not one single mount"


found = list(problems())
if found or len(sys.argv) < 2:
    sys.exit("sandbox: not started: " + ("; ".join(found) or "no command"))
os.execvp(sys.argv[1], sys.argv[1:])
