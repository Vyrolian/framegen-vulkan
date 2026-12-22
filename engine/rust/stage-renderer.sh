#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-only
# Copyright (C) 2026 Vyrolian
set -euo pipefail
if (( $# != 3 )); then
    echo "usage: $0 ENGINE_SOURCE ENGINE_BUILD VULKAN_INCLUDE" >&2
    exit 2
fi
here=$(cd "$(dirname "$0")" && pwd -P)
export CARGO_TARGET_DIR="$here/target"
prefix="$CARGO_TARGET_DIR/attached"
export FGVK_ATTACHED_ADAPTER="$prefix/lib/libfgvk_attached.so"
# Both backends must run the same optical flow shaders.
export FGVK_FLOW_SHADERS="$(cd "$1" && pwd -P)/fgvk-backend/src/shaders/optical_flow"
mkdir -p "$CARGO_TARGET_DIR"
build=$(mktemp -d "$CARGO_TARGET_DIR/stage.XXXXXXXX")
trap 'rm -rf -- "$build"' EXIT
"$here/dispatch/build-adapter.sh" "$@" "$build/libfgvk_attached.so"
cargo build --manifest-path "$here/Cargo.toml" --offline --locked --release -p fgvk-layer
install -Dm755 "$build/libfgvk_attached.so" "$FGVK_ATTACHED_ADAPTER"
install -Dm755 "$CARGO_TARGET_DIR/release/libfgvk_rust.so" "$prefix/lib/libfgvk_rust.so"
install -Dm644 "$here/layer/VkLayer_FGVK_rust.json" "$prefix/share/framegen-vulkan/rust/implicit_layer.d/VkLayer_FGVK_rust.json"
install -Dm755 "$here/../scripts/fgvk-launch" "$prefix/libexec/framegen-vulkan/fgvk-launch"
echo "framegen-vulkan: staged 64-bit renderer in $prefix"
