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

source "$root/engine/scripts/own-folder.sh"
own_folder_make work "${TMPDIR:-/tmp}" fgvk-sandbox
trap 'own_folder_remove "$work"' EXIT

# The history, and then the files as they are now: with changes that are not
# committed yet, and without files that were removed.
git clone --quiet --no-hardlinks --no-checkout "$root" "$work/repo"
git -C "$work/repo" reset --quiet
git -C "$root" ls-files -z --cached --others --exclude-standard -- . ':!Testing' ':!vkd3d-proton' |
    (cd "$root" && xargs -0 sh -c 'for name; do [ ! -e "$name" ] || printf "%s\0" "$name"; done' sh) |
    tar -C "$root" --no-recursion --null --files-from=- -cf - | tar -C "$work/repo" -xf -
# The same files are tracked as in the checkout.
git -C "$work/repo" add --update
git -C "$root" diff --cached --name-only --diff-filter=ACMR -z |
    git -C "$work/repo" -c advice.addEmptyPathspec=false add --pathspec-from-file=- --pathspec-file-nul

arguments=(--unshare-all --die-with-parent --new-session --clearenv
    --setenv PATH /usr/bin --setenv HOME /home/sandbox --setenv LANG C.UTF-8 --setenv TERM dumb
    --setenv FGVK_IN_SANDBOX 1 --ro-bind /usr /usr --ro-bind /etc /etc --proc /proc --dev /dev
    --tmpfs /tmp --tmpfs /home --dir /home/sandbox --bind "$work/repo" /repo --chdir /repo)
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
headers="$root/engine/build/vulkan-headers"
[[ ! -d "$headers" ]] || arguments+=(--ro-bind "$headers" /repo/engine/build/vulkan-headers)

bwrap "${arguments[@]}" /usr/bin/python3 -I /repo/scripts/sandbox-check.py "$@" </dev/null
