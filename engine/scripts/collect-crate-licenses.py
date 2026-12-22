#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-only
# Copyright (C) 2026 Vyrolian
"""Write the licence texts of every crate in the released binaries to one file.

The crates must be downloaded already. Fails on a licence that is not known to
be compatible with GPL-3.0-only, or on a crate without a licence text.
"""

import json
from pathlib import Path
import re
import subprocess
import sys

COMPATIBLE = {
    "0BSD", "Apache-2.0", "Apache-2.0 WITH LLVM-exception", "BSD-2-Clause", "BSD-3-Clause",
    "BSL-1.0", "CC0-1.0", "ISC", "MIT", "OFL-1.1", "Ubuntu-font-1.0", "Unicode-3.0",
    "Unlicense", "Zlib",
}
TEXT = re.compile(r"(licen[cs]e|copying|notice|copyright|unlicense|ofl|ufl)", re.IGNORECASE)
MIT = """Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
"""
TARGETS = ("x86_64-unknown-linux-gnu", "i686-unknown-linux-gnu")


def compatible(expression: str) -> bool:
    """One alternative of an SPDX expression, or all parts of a conjunction."""
    text = expression.replace("/", " OR ").strip()
    depth, parts, start = 0, {" OR ": [], " AND ": []}, 0
    for word in (" OR ", " AND "):
        depth = start = 0
        for i, char in enumerate(text):
            depth += (char == "(") - (char == ")")
            if depth == 0 and text.startswith(word, i):
                parts[word].append(text[start:i])
                start = i + len(word)
        if start:
            pieces = parts[word] + [text[start:]]
            return (any if word == " OR " else all)(compatible(piece) for piece in pieces)
    if text.startswith("(") and text.endswith(")"):
        return compatible(text[1:-1])
    return text in COMPATIBLE


def linked(manifest: Path, target: str) -> dict[str, dict]:
    """Every registry crate that a build for the target links."""
    metadata = json.loads(subprocess.check_output([
        "cargo", "metadata", "--manifest-path", manifest, "--locked", "--offline",
        "--format-version", "1", "--filter-platform", target]))
    packages = {package["id"]: package for package in metadata["packages"]}
    nodes = {node["id"]: node for node in metadata["resolve"]["nodes"]}
    seen, queue = set(), list(metadata["workspace_members"])
    while queue:
        current = queue.pop()
        if current in seen:
            continue
        seen.add(current)
        for dependency in nodes[current]["deps"]:
            if any(kind["kind"] is None for kind in dependency["dep_kinds"]):
                queue.append(dependency["pkg"])
    return {key: packages[key] for key in seen if packages[key]["source"]}


def main() -> None:
    if len(sys.argv) not in (2, 3) or sys.argv[2:] not in ([], ["--renderer-only"]):
        raise SystemExit(f"usage: {sys.argv[0]} OUTPUT [--renderer-only]")
    engine = Path(__file__).resolve().parents[1]
    crates: dict[tuple[str, str], dict] = {}
    manifests = [engine / "rust/Cargo.toml", engine / "fgvk-ui/Cargo.toml"]
    for manifest in manifests[: 1 if sys.argv[2:] else 2]:
        for target in TARGETS[: 2 if manifest.parent.name == "rust" else 1]:
            for package in linked(manifest, target).values():
                crates[package["name"], package["version"]] = package
    standard = "Copyright (c) The Rust Project Contributors\n\n" + MIT
    texts = {standard: ["Rust standard library (MIT OR Apache-2.0)"]}
    problems = []
    for (name, version), package in sorted(crates.items()):
        license_name = package["license"] or "none stated"
        if not compatible(license_name):
            problems.append(f"{name} {version}: {license_name}")
        folder = Path(package["manifest_path"]).parent
        found = sorted(path for path in folder.rglob("*") if path.is_file()
                       and TEXT.search(path.name) and path.suffix not in {".rs", ".py", ".json", ".toml"})
        label = f"{name} {version} ({license_name})"
        if not found:
            authors = ", ".join(package["authors"]) or "its authors"
            # Used under the MIT alternative, whose text the crate leaves out.
            if "MIT" not in license_name:
                problems.append(f"{name} {version}: no licence text")
            text = f"Copyright (c) {authors}\nSource: {package['repository']}\n\n{MIT}"
            texts.setdefault(text, []).append(label)
        for path in found:
            text = path.read_text(encoding="utf-8", errors="replace").strip().replace("\r\n", "\n") + "\n"
            texts.setdefault(text, []).append(label)
    if problems:
        raise SystemExit("Unknown or incompatible licence:\n" + "\n".join(problems))
    line = "=" * 78
    with open(sys.argv[1], "w", encoding="utf-8") as output:
        output.write("Third-party Rust crates in the framegen-vulkan binaries, with their licences.\n")
        for text, labels in sorted(texts.items(), key=lambda item: item[1]):
            output.write(f"\n{line}\n" + "\n".join(dict.fromkeys(labels)) + f"\n{line}\n\n{text}")
    print(f"framegen-vulkan: licences of {len(crates)} crates in {sys.argv[1]}")


if __name__ == "__main__":
    main()
