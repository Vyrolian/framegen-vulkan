#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-only
# Copyright (C) 2026 Vyrolian
# Opt-in Linux 64-bit hardware test. Only --wsi creates surfaces.
set -euo pipefail
if (( $# > 1 )) || [[ $# == 1 && $1 != --wsi ]]; then
    echo "usage: $0 [--wsi]" >&2
    exit 2
fi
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

check_chain() {
    local instances=$1 devices=$2 action name actual
    check_count 'SYNC-HAZARD|VUID-|Validation (Error|Warning)|Vulkan Loader.*ERROR|Inserted device layer "VK_LAYER_FGVK_render"' 0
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
}

for order in "$probe:$validation" "$validation:$probe"; do
    for mode in layer reuse; do
        log="$out/${order%%:*}-$mode.log"
        echo "framegen-vulkan: testing $mode with $order"
        VK_INSTANCE_LAYERS="$order" timeout 20s "$out/queue-probe" "--$mode" >"$log" 2>&1 || {
            tail -n 40 "$log" >&2
            exit 1
        }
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
        check_chain "$instances" "$devices"
        grep -E 'framegen-vulkan: (probe queues|client instances|reuse copies)' "$log"
    done
done

if [[ ${1:-} == --wsi ]]; then
    # Keep the compositor's parent environment. Only allow the client to
    # connect to the nested display, with all implicit layers disabled.
    ulimit -c 0
    for order in "$probe:$validation" "$validation:$probe"; do
        for wsi in xcb xlib wayland; do
            log="$out/${order%%:*}-$wsi.log"
            echo "framegen-vulkan: testing $wsi with $order"
            env -u VK_INSTANCE_LAYERS -u VK_LOADER_DEBUG -u VK_ADD_LAYER_PATH \
                timeout -k 4s 25s gamescope --backend headless -W 1280 -H 720 -r 120 --expose-wayland -- \
                env DISABLE_GAMESCOPE_WSI=1 VK_LOADER_DEBUG=layer VK_ADD_LAYER_PATH="$out" \
                VK_LOADER_LAYERS_DISABLE='~implicit~' VK_INSTANCE_LAYERS="$order" \
                bash -ec '
                    if [[ $1 == wayland ]]; then
                        [[ -n $WAYLAND_DISPLAY && $WAYLAND_DISPLAY != "$3" ]]
                        # Give Gamescope time to finish Xwayland startup before
                        # mapping the first native Wayland surface.
                        sleep 0.5
                    else
                        [[ -n $DISPLAY && $DISPLAY != "$2" ]]
                    fi
                    vkcube --wsi "$1" --c 60 --width 320 --height 180 --suppress_popups
                ' probe-client "$wsi" "${DISPLAY:-}" "${WAYLAND_DISPLAY:-}" >"$log" 2>&1 || {
                    tail -n 40 "$log" >&2
                    exit 1
                }
            check_count 'native enumerated=[1-9][0-9]* acquired=60 presented=60$' 1
            created=$(grep -c 'probe swapchain create' "$log" || true)
            if (( created < 1 )); then
                echo "framegen-vulkan: no swapchain in $log" >&2
                exit 1
            fi
            check_count 'probe swapchain destroy' "$created"
            check_chain 1 1
            grep 'framegen-vulkan: native' "$log"
        done
    done
fi
