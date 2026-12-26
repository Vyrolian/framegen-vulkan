#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-only
# Copyright (C) 2026 Vyrolian
"""Rejects every delete that could reach files nobody meant.

On 25 December 2026 a cleanup step, `rm -rf` on a temporary folder, deleted part
of a real home folder that something had mounted below it. Since then only one
program here may delete a folder with its contents: engine/scripts/own-folder.
Everything else deletes single files by their full name, and empty folders.

    check-deletes.py            all files in Git, and the not yet added ones
    check-deletes.py FILE...    these files
    check-deletes.py --test     proves that the check still finds each form

This finds what is written plainly. It cannot see a command that is put together
at run time, so it does not replace reading a script before starting it.
"""
from pathlib import Path
import re
import subprocess
import sys

ROOT = Path(__file__).resolve().parent.parent
# A command starts a line, or follows one of these, `sudo`, a quote or a keyword.
RM = r"""(?:^|[\s;&|(){}`"'!=\\])(?:/usr)?(?:/bin/)?rm(?=\s)"""
RULES = [
    ("deletes a folder with its contents", re.compile(RM + r"""[^;&|\n]*?\s["']?(?:-[a-zA-Z]*[rR][a-zA-Z]*|--recursive)\b"""
                                                     r"""|["'](?:\S*/)?rm["']\s*,.*["'](?:-[a-zA-Z]*[rR][a-zA-Z]*|--recursive)["']""")),
    ("deletes everything that find finds", re.compile(r"\bfind\b.*(?:\s-delete\b|\s-(?:exec|execdir|ok|okdir)\b.*\b(?:rm|unlink|rmdir|shred)\b"
                                                    r"|\|.*[\s;(]rm\s)")),
    ("deletes everything on a list", re.compile(r"\b(?:xargs|parallel)\b[^|;]*\b(?:rm|unlink|shred)\b")),
    ("deletes what the source does not have", re.compile(r"\brsync\b.*--(?:del\b|delete)|\brclone\s+(?:sync|purge|delete)\b")),
    ("deletes files that are not in Git", re.compile(r"\bgit\b[^|;&\n]*\s(?:clean|worktree\s+remove)\b|\bcargo\b[^|;&\n]*\sclean\b")),
    ("deletes a folder with its contents", re.compile(
        r"\brmtree\b|\bTemporaryDirectory\b|\bremove_dir_all\b|\bremove_all\s*\(|\brmSync\b|\brimraf\b|\brm_rf\b"
        r"|\bREMOVE_RECURSE\b|-E\s+(?:rm\s+-\w*[rR]|remove_directory)\b|\btempfile::(?:tempdir|TempDir|Builder)\b|\bfs(?:\.promises)?\.rm\("
        r"|\bremove_tree\b|--force-clean\b|\brm(?:Sync)?\s*\(.*\brecursive\b")),
    ("deletes with options from a variable", re.compile(
        RM + r"""[^;&|\n]*\[[@*]\]|["']?\$\{?\w+\}?["']?\s+-(?:[rR][fF]|[fF][rR])\b""")),
    ("deletes by pattern, or a name without quotes", re.compile(RM + r"""(?=[^;&|\n#]*(?:\s[^\s"']*[*?]|\s[$`]|"[^\s"']*\*|\*"))""")),
]
SCRIPTS = {".sh", ".bash", ".zsh", ".fish", ".py", ".rs", ".cpp", ".hpp", ".c", ".h", ".mjs", ".js", ".cmake",
           ".yml", ".yaml", ".in", ".toml", ".install", ".nix", ".mk"}
NAMES = {"PKGBUILD", "Makefile", "justfile", "CMakeLists.txt"}
COMMENT = {".rs": "//", ".cpp": "//", ".hpp": "//", ".c": "//", ".h": "//", ".mjs": "//", ".js": "//"}


def findings(text, suffix):
    marker = COMMENT.get(suffix, "#")
    # A command may go on over several lines, a comment may not.
    for match in re.finditer(rf"[ \t]*{re.escape(marker)}[^\n]*|(?:[^\n]*\\\n)*[^\n]*", text):
        line = match[0].replace("\\\n", " ")
        if not line.strip() or line.lstrip().startswith(marker):
            continue
        for reason, rule in RULES:
            if rule.search(line):
                yield text.count("\n", 0, match.start()) + 1, reason, line.strip()
                break


def is_script(path):
    if path.suffix in SCRIPTS or path.name in NAMES:
        return True
    try:
        with path.open("rb") as file:
            return file.read(2) == b"#!"
    except OSError:
        return False


BAD = """rm -rf "$x"
rm -r x
rm -fr -- "$x"
rm -f -r "$x"
rm --recursive x
rm "$x" -rf
/usr/bin/rm -Rf x
sudo rm -rf x
trap 'rm -rf "$P"' EXIT
x && rm -rf y
$(rm -rf y)
command rm -rf y
  rm --force --recursive x
rm -f \\\n  -r x
find . -name x -delete
find . -exec rm {} +
find . -type f | xargs rm
ls | xargs -0 rm -f
rsync -a --delete a/ b/
git clean -fdx
git -C x clean -f
shutil.rmtree(x)
with tempfile.TemporaryDirectory() as x:
std::fs::remove_dir_all(&x).ok();
std::filesystem::remove_all(x);
file(REMOVE_RECURSE x)
cmake -E rm -rf x
fs.rmSync(x, {recursive: true})
rm -f $x
rm -f "$x"*
rm -f logs/*
rm -f *.log
subprocess.run("rm -rf x", shell=True)
subprocess.run(["rm", "-rf", x])
\\rm -rf "$x"
rm -f "$x"/*
rm -f -- "$x"/*.json
rm "${options[@]}" -- "$x"
"$RM" -rf x
rm -f `ls`
await rm(x, { recursive: true, force: true })
git worktree remove --force x
cargo clean
flatpak-builder --force-clean x y.yml
find . -exec sh -c 'rm -f "$1"' _ {} +
find . -print0 | while read -r -d '' f; do rm -f "$f"; done
perl -MFile::Path -e 'remove_tree("x")'
# a comment that ends with \\\nrm -rf x""".split("\n")
GOOD = """rm -f -- "$x"
rm "$FLATPAK_DEST/libexec/framegen-vulkan/fgvk-cli"
rmdir -- "$x"
own_folder_remove "$x"
git rm -q file
transform -r x
fs::remove_file(&x)
drmSyncobjDestroy(w->drm, handle);
farm -rf
echo confirm -r""".split("\n")


def self_test():
    lines, joined = [], ""
    for line in BAD:
        joined += line
        if line.endswith("\\"):
            joined += "\n"
            continue
        lines.append(joined)
        joined = ""
    missed = [line for line in lines if not list(findings(line, ".sh"))]
    wrong = [line for line in GOOD if list(findings(line, ".sh"))]
    for line in missed:
        print("NOT FOUND:", line)
    for line in wrong:
        print("WRONGLY REJECTED:", line)
    print(f"check-deletes: finds {len(lines) - len(missed)} of {len(lines)} bad forms, "
          f"accepts {len(GOOD) - len(wrong)} of {len(GOOD)} good ones")
    return bool(missed or wrong)


def main(arguments):
    if arguments == ["--test"]:
        return self_test()
    if arguments:
        paths = [Path(argument).resolve() for argument in arguments]
    else:
        listed = subprocess.run(["git", "-C", ROOT, "ls-files", "-z", "--cached", "--others", "--exclude-standard",
                                 "--", ".", ":!Testing", ":!vkd3d-proton"], capture_output=True, text=True, check=True).stdout
        paths = [ROOT / name for name in listed.split("\0") if name]
    checked, bad = 0, 0
    for path in paths:
        if path == Path(__file__).resolve() or path.is_symlink() or not path.is_file() or not is_script(path):
            continue
        checked += 1
        for number, reason, line in findings(path.read_text(errors="replace"), path.suffix):
            bad += 1
            shown = path.relative_to(ROOT) if path.is_relative_to(ROOT) else path
            print(f"{shown}:{number}: {reason}: {line[:140]}")
    print(f"check-deletes: {checked} files, {bad} forbidden")
    return bool(bad)


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
