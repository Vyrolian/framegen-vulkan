#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-only
# Copyright (C) 2026 Vyrolian
# Build the renderer for one architecture and install it below PREFIX. The
# native and Flatpak packages both use this. The same commit, compilers and
# Cargo.lock give the same bytes, wherever the checkout is.
set -euo pipefail
if (( $# != 4 )) || [[ $2 != 64 && $2 != 32 ]]; then
    echo "usage: $0 PREFIX 64|32 LIBDIR INSTALLED_PREFIX|relative" >&2
    exit 2
fi
prefix=$1 bits=$2 libdir=$3 installed=$4
here=$(cd "$(dirname "$0")" && pwd -P)
engine=$(dirname "$here")
root=$(dirname "$engine")
target=${CARGO_TARGET_DIR:-$here/target/package}
case $bits in
    64) triple=x86_64-unknown-linux-gnu suffix= ;;
    32) triple=i686-unknown-linux-gnu suffix=.x86 ;;
esac

# The commit that last changed engine/, and a digest of any local change.
fingerprint=$(<"$engine/VERSION")
if commit=$(git -C "$engine" log -1 --format=%H -- . 2>/dev/null) && [[ -n $commit ]]; then
    fingerprint=${commit:0:12}
    changes=$(git -C "$engine" status --porcelain --untracked-files=normal -- .)
    if [[ -n $changes ]]; then
        digest=$({ git -C "$engine" diff --binary HEAD -- .; echo "$changes"; } | sha256sum)
        fingerprint+=.dirty.${digest:0:8}
    fi
fi
export FGVK_BUILD_FINGERPRINT=$fingerprint
unset FGVK_FLOW_SHADERS FGVK_LAYER_NAME FGVK_RUST_TEST_ADAPTER

# No path of this computer may reach the binaries.
separator=$'\x1f'
flags="--remap-path-prefix=$root=."
flags+="$separator--remap-path-prefix=${CARGO_HOME:-$HOME/.cargo}=cargo-home"
flags+="$separator--remap-path-prefix=$(rustc --print sysroot)=rust-sysroot"
flags+="$separator--remap-path-prefix=$target=target"
[[ -z ${RUSTFLAGS:-} ]] || flags="${RUSTFLAGS// /$separator}$separator$flags"
export CARGO_ENCODED_RUSTFLAGS=$flags
packages=(-p fgvk-layer)
(( bits == 32 )) || packages+=(-p fgvk-cli)
cargo build --manifest-path "$here/Cargo.toml" --target-dir "$target" --target "$triple" \
    --release --locked "${packages[@]}"

library=$prefix/$libdir/libfgvk-render.so
install -Dm755 "$target/$triple/release/libfgvk_rust.so" "$library"
strip --strip-unneeded "$library"
if (( bits == 64 )); then
    install -Dm755 "$target/$triple/release/fgvk-cli" "$prefix/libexec/framegen-vulkan/fgvk-cli"
    strip --strip-unneeded "$prefix/libexec/framegen-vulkan/fgvk-cli"
fi
# The launcher uses the private folder, so that other layers stay out.
for folder in share share/framegen-vulkan; do
    if [[ $installed == relative ]]; then
        path=../../..
        [[ $folder == share ]] || path+=/..
    else
        path=$installed
    fi
    manifest=$prefix/$folder/vulkan/implicit_layer.d/VkLayer_FGVK_render$suffix.json
    mkdir -p "$(dirname "$manifest")"
    sed -e "s|@LIBRARY@|$path/$libdir/libfgvk-render.so|" -e "s|@BITS@|$bits|" \
        "$here/layer/VkLayer_FGVK_render.json.in" >"$manifest"
    chmod 644 "$manifest"
done
echo "framegen-vulkan: built the $bits-bit renderer, $fingerprint"
