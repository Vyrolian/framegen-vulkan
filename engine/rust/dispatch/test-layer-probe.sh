#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-only
# Copyright (C) 2026 Vyrolian
# Opt-in Linux 64-bit hardware test. No installation or surface creation.
set -euo pipefail
cd "$(dirname "$0")/.."
export CARGO_TARGET_DIR="$PWD/target"
build=(cargo build --offline --locked --release -p fgvk-dispatch)
"${build[@]}" --features layer-probe --example probe-layer
"${build[@]}" --features driver-probe --example queue-probe
out="$CARGO_TARGET_DIR/release/examples"
probe=VK_LAYER_FGVK_rust_probe
validation=VK_LAYER_KHRONOS_validation
if readelf -d "$out/libprobe_layer.so" | grep 'NEEDED.*libvulkan'; then
    echo 'framegen-vulkan: unexpected Vulkan loader dependency in probe layer' >&2
    exit 1
fi
cp dispatch/examples/probe-layer/VkLayer_FGVK_rust_probe.json "$out/"
unset VK_LAYER_PATH VK_LOADER_LAYERS_ENABLE
export VK_ADD_LAYER_PATH="$out" VK_LOADER_LAYERS_DISABLE='~implicit~'
export VK_LOADER_DEBUG=layer VK_LAYER_VALIDATE_SYNC=1

check_count() {
    local count
    count=$(grep -cE "$1" "$log" || true)
    if [[ $count != "$2" ]]; then
        echo "framegen-vulkan: expected $2 matches for $1, found $count in $log" >&2
        exit 1
    fi
}

for order in "$probe:$validation" "$validation:$probe"; do
    for mode in layer reuse; do
        log="$out/${order%%:*}-$mode.log"
        echo "framegen-vulkan: testing $mode with $order"
        VK_INSTANCE_LAYERS="$order" timeout 20s "$out/queue-probe" "--$mode" >"$log" 2>&1 || {
            tail -n 40 "$log" >&2
            exit 1
        }
        check_count 'SYNC-HAZARD|VUID-|Validation (Error|Warning)|Vulkan Loader.*ERROR|Inserted device layer "VK_LAYER_FGVK_render"' 0
        if [[ $mode == layer ]]; then
            instances=2
            devices=3
            check_count 'probe queues application=1 .* timeline=true' 3
            check_count 'client instances=2 devices=3 queue_checks=4' 1
        else
            instances=1
            devices=1
            check_count 'reuse copies=6 pixels=24576 releases=3,2,2' 1
        fi
        for action in create destroy; do
            check_count "probe instance $action" "$instances"
            check_count "probe device $action" "$devices"
        done
        for name in "$probe" "$validation"; do
            check_count "Inserted device layer \"$name\"" "$devices"
        done
        # The loader lists the layers in call order after building each chain.
        actual=$(awk '/^\[Vulkan Loader\] LAYER: +VK_LAYER_/ { print $NF; if (++n == 2) exit }' "$log" | paste -sd :)
        if [[ $actual != "$order" ]]; then
            echo "framegen-vulkan: unexpected layer order $actual in $log" >&2
            exit 1
        fi
        grep -E 'framegen-vulkan: (probe queues|client instances|reuse copies)' "$log"
    done
done
