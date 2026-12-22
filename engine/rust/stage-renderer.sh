#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-only
# Copyright (C) 2026 Vyrolian
# Stage a 64-bit development build for run and test-launcher.sh, next to an
# installed release.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd -P)
export CARGO_TARGET_DIR="$here/target"
export FGVK_LAYER_NAME=VK_LAYER_FGVK_rust
FGVK_BUILD_FINGERPRINT=$(git -C "$here" describe --always --dirty --abbrev=12 --exclude='*' 2>/dev/null || echo local)
export FGVK_BUILD_FINGERPRINT
prefix="$CARGO_TARGET_DIR/attached"
cargo build --manifest-path "$here/Cargo.toml" --offline --locked --release -p fgvk-layer
install -Dm755 "$CARGO_TARGET_DIR/release/libfgvk_rust.so" "$prefix/lib/libfgvk_rust.so"
install -Dm644 "$here/layer/VkLayer_FGVK_rust.json" "$prefix/share/framegen-vulkan/rust/implicit_layer.d/VkLayer_FGVK_rust.json"
install -Dm755 "$here/../scripts/fgvk-launch" "$prefix/libexec/framegen-vulkan/fgvk-launch"
echo "framegen-vulkan: staged 64-bit renderer in $prefix"
