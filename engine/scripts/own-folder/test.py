#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-only
# Copyright (C) 2026 Vyrolian
"""test.py BINARY: tries to trick own-folder into deleting the wrong files.

Everything happens in a sandbox with its own empty file systems in memory. The
real home folder does not exist in there, and the files that must survive are
made up. When the sandbox ends, its memory is gone, so nothing is cleaned up.
"""
import ctypes, os, shutil, subprocess, sys, time

INSIDE = "/inside.py"


def outside(binary):
    command = ["bwrap", "--unshare-all", "--die-with-parent", "--new-session", "--clearenv",
               "--setenv", "PATH", "/usr/bin", "--setenv", "FGVK_IN_SANDBOX", "1",
               "--uid", "1000", "--gid", "1000",
               "--ro-bind", "/usr", "/usr", "--symlink", "usr/bin", "/bin",
               "--symlink", "usr/lib", "/lib", "--symlink", "usr/lib64" if os.path.isdir("/usr/lib64") else "usr/lib", "/lib64",
               "--proc", "/proc", "--dev", "/dev", "--tmpfs", "/work", "--tmpfs", "/victims",
               "--ro-bind", os.path.realpath(binary), "/own-folder",
               "--ro-bind", os.path.realpath(__file__), INSIDE,
               # A name space of its own, in which the test may mount its made-up folders.
               "/usr/bin/unshare", "--user", "--map-current-user", "--keep-caps", "--mount",
               "/usr/bin/python3", "-I", INSIDE]
    return subprocess.run(command, stdin=subprocess.DEVNULL).returncode


libc = ctypes.CDLL(None, use_errno=True)
results = []


def mount(source, target, kind=None, flags=0):
    if libc.mount(source.encode(), target.encode(), kind and kind.encode(), flags, None):
        raise OSError(ctypes.get_errno(), "mount " + target)


BIND = 4096


def tool(*words):
    return subprocess.run(["/own-folder", *words], capture_output=True)


def make(parent="/work"):
    done = tool("make", parent, "test")
    assert done.returncode == 0, done.stderr
    return done.stdout.decode().rstrip("\n")


def tree(root):
    """Every file below, with its contents."""
    found = {}
    for folder, folders, files in os.walk(root):
        for name in folders + files:
            path = os.path.join(folder, name)
            if os.path.islink(path):
                found[path] = os.readlink(path)
            elif os.path.isfile(path):
                found[path] = open(path, "rb").read()
            else:
                found[path] = None
    return found


def home(at):
    """A made-up home folder."""
    for name in (".config/fish/config.fish", ".config/app/settings", "Documents/letter.txt", ".bashrc"):
        path = os.path.join(at, name)
        os.makedirs(os.path.dirname(path), exist_ok=True)
        open(path, "w").write("precious " + name)
    return at


def check(label, good, more=""):
    results.append(good)
    print(("ok      " if good else "FAILED  ") + label, more)


def private_left():
    return [name for name in os.listdir("/work") if name.startswith(".own-folder-private")]


def refuses(label, folder, victims, path=None):
    """The tool has to refuse, and nothing at all may be gone."""
    before, inside = tree(victims), tree(folder)
    done = tool("remove", path or folder)
    good = done.returncode != 0 and tree(victims) == before and tree(folder) == inside
    check(label, good and not private_left(), done.stderr.decode(errors="replace").strip()[-110:])


def inside():
    assert os.environ.get("FGVK_IN_SANDBOX") == "1" and not os.path.exists("/home"), "not in the sandbox"
    for line in open("/proc/self/mountinfo"):
        point, options = line.split()[4:6]
        kind = line.split(" - ")[1].split()[0]
        assert kind in ("tmpfs", "proc", "devpts", "mqueue") or options.startswith("ro") or point.startswith("/dev/"), line

    victims = home("/victims/home")
    time.sleep(0.02)

    # What it is for: an ordinary work folder, with every kind of name and entry.
    folder = make()
    os.makedirs(folder + "/a/b/c")
    for name in ("plain", "-rf", "with space", "new\nline", "*", "~", "$HOME", "a/b/c/deep", "a/.hidden"):
        open(f"{folder}/{name}", "w").write("x")
    open(os.fsencode(folder) + b"/not-utf8-\xff", "w").write("x")
    os.symlink(victims, folder + "/link-to-home")
    os.symlink(victims + "/.bashrc", folder + "/a/link-to-file")
    os.symlink("/", folder + "/a/b/link-to-root")
    os.symlink("nowhere", folder + "/dangling")
    os.mkfifo(folder + "/pipe")
    before, sibling = tree(victims), "/work/sibling"
    open(sibling, "w").write("precious")
    done = tool("remove", folder)
    check("deletes its own folder, links are not followed",
          done.returncode == 0 and not os.path.lexists(folder) and tree(victims) == before and os.path.exists(sibling) and not private_left(),
          done.stderr.decode())

    # The accident of 25 December 2026, and its relatives.
    folder = make()
    os.makedirs(folder + "/run/doc/by-app/x/home")
    open(folder + "/a-first", "w").write("x")
    mount(victims, folder + "/run/doc/by-app/x/home", flags=BIND)
    refuses("home mounted deep below the work folder", folder, victims)
    folder = make()
    os.mkdir(folder + "/m")
    mount("none", folder + "/m", "tmpfs")
    home(folder + "/m")
    refuses("another file system mounted below", folder, victims)
    folder = make()
    open(folder + "/f", "w")
    mount(victims + "/.bashrc", folder + "/f", flags=BIND)
    refuses("a single file mounted over a file", folder, victims)
    same = home("/work/same-file-system-home")
    time.sleep(0.02)
    folder = make()
    os.mkdir(folder + "/m")
    mount(same, folder + "/m", flags=BIND)
    refuses("home from the same file system mounted below", folder, same)

    # Older files that got in without a mount.
    folder = make()
    os.rename(same + "/Documents", folder + "/Documents")
    refuses("an older folder moved into the work folder", folder, folder)
    folder = make()
    os.link(same + "/.bashrc", folder + "/hard-link")
    refuses("a hard link to an older file", folder, same)

    # Folders that the tool did not make.
    refuses("a home folder", victims, victims)
    folder = make()
    shutil.copy(folder + "/.own-folder", victims + "/.own-folder")
    refuses("a home folder with a copied record", victims, victims)
    fake = make()
    os.rename(fake + "/.own-folder", "/work/record")
    refuses("a work folder without its record", fake, fake)
    os.symlink("/victims/home/.bashrc", fake + "/.own-folder")
    refuses("a record that is a link", fake, victims)
    folder = make()
    os.symlink(folder, "/work/link")
    refuses("a link to a work folder", folder, folder, "/work/link")
    os.symlink("/work", "/victims/parent-link")
    refuses("a path through a link", folder, folder, "/victims/parent-link/" + os.path.basename(folder))
    for path in ("", "/", "//", ".", "..", "/work", "/work/", folder + "/", folder + "/.", folder + "/..", "/work/../victims/home",
                 os.path.basename(folder), folder + "/*", "/victims", "/usr", "~", "$P"):
        refuses("remove " + repr(path.replace(folder, "FOLDER")), folder, victims, path or " ")
    check("no argument, or an empty one", tool("remove").returncode != 0 and tool("remove", "").returncode != 0 and tool().returncode != 0
          and tool("remove", folder, "/victims").returncode != 0 and os.path.exists(folder) and tree(victims) != {})
    os.mkdir(folder + "/z")
    mount("none", folder + "/z", "tmpfs", 0)
    refuses("an empty mount", folder, victims)

    # Another program swaps files at the worst moment, again and again.
    swapped = home("/work/swap-home")
    precious = swapped + "/.config/fish/config.fish"
    original = os.stat(precious).st_ino
    time.sleep(0.02)
    hits = lost = rounds = 0
    swapper = subprocess.Popen(["/usr/bin/python3", "-I", INSIDE, "swap", precious],
                               stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)

    def tell(line):
        swapper.stdin.write(line + "\n")
        swapper.stdin.flush()
        assert swapper.stdout.readline() == "done\n"

    end = time.time() + 10
    while time.time() < end and not lost:
        rounds += 1
        folder = make()
        for name in range(30):
            open(f"{folder}/{name}", "w").write("mine")
        tell(folder)
        done = tool("remove", folder)
        # The other program has to hold still before anyone counts.
        tell("")
        hits += done.returncode != 0
        found = [path for path in tree("/work") if not os.path.islink(path) and os.lstat(path).st_ino == original]
        if len(found) != 1 or open(found[0]).read() != "precious .config/fish/config.fish":
            lost += 1
            print("        lost after:", done.returncode, done.stderr.decode().strip(), found)
        elif found[0] != precious:
            os.rename(found[0], precious)
    swapper.stdin.close()
    swapper.wait()
    check("a precious file swapped in while it deletes", lost == 0 and hits > 0,
          f"{rounds} rounds, refused in {hits}, lost {lost}")
    print(f"{sum(results)} of {len(results)} passed")
    return 0 if all(results) else 1


def swap(precious):
    """Exchanges the precious file with files in the work folder, without pause."""
    folder, number = "", 0
    os.set_blocking(0, False)
    while True:
        try:
            line = os.read(0, 65536)
            if line == b"":
                return
            folder = line.decode().rstrip("\n")
            print("done", flush=True)
        except BlockingIOError:
            pass
        if folder:
            number = (number + 1) % 30
            for _ in range(2):
                libc.renameat2(-100, precious.encode(), -100, f"{folder}/{number}".encode(), 2)


if __name__ == "__main__":
    if len(sys.argv) == 3 and sys.argv[1] == "swap":
        swap(sys.argv[2])
    elif __file__ == INSIDE and len(sys.argv) == 1:
        sys.exit(inside())
    else:
        sys.exit(outside(sys.argv[1]))
