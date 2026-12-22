#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-only
# Copyright (C) 2026 Vyrolian
# Opt-in Linux 64-bit hardware test. Surface tests require an explicit mode.
set -euo pipefail
mode=${1:-}
client_format=44
case "$mode:$#" in
    --lossless:2|--overlap-lossless:2)
        [[ -r $2 && -f $2 ]] || { echo "framegen-vulkan: expected a local DLL" >&2; exit 2; }
        dll=$(realpath -- "$2") ;;
    --client:2|--client-high:2)
        if [[ $mode == --client-high ]]; then client_format=64; mode=--client; fi
        [[ -x $2 && -f $2 ]] || { echo "framegen-vulkan: expected an executable client" >&2; exit 2; }
        client=$(realpath -- "$2") ;;
    :0|--wsi:1|--generated:1|--live:1|--replace:1|--vulkan12:1|--passes:1|--modes:1|--recovery:1|--fp16:1|--shared:1|--overlap:1) ;;
    *)
        echo "usage: $0 [--wsi|--generated|--live|--replace|--vulkan12|--passes|--modes|--recovery|--shared|--overlap|--overlap-lossless PATH|--fp16|--lossless PATH|--client PATH|--client-high PATH]" >&2
        exit 2 ;;
esac
cd "$(dirname "$0")/.."
export CARGO_TARGET_DIR="$PWD/target"
unset FGVK_RUST_PROBE_VULKAN12 FGVK_RUST_CLIENT FGVK_RUST_TEST_ADAPTER FGVK_RUST_PROBE_GENERATE FGVK_RUST_PROBE_CONFIG FGVK_RUST_PROBE_MODES
if [[ -n $mode && $mode != --wsi ]]; then
    export FGVK_RUST_TEST_ADAPTER="$CARGO_TARGET_DIR/release/examples/libfgvk_backend_probe.so"
    test -f "$FGVK_RUST_TEST_ADAPTER" || {
        echo 'framegen-vulkan: run test-backend-probe.sh first' >&2
        exit 1
    }
fi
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

# Check source groups and the minimum spacing measured just before lower
# presentation. A real stall may cause a restart in any run.
check_batches() {
    local size=$1
    awk -v size="$size" -v test="$wsi" '
        /framegen-vulkan: batch size=/ {
            ++cycles
            delete stat
            for (i = 3; i <= NF; i++) {
                split($i, field, "=")
                stat[field[1]] = field[2] + 0
            }
            failed = test == "batch-failure" && cycles == 1
            head = failed ? 6 : 4
            tail = failed ? 0 : 20
            full = int(head / size) + int(tail / size)
            short = (head % size != 0) + (tail % size != 0)
            dispatched = failed ? 3 : 24
            if (test ~ /^generated/) {
                full = short = 12
                dispatched = 12 * (size + 1)
                if (test == "generated-stream" || test == "generated-overlap") {
                    full = 23
                    short = 1
                    dispatched = 116
                }
                if (test == "generated-reject" && cycles == 1) {
                    full = 11
                    short = 13
                    dispatched = 57
                }
                if (test == "generated-failure" && cycles == 1) {
                    full = short = 1
                    dispatched = 3
                }
            }
            if (stat["size"] != size || (full > 1 && stat["planned"] < 1) ||
                stat["planned"] + stat["restarted"] != full ||
                stat["partial"] != short || stat["dispatched"] != dispatched ||
                stat["min_gap_ns"] < 16666666 ||
                (test == "late" && cycles == 1 && !stat["restarted"])) bad = 1
        }
        END {exit bad || cycles != 2}
    ' "$log" || {
        echo "framegen-vulkan: unexpected worker timing or batch counts in $log" >&2
        exit 1
    }
}

for order in "$probe:$validation" "$validation:$probe"; do
    for control in layer reuse; do
        log="$out/${order%%:*}-$control.log"
        echo "framegen-vulkan: testing $control with $order"
        VK_INSTANCE_LAYERS="$order" timeout 20s "$out/queue-probe" "--$control" >"$log" 2>&1 || {
            tail -n 40 "$log" >&2
            exit 1
        }
        if [[ $control == layer ]]; then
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

if [[ $mode == --client || $mode == --replace || $mode == --vulkan12 || $mode == --modes || $mode == --fp16 || $mode == --lossless ]]; then
    # Both the checked-in KHR client and the optional multi-queue X11 or
    # xdg-shell test clients use the independent route with oldSwapchain.
    if [[ $mode != --client ]]; then
        "${build[@]}" --features driver-probe --example private-probe
        client="$out/private-probe"
    fi
    directory=$(mktemp -d "$out/client.XXXXXXXX")
    printf '%s\n' 'version=2' '[[profile]]' 'name="attached"' 'multiplier=3' \
        'base_fps_cap=40' 'flow_scale=1.0' > "$directory/profile.toml"
    if [[ $mode == --fp16 ]]; then
        echo "allow_fp16=true" >> "$directory/profile.toml"
    elif [[ $mode == --lossless ]]; then
        python3 -c 'import json,sys; print("optical_flow=false\ndll="+json.dumps(sys.argv[1], ensure_ascii=False))' "$dll" >> "$directory/profile.toml"
    fi
    ulimit -c 0
    for order in "$probe:$validation" "$validation:$probe"; do
        log="$out/${order%%:*}-${1#--}.log"
        env -u VK_INSTANCE_LAYERS -u VK_LOADER_DEBUG -u VK_ADD_LAYER_PATH \
            timeout -k 4s 60s gamescope --backend headless -W 1280 -H 720 -r 120 --expose-wayland -- \
            env -u FGVK_RUST_PROBE_PRIVATE -u ALTERNATE -u SINGLE -u NVPRESENT_ENABLE_SMOOTH_MOTION \
            -u FGVK_RUST_PROBE_FAULT -u FGVK_RUST_PROBE_BATCH -u FGVK_RUST_PROBE_WORKER \
            DISABLE_GAMESCOPE_WSI=1 VK_LOADER_LAYERS_DISABLE='~implicit~' VK_ADD_LAYER_PATH="$out" \
            VK_LOADER_DEBUG=layer VK_INSTANCE_LAYERS="$order" VK_LAYER_VALIDATE_SYNC=1 \
            FGVK_RUST_CLIENT="$client" FGVK_CONFIG="$directory/profile.toml" FGVK_PROFILE=attached \
            NO_TIMING=1 BATCH=9 STEPS=1 IDS=1 WAIT=1 REPLACE=1 FMT="$client_format" SPACE=0 bash -ec '
                [[ -n $DISPLAY && $DISPLAY != "$1" ]]
                [[ -n $WAYLAND_DISPLAY && $WAYLAND_DISPLAY != "$2" ]]
                # Allow Xwayland startup to finish before a native window maps.
                sleep 0.5
                if [[ $3 == --vulkan12 ]]; then export FGVK_RUST_PROBE_VULKAN12=1; fi
                if [[ $3 == --modes ]]; then export FGVK_RUST_PROBE_MODES=1; fi
                if [[ $3 != --client ]]; then exec "$FGVK_RUST_CLIENT" "$1"; fi
                exec "$FGVK_RUST_CLIENT" 2
            ' client "${DISPLAY:-}" "${WAYLAND_DISPLAY:-}" "$mode" >"$log" 2>&1 || { tail -40 "$log" >&2; exit 1; }
        check_chain 1 1
        check_count 'old swapchain drained$' 1
        check_count 'retirement failed|provider close failed|lower verification failed|lower verified=' 0
        if [[ $mode != --client ]]; then
            if [[ $mode == --modes ]]; then
                check_count 'switching from FIFO to (FIFO_RELAXED|IMMEDIATE|MAILBOX) minimum=' 1
                check_count 'submitted presentation modes=4$' 2
                check_count 'retried rejected replacement$' 1
            else
                check_count 'client requests no maintenance or timeline extensions$' 1
            fi
            case "$mode" in
                --vulkan12) check_count 'client requests Vulkan 1[.]2 without synchronization2$' 1 ;;
                --fp16) check_count 'attached encoding=Sdr8 fp16=true lossless=false ' 2 ;;
                --lossless)
                    check_count 'attached encoding=Sdr8 fp16=false lossless=true ' 2
                    check_count 'model DLL inspected: .*precision=fp32' 2 ;;
            esac
            check_count 'replacement waits=9 stale=1$' 1
            check_count 'real presentation IDs=4$' 1
            check_count 'real presentation IDs=5$' 1
            check_count 'probe swapchain (create|destroy)$' 4
            check_count 'copies=9 timeline=6 retired=9$' 1
            check_count 'copies=9 timeline=5 retired=9$' 1
            check_count 'live history=3 bypassed=0 batches=2 generated=4 replacements=0$' 2
            check_count 'managed enumerated=[1-9][0-9]* acquired=11 presented=10$' 1
            grep -E 'framegen-vulkan: (managed|private images|real presentation IDs|replacement waits)' "$log"
            continue
        fi
        if [[ $client_format == 64 ]]; then check_count 'attached encoding=SdrHighPrecision ' 3; fi
        check_count '^  k=111 batch=.*status=0 ' 3
        check_count 'probe queues application=3 ' 1
        check_count 'real presentation IDs=112$' 3
        check_count 'probe swapchain (create|destroy)$' 6
        check_count 'copies=330 timeline=112 retired=330$' 3
        check_count 'live history=3 bypassed=0 batches=109 generated=218 replacements=0$' 3
        check_count 'provider inputs=112 generated=218 release=333$' 3
        check_count 'managed enumerated=[1-9][0-9]* acquired=336 presented=336$' 1
        grep -E 'framegen-vulkan: (managed|private images|live history|old swapchain)' "$log"
    done
elif [[ $# == 1 || $mode == --overlap-lossless ]]; then
    # Keep the compositor's parent environment. Only allow the client to
    # connect to the nested display, with all implicit layers disabled.
    "${build[@]}" --features driver-probe --example private-probe
    ulimit -c 0
    cases=(xcb xlib wayland private acquired copied worker cancelled ahead enqueued suboptimal retry drain batch2 batch3 late batch5 batch-failure)
    if [[ $1 == --recovery || $1 == --shared ]]; then
        cases=("generated-${1#--}")
        if [[ $1 == --recovery ]]; then cases+=(generated-backend generated-partial); fi
        unset FGVK_PROFILE FGVK_PROFILE_FALLBACK FGVK_USE_DEFAULT_PROFILE
    fi
    if [[ $mode == --overlap-lossless ]]; then
        cases=(generated-overlap-dll)
        unset FGVK_PROFILE FGVK_PROFILE_FALLBACK FGVK_USE_DEFAULT_PROFILE
    fi
    if [[ $1 == --overlap ]]; then cases=(generated-overlap); fi
    if [[ $1 == --passes ]]; then cases=(generated-pass); fi
    if [[ $1 == --generated ]]; then cases=(generated2 generated3 generated4 generated5 generated-failure generated-stream generated-reject); fi
    if [[ $1 == --live ]]; then
        cases=(generated-live)
        unset FGVK_PROFILE FGVK_PROFILE_FALLBACK FGVK_USE_DEFAULT_PROFILE
    fi
    for order in "$probe:$validation" "$validation:$probe"; do
        for wsi in "${cases[@]}"; do
            case "$wsi" in
                generated-failure|generated-reject) group=4 ;;
                generated-live)
                    group=0
                    directory=$(mktemp -d "$out/live.XXXXXXXX")
                    export FGVK_RUST_PROBE_CONFIG="$directory/profile.toml" ;;
                generated-recovery|generated-shared|generated-backend|generated-partial)
                    group=0
                    directory=$(mktemp -d "$out/stream.XXXXXXXX")
                    export FGVK_RUST_PROBE_CONFIG="$directory/profile.toml"
                    printf '%s\n' 'version=2' '[[profile]]' 'name="stream"' 'active_in="private-probe"' \
                        'multiplier=3' 'base_fps_cap=20' 'flow_scale=1.0' > "$FGVK_RUST_PROBE_CONFIG" ;;
                generated-overlap-dll)
                    group=0
                    directory=$(mktemp -d "$out/overlap.XXXXXXXX")
                    export FGVK_RUST_PROBE_CONFIG="$directory/profile.toml"
                    printf '%s\n' 'version=2' '[[profile]]' 'name="stream"' 'active_in="private-probe"' \
                        'multiplier=5' 'base_fps_cap=20' 'flow_scale=1.0' > "$FGVK_RUST_PROBE_CONFIG"
                    python3 -c 'import json,sys; print("optical_flow=false\ndll="+json.dumps(sys.argv[1], ensure_ascii=False))' "$dll" >> "$FGVK_RUST_PROBE_CONFIG" ;;
                generated-stream|generated-overlap) group=5 ;;
                generated-pass) group=3 ;;
                generated*) group=${wsi#generated} ;;
                batch2) group=2 ;;
                batch3|batch-failure) group=3 ;;
                late) group=4 ;;
                batch5) group=5 ;;
                *) group=0 ;;
            esac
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
                    unset FGVK_RUST_PROBE_BATCH
                    if (( $5 > 0 )); then export FGVK_RUST_PROBE_BATCH="$5"; fi
                    case "$1" in
                        xcb|xlib|wayland)
                            exec vkcube --wsi "$1" --c 60 --width 320 --height 180 --suppress_popups ;;
                        private|acquired|copied) unset FGVK_RUST_PROBE_WORKER ;;
                        generated*) export FGVK_RUST_PROBE_WORKER=1 FGVK_RUST_PROBE_GENERATE=1 ;;
                        *) export FGVK_RUST_PROBE_WORKER=1 ;;
                    esac
                    export FGVK_RUST_PROBE_PRIVATE=1 FGVK_RUST_PROBE_FAULT="$1"
                    exec "$4/private-probe" "$2"
                ' probe-client "$wsi" "${DISPLAY:-}" "${WAYLAND_DISPLAY:-}" "$out" "$group" >"$log" 2>&1 || {
                    tail -n 40 "$log" >&2
                    exit 1
                }
            case "$wsi" in
                generated-recovery|generated-shared|generated-backend|generated-partial)
                    check_count 'managed enumerated=[1-9][0-9]* acquired=50 presented=48$' 1
                    check_count 'private lower image released|provider close failed|replacement retry|private retirement failed' 0
                    if [[ $wsi == generated-shared ]]; then
                        check_count 'attached encoding=.*separate_queue=false$' 2
                        check_count 'copies=66 timeline=24 retired=66$' 2
                        check_count 'lower verified=66 pixels=3801600$' 2
                    elif [[ $wsi == generated-partial ]]; then
                        check_count 'provider quarantined until swapchain retirement$' 1
                        check_count 'recovery midpoint|abandoned source=|still busy' 0
                        check_count 'live history=3 bypassed=19 batches=2 generated=4 replacements=0$' 1
                        check_count 'copies=28 timeline=24 retired=28$' 1
                        check_count 'lower verified=28 pixels=1612800$' 1
                        check_count 'copies=66 timeline=24 retired=66$' 1
                        check_count 'lower verified=66 pixels=3801600$' 1
                    else
                        if [[ $wsi == generated-backend ]]; then
                            check_count 'provider rejected before submission, abandoned source=13$' 1
                        else
                            check_count 'source allocation failed before submission, presenting real frames$' 1
                        fi
                        check_count 'recovery midpoint submitted$' 1
                        check_count 'live history=3 bypassed=0 batches=21 generated=42 replacements=0$' 1
                        check_count 'copies=66 timeline=24 retired=66$' 1
                        # The number of real-only frames during the delay depends on scheduling.
                        awk '
                            /live history=6 / {
                                split($4,skip,"="); split($5,batches,"="); split($6,gen,"=")
                                if (skip[2] > 0 && batches[2] > 3 && 6+skip[2]+batches[2] == 24 && gen[2] == batches[2]*2-1) ok=1
                            }
                            /private images=/ {
                                split($5,c,"="); split($6,t,"="); split($7,r,"=")
                                if (c[2] == r[2] && t[2] == 24) total+=c[2]
                            }
                            /lower verified=/ {split($3,n,"="); verified+=n[2]}
                            END {exit !(ok && total==verified && total==90+gen[2])}
                        ' "$log" || { tail -42 "$log" >&2; exit 1; }
                    fi ;;
                generated-overlap-dll)
                    check_count 'managed enumerated=[1-9][0-9]* acquired=50 presented=48$' 1
                    check_count 'attached encoding=Sdr8 fp16=false lossless=true ' 2
                    check_count 'model DLL inspected: .*precision=fp32' 2
                    check_count 'copies=108 timeline=24 retired=108$' 2
                    check_count 'live history=3 bypassed=0 batches=21 generated=84 replacements=0$' 2
                    check_count 'first copies completed before batch end=' 2
                    check_count 'copies queued before batch completion=' 2
                    check_count 'lower verified=|provider close failed' 0 ;;
                generated-live)
                    check_count 'live profile probe complete$' 1
                    check_count 'managed enumerated=[1-9][0-9]* acquired=50 presented=48$' 1
                    check_count 'live revision=1 active=true multiplier=2 target=0 cap=0 restart=false' 1
                    check_count 'live revision=[23] active=false' 2
                    check_count 'live revision=4 active=true multiplier=3 target=0 cap=30 restart=false' 1
                    check_count 'live revision=5 active=true multiplier=3 target=0 cap=20 restart=true' 1
                    check_count 'live revision=6 active=true multiplier=3 target=0 cap=20 restart=false replacement=Private' 1
                    check_count 'live committed revision=6$' 1
                    check_count 'live history=9 bypassed=4 batches=11 generated=20 replacements=1$' 1
                    check_count 'live history=3 bypassed=0 batches=21 generated=42 replacements=0$' 1
                    check_count 'provider inputs=16 generated=18 release=40$' 1
                    check_count 'provider inputs=4 generated=2 release=9$' 1
                    check_count 'provider inputs=24 generated=42 release=69$' 1
                    check_count 'copies=44 timeline=24 retired=44$' 1
                    check_count 'copies=66 timeline=24 retired=66$' 1
                    check_count 'lower verified=44 pixels=2534400$' 1
                    check_count 'lower verified=66 pixels=3801600$' 1
                    check_count 'private lower image released|provider close failed|replacement retry' 0 ;;
                generated-reject)
                    check_count 'managed enumerated=[1-9][0-9]* acquired=50 presented=48$' 1
                    check_count 'rejected batch abandoned source=3$' 1
                    check_count 'provider inputs=24 generated=33 release=69$' 1
                    check_count 'copies=57 timeline=24 retired=57$' 1
                    check_count 'lower verified=57 pixels=3283200$' 1
                    check_count 'provider inputs=24 generated=36 release=72$' 1
                    check_count 'copies=60 timeline=24 retired=60$' 1
                    check_count 'lower verified=60 pixels=3456000$' 1
                    check_count 'private lower image released|provider close failed' 0 ;;
                generated-failure)
                    check_count 'managed enumerated=[1-9][0-9]* acquired=28 presented=26$' 1
                    check_count 'client private frames=2 released=1' 1
                    check_count 'provider inputs=2 generated=3 release=6$' 1
                    check_count 'copies=4 timeline=2 retired=3$' 1
                    check_count 'lower verified=4 pixels=230400$' 1
                    check_count 'private lower image released' 1
                    check_count 'deferred failure reached acquire$' 1
                    check_count 'provider inputs=24 generated=36 release=72$' 1
                    check_count 'copies=60 timeline=24 retired=60$' 1
                    check_count 'lower verified=60 pixels=3456000$' 1
                    check_count 'provider close failed' 0 ;;
                generated*)
                    if [[ $wsi == generated-pass ]]; then
                        check_count 'render passes legacy=8 core=8 khr=8 imageless=12$' 2
                        check_count 'added lower transfer destination$' 2
                    fi
                    history=12
                    if [[ $wsi == generated-stream || $wsi == generated-overlap ]]; then history=1; fi
                    pixels=$((320 * 180))
                    if [[ $wsi == generated-overlap ]]; then
                        pixels=$((1280 * 720))
                        check_count 'first copies completed before batch end=' 2
                        check_count 'copies queued before batch completion=' 2
                    fi
                    count=$((history + (24 - history) * group))
                    check_count 'managed enumerated=[1-9][0-9]* acquired=50 presented=48$' 1
                    check_count "copies=$count timeline=24 retired=$count$" 2
                    check_count 'client private frames=24 released=1' 2
                    check_count "copy slots=3 reused=$((count - 3)) tail=3$" 2
                    check_count "provider inputs=24 generated=$((count - 24)) release=$((count + history))$" 2
                    check_count "lower verified=$count pixels=$((count * pixels))$" 1
                    check_count 'private lower image released|provider close failed' 0 ;;
                private|worker|suboptimal|retry|batch2|batch3|late|batch5)
                    check_count 'managed enumerated=[1-9][0-9]* acquired=50 presented=48$' 1
                    check_count 'copies=24 timeline=24 retired=24$' 2
                    check_count 'client private frames=24 released=1' 2
                    check_count 'copy slots=3 reused=21 tail=3$' 2
                    check_count 'private lower image released' 0 ;;
                acquired|copied|cancelled|ahead|enqueued|drain|batch-failure)
                    acquired=30
                    timeline=4
                    retired=3
                    released=1
                    copies=3
                    frames=3
                    if [[ $wsi != acquired ]]; then copies=4; fi
                    if [[ $wsi == enqueued ]]; then
                        retired=4
                        released=0
                    fi
                    if [[ $wsi == drain ]]; then timeline=5; fi
                    if [[ $wsi =~ ^(cancelled|enqueued|drain)$ ]]; then
                        frames=4
                        check_count 'deferred failure reached acquire$' 1
                    elif [[ $wsi == batch-failure ]]; then
                        frames=6
                        acquired=32
                        timeline=6
                        check_count 'deferred failure reached acquire$' 1
                    elif [[ $wsi == ahead ]]; then
                        frames=4
                        acquired=31
                        timeline=5
                    fi
                    check_count "managed enumerated=[1-9][0-9]* acquired=$acquired presented=$((24 + frames))$" 1
                    check_count 'copy slots=3 reused=21 tail=3$' 1
                    check_count "copy slots=3 reused=1 tail=$((copies - 1))$" 1
                    check_count "lower verified=$copies pixels=$((copies * 320 * 180))$" 1
                    check_count 'private lower image released' "$released"
                    check_count "copies=$copies timeline=$timeline retired=$retired$" 1
                    check_count 'copies=24 timeline=24 retired=24$' 1
                    check_count "client private frames=$frames released=1" 1
                    check_count 'client private frames=24 released=1' 1 ;;
                *) check_count 'native enumerated=[1-9][0-9]* acquired=60 presented=60$' 1 ;;
            esac
            case "$wsi" in
                worker|suboptimal|retry) check_count 'worker joined handoffs=24 queue_drains=1 device_drains=1$' 2 ;;
                cancelled|ahead|enqueued|drain)
                    drains=1
                    if [[ $wsi == ahead ]]; then drains=0; fi
                    check_count "worker joined handoffs=4 queue_drains=$drains device_drains=0$" 1
                    check_count 'worker joined handoffs=24 queue_drains=1 device_drains=1$' 1 ;;
                *) check_count 'worker joined' 0 ;;
            esac
            case "$wsi" in
                enqueued) check_count 'lower=(SUCCESS|SUBOPTIMAL_KHR) injected=ERROR_OUT_OF_DATE_KHR$' 1 ;;
                suboptimal) check_count 'lower=(SUCCESS|SUBOPTIMAL_KHR) injected=SUBOPTIMAL_KHR$' 1 ;;
                *) check_count 'before injected feedback' 0 ;;
            esac
            case "$wsi" in
                retry|drain) check_count 'retried lower presentation$' 1 ;;
                *) check_count 'retried lower presentation$' 0 ;;
            esac
            if [[ $wsi == drain ]]; then
                check_count 'rejected wait drained$' 1
            else
                check_count 'rejected wait drained$' 0
            fi
            if (( group > 0 )); then
                check_batches "$group"
            else
                check_count 'batch size=' 0
            fi
            check_count 'rejected wait drain failed|batch release failed|private probe failed|early source return' 0
            if [[ ! $wsi =~ ^(xcb|xlib|wayland)$ ]]; then
                if [[ $wsi != generated* ]]; then check_count 'lower verified=24 pixels=1382400$' 1; fi
                check_count 'lower mismatch|lower verification failed' 0
            fi
            created=$(grep -c 'probe swapchain create' "$log" || true)
            if (( created < 1 )); then
                echo "framegen-vulkan: no swapchain in $log" >&2
                exit 1
            fi
            check_count 'probe swapchain destroy' "$created"
            check_chain 1 1
            grep -E 'framegen-vulkan: (native|managed|private images|lower verified|worker joined|batch size|provider inputs|live |first copies|copies queued|attached encoding|recovery midpoint|source allocation)' "$log"
        done
    done
fi
