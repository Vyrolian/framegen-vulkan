#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-only
# Copyright (C) 2026 Vyrolian
set -euo pipefail
usage() {
    echo "usage: $0 ENGINE_SOURCE ENGINE_BUILD VULKAN_INCLUDE [--extended] [--lossless PATH] [--lossless-fp16 PATH]" >&2
    exit 2
}
(( $# >= 3 )) || usage
source_dir=$1
build_dir=$2
headers=$3
shift 3
cases=(sdr)
dll_fp16=
dll=
while (( $# )); do
    case $1 in
        --extended) cases+=(sdr-fp16 sdr-high scrgb hdr10); shift ;;
        --lossless-fp16)
            [[ $# -ge 2 && -z $dll_fp16 && $2 = /* && -f $2 && -r $2 ]] || usage
            dll_fp16=$2
            shift 2
            ;;
        --lossless)
            [[ $# -ge 2 && -z $dll && $2 = /* && -f $2 && -r $2 ]] || usage
            dll=$2
            shift 2
            ;;
        *) usage ;;
    esac
done
here=$(cd "$(dirname "$0")" && pwd)
out="$here/../target/release/examples"
mkdir -p "$out"
bridge="$out/libfgvk_backend_probe.so"
"${CXX:-c++}" -std=c++23 -m64 -O2 -fPIC -shared -fvisibility=hidden \
    -Wl,-z,defs -Wl,--exclude-libs,ALL -I"$source_dir/fgvk-backend/include" \
    -I"$source_dir/fgvk-common/include" -I"$headers" "$here/bridge/attached.cpp" \
    "$build_dir/fgvk-backend/libfgvk-backend.a" "$build_dir/fgvk-common/libfgvk-common.a" \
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
run_probe() {
    local log="$out/backend-probe-$1.log"
    if [[ $1 == sdr ]]; then
        log="$out/backend-probe.log"
    fi
    timeout 60s "$out/backend-probe" "$bridge" "$@" >"$log" 2>&1 || {
        tail -30 "$log" >&2
        exit 1
    }
    if grep -E 'SYNC-HAZARD|VUID-|Validation (Error|Warning)|Vulkan Loader.*ERROR|Inserted device layer "VK_LAYER_FGVK_render"' "$log"; then
        exit 1
    fi
    grep -F 'Inserted device layer "VK_LAYER_KHRONOS_validation"' "$log"
    if [[ $1 == lossless* ]]; then
        grep -F "framegen-vulkan: $1 absolute RGBA error max=" "$log"
        grep -Fx "framegen-vulkan: $1 repeat matched 1105920 pixels" "$log"
        grep -Fx "framegen-vulkan: attached probe passed, 36 generated outputs, 2211840 pixels, case=$1" "$log"
    else
        grep -Fx "framegen-vulkan: attached probe passed, 18 generated outputs, 1105920 pixels, case=$1" "$log"
    fi
    if [[ $1 == sdr ]]; then
        grep -Fx 'framegen-vulkan: missing DLL rejected' "$log"
    fi
}
for probe in "${cases[@]}"; do
    run_probe "$probe"
done
if [[ -n $dll ]]; then
    run_probe lossless "$dll"
fi
if [[ -n $dll_fp16 ]]; then
    run_probe lossless-fp16 "$dll_fp16"
fi
