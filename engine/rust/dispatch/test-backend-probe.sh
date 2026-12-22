#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-only
# Copyright (C) 2026 Vyrolian
set -euo pipefail
if [[ $# != 3 ]]; then
    echo "usage: $0 ENGINE_SOURCE ENGINE_BUILD VULKAN_INCLUDE" >&2
    exit 2
fi
here=$(cd "$(dirname "$0")" && pwd)
out="$here/../target/release/examples"
mkdir -p "$out"
bridge="$out/libfgvk_backend_probe.so"
"${CXX:-c++}" -std=c++23 -m64 -O2 -fPIC -shared -fvisibility=hidden \
    -Wl,-z,defs -Wl,--exclude-libs,ALL -I"$1/fgvk-backend/include" \
    -I"$1/fgvk-common/include" -I"$3" "$here/bridge/attached.cpp" \
    "$2/fgvk-backend/libfgvk-backend.a" "$2/fgvk-common/libfgvk-common.a" \
    -ldl -pthread -o "$bridge"
if readelf -d "$bridge" | grep -F 'libvulkan'; then
    echo 'framegen-vulkan: unexpected loader dependency in attached bridge' >&2
    exit 1
fi
CARGO_TARGET_DIR="$here/../target" cargo build --manifest-path "$here/Cargo.toml" \
    --release --offline --locked --features driver-probe,backend-probe --example backend-probe
unset VK_LAYER_PATH VK_ADD_LAYER_PATH VK_LOADER_LAYERS_ENABLE
export VK_LOADER_LAYERS_DISABLE='~implicit~' VK_INSTANCE_LAYERS=VK_LAYER_KHRONOS_validation
export VK_LOADER_DEBUG=layer VK_LAYER_VALIDATE_SYNC=1
log="$out/backend-probe.log"
timeout 60s "$out/backend-probe" "$bridge" >"$log" 2>&1 || {
    tail -30 "$log" >&2
    exit 1
}
if grep -E 'SYNC-HAZARD|VUID-|Validation (Error|Warning)|Vulkan Loader.*ERROR|Inserted device layer "VK_LAYER_FGVK_render"' "$log"; then
    exit 1
fi
grep -F 'Inserted device layer "VK_LAYER_KHRONOS_validation"' "$log"
grep -F 'framegen-vulkan: attached probe passed' "$log"
