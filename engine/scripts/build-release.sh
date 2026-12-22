#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-only
# Copyright (C) 2026 Vyrolian
# Build the native release archive of a commit in a container with the exact
# toolchain of release-toolchain.env. The same commit gives the same bytes on
# every computer. Needs git and podman or docker, about 6 GB and a network.
set -euo pipefail
usage() {
    echo "usage: $0 [--commit REF] [OUTPUT_DIRECTORY]"
}
engine=$(cd "$(dirname "$0")/.." && pwd -P)
root=$(dirname "$engine")
ref=HEAD
output=$engine/out
while (( $# )); do
    case $1 in
        -h|--help) usage; exit ;;
        --commit) (( $# > 1 )) || { usage >&2; exit 2; }; ref=$2; shift ;;
        -*) usage >&2; exit 2 ;;
        *) output=$1 ;;
    esac
    shift
done
runner=${FGVK_CONTAINER:-}
for candidate in podman docker; do
    [[ -n $runner ]] || ! command -v "$candidate" >/dev/null || runner=$candidate
done
[[ -n $runner ]] || { echo "framegen-vulkan: needs podman or docker" >&2; exit 1; }
commit=$(git -C "$root" rev-parse --verify "$ref^{commit}")
version=$(git -C "$root" show "$commit:engine/VERSION")
# The commit chooses its own toolchain, not this checkout.
git -C "$root" show "$commit:engine/release-toolchain.env" >/dev/null
set -a
# shellcheck disable=SC1090
source <(git -C "$root" show "$commit:engine/release-toolchain.env")
set +a
# A worktree keeps its objects elsewhere.
objects=$(cd "$root" && cd "$(git rev-parse --git-common-dir)" && pwd -P)
mkdir -p "$output"
output=$(cd "$output" && pwd -P)
echo "framegen-vulkan: building v$version, $commit, in $FGVK_RELEASE_IMAGE"

"$runner" run --rm -i --security-opt label=disable \
    -v "$objects:/repository:ro" -v "$output:/output" \
    -e COMMIT="$commit" -e SNAPSHOT="$FGVK_RELEASE_SNAPSHOT" -e RUST="$FGVK_RELEASE_RUST" \
    -e FGVK_RELEASE_SKIP_TESTS="${FGVK_RELEASE_SKIP_TESTS:-0}" -e OWNER="$(id -u):$(id -g)" \
    -e ROOTLESS="$([[ $runner == podman ]] && echo 1 || echo 0)" \
    "$FGVK_RELEASE_IMAGE" bash -euo pipefail -s <<'INSIDE'
export DEBIAN_FRONTEND=noninteractive LC_ALL=C TZ=UTC
umask 022
# The snapshot service needs certificates, which the image lacks. They do not
# end up in the archive.
apt-get -qq update
apt-get -qq install -y --no-install-recommends ca-certificates >/dev/null
sed -i -E "s|^deb http://[^ ]+|deb https://snapshot.ubuntu.com/ubuntu/$SNAPSHOT|" /etc/apt/sources.list
apt-get -qq -o Acquire::Check-Valid-Until=false update
apt-get -qq install -y --no-install-recommends --allow-downgrades \
    gcc gcc-multilib libc6-dev binutils pkg-config git python3 curl xz-utils file \
    libwayland-dev libxkbcommon-dev libx11-dev libxcb1-dev libgl-dev libegl-dev >/dev/null
export RUSTUP_HOME=/opt/rustup CARGO_HOME=/opt/cargo PATH=/opt/cargo/bin:$PATH
curl -fsSL --proto '=https' https://static.rust-lang.org/rustup/dist/x86_64-unknown-linux-gnu/rustup-init -o /tmp/rustup-init
chmod +x /tmp/rustup-init
# rustup checks the hash of every component it downloads.
/tmp/rustup-init -y --quiet --profile minimal --default-toolchain "$RUST" --target i686-unknown-linux-gnu >/dev/null 2>&1
rustc --version
gcc --version | head -n 1
ld --version | head -n 1
git config --global --add safe.directory '*'
git clone --quiet --no-checkout /repository /build/framegen-vulkan
cd /build/framegen-vulkan
git checkout --quiet --detach "$COMMIT"
archive=framegen-vulkan-v$(<engine/VERSION)-linux.tar.xz
engine/scripts/package-local.sh "/output/$archive"
cd /output
sha256sum "$archive" >"$archive.sha256"
# Docker writes as root, rootless podman as the caller.
[[ $ROOTLESS == 1 ]] || chown "$OWNER" "$archive" "$archive.sha256"
cat "$archive.sha256"
INSIDE
