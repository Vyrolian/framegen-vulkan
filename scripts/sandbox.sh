#!/usr/bin/env bash
# Runs a command on a throwaway copy of this checkout, for anything that deletes,
# moves or overwrites files, or that starts programs which do.
#
#   scripts/sandbox.sh COMMAND [ARGUMENT...]      starts in the copy, at /repo
#
# Inside, the real home folder does not exist. The system is read-only, and there
# is no network, no desktop session and no D-Bus through which a program outside
# could be asked to do something. Only the copy and a folder in memory can be
# written to. The command does not start if that is not so.
set -euo pipefail

root="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd -P)"
(($# > 0)) || { sed -n '2,11s/^# \{0,1\}//p' "${BASH_SOURCE[0]}" >&2; exit 2; }
command -v bwrap >/dev/null || { echo "bwrap not found; install bubblewrap" >&2; exit 1; }

# Build the copy in private memory. A file from another mount cannot be
# renamed into it. No cleanup command runs on the host.
objects="$(git -C "$root" rev-parse --path-format=absolute --git-path objects)"
head="$(git -C "$root" rev-parse HEAD)"
branch="$(git -C "$root" symbolic-ref --short -q HEAD || echo detached)"

arguments=(--unshare-all --die-with-parent --new-session --clearenv
    --setenv PATH /usr/bin --setenv HOME /home/sandbox --setenv LANG C.UTF-8 --setenv TERM dumb
    --setenv FGVK_IN_SANDBOX 1 --ro-bind /usr /usr --ro-bind /etc /etc --proc /proc --dev /dev
    --tmpfs /tmp --tmpfs /home --dir /home/sandbox --tmpfs /repo --chdir /repo
    --ro-bind "$objects" /objects
    --file 3 /tmp/fgvk-staged)
for name in bin lib lib64 sbin; do
    if [[ -L "/$name" ]]; then
        arguments+=(--symlink "$(readlink "/$name")" "/$name")
    elif [[ -d "/$name" ]]; then
        arguments+=(--ro-bind "/$name" "/$name")
    fi
done
# Compilers and downloaded crates, read-only and without Cargo's credentials.
[[ ! -d "${RUSTUP_HOME:-$HOME/.rustup}" ]] ||
    arguments+=(--ro-bind "${RUSTUP_HOME:-$HOME/.rustup}" /rustup --setenv RUSTUP_HOME /rustup)
[[ ! -d "${CARGO_HOME:-$HOME/.cargo}/registry" ]] ||
    arguments+=(--dir /cargo --ro-bind "${CARGO_HOME:-$HOME/.cargo}/registry" /cargo/registry
        --setenv CARGO_HOME /cargo --setenv CARGO_NET_OFFLINE true)
# Optional verifier. Its toolchain link points into the original home, so
# expose the installed components separately and link to the read-only compiler.
kani="${KANI_HOME:-$HOME/.kani}"
bins="${CARGO_HOME:-$HOME/.cargo}/bin"
if [[ -x "$bins/cargo-kani" && -x "$bins/kani" && -d "$kani" ]]; then
    arguments+=(--dir /verifier --ro-bind "$bins/cargo-kani" /verifier/cargo-kani
        --ro-bind "$bins/kani" /verifier/kani --setenv PATH /usr/bin:/verifier
        --setenv KANI_HOME /verifier)
    for version in "$kani"/kani-*; do
        [[ -f "$version/rust-toolchain-version" ]] || continue
        base="/verifier/${version##*/}"
        arguments+=(--dir "$base")
        for part in bin lib library no_core playback scripts rust-toolchain-version rustc-version; do
            [[ ! -e "$version/$part" ]] || arguments+=(--ro-bind "$version/$part" "$base/$part")
        done
        compiler="$(< "$version/rust-toolchain-version")"
        arguments+=(--symlink "/rustup/toolchains/$compiler" "$base/toolchain")
    done
fi
if [[ -n "${Z3:-}" && -f "$Z3" && -x "$Z3" ]]; then
    arguments+=(--ro-bind "$Z3" /z3 --setenv Z3 /z3)
fi
headers="$root/engine/build/vulkan-headers"
[[ ! -d "$headers" ]] || arguments+=(--ro-bind "$headers" /repo/engine/build/vulkan-headers)

git -C "$root" ls-files -z --cached --others --exclude-standard -- . ':!Testing' ':!vkd3d-proton' |
    (cd "$root" && xargs -0 sh -c 'for name; do [ ! -e "$name" ] && [ ! -L "$name" ] || printf "%s\0" "$name"; done' sh) |
    tar -C "$root" --no-recursion --null --files-from=- -cf - |
    bwrap "${arguments[@]}" /usr/bin/bash -euc '
        tar -xf -
        exec </dev/null
        git init -q --initial-branch="$1"
        echo /objects > .git/objects/info/alternates
        git update-ref HEAD "$2"
        git read-tree HEAD
        git add --update
        if [[ -s /tmp/fgvk-staged ]]; then
            git add --pathspec-from-file=/tmp/fgvk-staged --pathspec-file-nul
        fi
        shift 2
        exec /usr/bin/python3 -I /repo/scripts/sandbox-check.py "$@"
    ' sandbox "$branch" "$head" "$@" 3< <(git -C "$root" diff --cached --name-only --diff-filter=ACMR -z)
