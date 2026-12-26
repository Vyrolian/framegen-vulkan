#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-only
# Copyright (C) 2026 Vyrolian
# Run after stage-renderer.sh. Keep the compositor outside the layer chain.
set -euo pipefail
python3 -I "$(dirname -- "${BASH_SOURCE[0]}")/../../scripts/sandbox-check.py" /usr/bin/true
ulimit -c 0
cd "$(dirname "$0")"
export CARGO_TARGET_DIR="$PWD/target"
cargo build --offline --locked --release -p fgvk-dispatch --features driver-probe --example private-probe
work=$(mktemp -d "$CARGO_TARGET_DIR/launcher.XXXXXXXX")
mkdir "$work/framegen-vulkan"
cat > "$work/framegen-vulkan/conf.toml" <<'PROFILE'
version=2
[[profile]]
name="attached"
active_in="private-probe"
multiplier=3
flow_scale=0.8
performance_mode=true
base_fps_cap=40
PROFILE
echo "framegen-vulkan: launcher test logs in $work"
unset VK_INSTANCE_LAYERS VK_LOADER_DEBUG VK_LAYER_PATH VK_ADD_LAYER_PATH VK_LOADER_LAYERS_DISABLE
unset FGVK_CONFIG FGVK_ENV FGVK_PROFILE FGVK_PROFILE_FALLBACK FGVK_RUST_CLIENT DISABLE_FGVK
unset FGVK_RUST_PROBE_PRIVATE FGVK_RUST_PROBE_MODES FGVK_RUST_PROBE_FAULT FGVK_RUST_PROBE_BATCH
timeout -k 4s 45s gamescope --backend headless -W 1280 -H 720 -r 120 --expose-wayland -- \
    bash -eu -c '
        [[ -n $DISPLAY && $DISPLAY != "$1" && -n $WAYLAND_DISPLAY && $WAYLAND_DISPLAY != "$2" ]]
        sleep 0.5
        export XDG_CONFIG_HOME="$3" DISABLE_GAMESCOPE_WSI=1
        export VK_LOADER_DEBUG=layer VK_LAYER_VALIDATE_SYNC=1 VK_INSTANCE_LAYERS=VK_LAYER_KHRONOS_validation
        ./run vkcube --wsi xlib --c 30 --width 320 --height 180 --suppress_popups >"$3/native" 2>&1
        # Select replacement mode in the test executable only.
        client="$PWD/target/release/examples/private-probe"
        export FGVK_PACING_PROFILE=1 FGVK_PACING_PROFILE_LOG="$3/trace"
        FGVK_RUST_CLIENT="$client" ./run "$client" "$1" >"$3/attached" 2>&1
        touch "$3/complete"
    ' client "${DISPLAY:-}" "${WAYLAND_DISPLAY:-}" "$work" >"$work/compositor" 2>&1
test -f "$work/complete"
for log in "$work/native" "$work/attached"; do
    grep -Fq 'Inserted device layer "VK_LAYER_FGVK_rust"' "$log"
    grep -Fq 'Inserted device layer "VK_LAYER_KHRONOS_validation"' "$log"
    if grep -E 'VUID-|SYNC-HAZARD|Validation (Error|Warning)|retirement failed|Inserted device layer "VK_LAYER_FGVK_(render|rust_probe)"' "$log"; then
        exit 1
    fi
done
if grep -E 'Rust queues|attached encoding|Rust delivered' "$work/native"; then exit 1; fi
grep -F 'Rust profile="attached" active=true multiplier=3 target=0 builtin=true fp16=false scale=1 lighter=false' "$work/attached"
grep -F 'replacement waits=9 stale=1' "$work/attached"
test "$(grep -c 'copies=9 .* retired=9$' "$work/attached")" -eq 2
test "$(grep -c 'batches=2 generated=4 replacements=0$' "$work/attached")" -eq 2
grep -F 'Rust pacing writer ok=true dropped=0' "$work/attached"
# Both SUCCESS and SUBOPTIMAL_KHR enqueue the image during replacement.
test "$(grep -Ec 'event=output .* result=(0|1000001003) feedback=0$' "$work/trace")" -eq 18
test "$(grep -c 'generated=0 event=output' "$work/trace")" -eq 10
# At 40 Hz with 3 outputs, a slot is 8.33 ms. Check that both the second
# generated frame and the real start copying in their own slot. Allow a
# delayed wake or a long acquire in one batch during swapchain replacement.
awk '
/event=output / {
    for (i = 4; i <= NF; ++i) {
        split($i, pair, "=")
        field[pair[1]] = pair[2]
    }
    begin = field["copy_begin_ns"] + 0
    submitted = field["copy_submit_return_ns"] + 0
    start = field["started_ns"] + 0
    if (!(field["arrival_ns"] <= begin && begin <= submitted && submitted <= start && start <= field["finished_ns"])) exit 1
    context = field["context"]
    kind = field["generated"]
    if (prev[context] == field["source"] && begin - last[context] > 4000000 && start - submitted < 4000000)
        paced[context, kind]++
    prev[context] = field["source"]
    last[context] = start
}
END {
    for (id in prev) if (!paced[id, 2] || !paced[id, 0]) exit 1
}' "$work/trace"
for index in 1 2; do
    test "$(grep -c "generated=$index event=output" "$work/trace")" -eq 4
done
echo "framegen-vulkan: launcher passed, 8 generated and 18 retired"
