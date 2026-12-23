#!/usr/bin/env python3
"""Regenerate or verify the embedded optical-flow compute shaders."""

import argparse
import hashlib
from pathlib import Path
import re
import struct
import subprocess
import tempfile

from sleet_hud import hud_layers

DIRECTORY = Path(__file__).resolve().parents[1] / "fgvk-backend/src/shaders/optical_flow"
SHADERS = (
    ("half_luma", "half_luma", ()),
    ("down_luma3", "down_luma3", ()),
    ("half_search", "half_search", ()),
    ("half_search_fp16", "half_search", ("USE_FP16",)),
    ("coarse_wide_search", "half_search", ("WIDE",)),
    ("coarse_filter", "coarse_filter", ()),
    ("fine_search", "fine_search", ()),
    ("coarse_scale", "coarse_scale", ()),
    ("half_midpoint", "half_midpoint", ()),
    ("full_fit", "full_fit", ()),
    ("full_fit_sdr8", "full_fit", ("SDR8",)),
    ("source_patch", "source_patch", ()),
    ("support", "support", ()),
    ("aggregate_motion", "aggregate_motion", ()),
    ("aggregate_motion_trust", "aggregate_motion", ("TRUST",)),
    ("local_flow", "local_flow", ()),
    ("local_flow_fp16", "local_flow", ("USE_FP16",)),
    ("hud_work", "hud_work", ()),
    ("hud_near", "hud_near", ()),
    ("hud_gate", "hud_gate", ()),
    ("hud_distance_rows", "hud_distance_rows", ()),
    ("hud_distance_cols", "hud_distance_cols", ()),
    ("synth_plain_evidence", "synth_forward_guide", ("EVIDENCE",)),
    ("synth_plain_evidence_high_precision", "synth_forward_guide", ("EVIDENCE", "HIGH_PRECISION")),
    ("synth_plain", "synth_forward_guide", ()),
    ("synth_plain_high_precision", "synth_forward_guide", ("HIGH_PRECISION",)),
    ("synth_hud", "synth_forward_guide", ("HUD",)),
    ("synth_hud_high_precision", "synth_forward_guide", ("HUD", "HIGH_PRECISION")),
    ("local_evidence", "synth_forward_guide", ("EVIDENCE", "LOCAL_FLOW")),
    ("local_hud", "synth_forward_guide", ("HUD", "LOCAL_FLOW")),
)


SLEET_SHADERS = (
    ("hud_detect", "hud_detect", ()),
    ("hud_infer", "hud_infer", ()),
    ("hud_infer_fp16", "hud_infer", ("USE_FP16",)),
    ("hud_fill", "hud_fill", ()),
    ("hud_count", "hud_count", ()),
    ("hud_detect_kept", "hud_detect", ("KEPT",)),
    ("hud_fill_kept", "hud_fill", ("KEPT",)),
    ("hud_restore", "hud_restore", ()),
    ("estimate", "estimate", ()),
    ("stroke", "stroke", ()),
    ("stroke_fast", "stroke", ("SLEET_FAST",)),
    ("stroke_pan", "stroke", ("SLEET_PAN_LAYERS",)),
    ("stroke_fast_pan", "stroke", ("SLEET_FAST", "SLEET_PAN_EDGE", "SLEET_PAN_LAYERS")),
    ("fit_vertices", "fit_vertices", ()),
    ("fit_vertices_fast", "fit_vertices", ("SLEET_FAST",)),
    ("fit_vertices_fast_pan", "fit_vertices", ("SLEET_FAST", "SLEET_PAN_EDGE")),
    ("fit_vertices_seed_fast_pan", "fit_vertices", ("SEED", "SLEET_FAST", "SLEET_PAN_EDGE")),
    ("relight", "relight", ()),
    ("choose_layer", "choose_layer", ()),
    ("choose_layer_measured", "choose_layer", ("STRUCTURE",)),
    ("choose_layer_network", "choose_layer", ("NETWORK", "STRUCTURE")),
    ("compare_structure", "compare_structure", ()),
    ("half_luma", "half_luma", ()),
    ("down_luma3", "../down_luma3", ()),
    ("seed_first", "seed_first", ()),
    ("seed_first_fp16", "seed_first", ("USE_FP16", "MATRICES")),
    ("seed_coarse", "seed_coarse", ()),
    ("seed_coarse_fp16", "seed_coarse", ("USE_FP16", "MATRICES")),
    ("seed_key", "seed_key", ()),
    ("seed_key_fp16", "seed_key", ("USE_FP16",)),
    ("seed_match", "seed_match", ()),
    ("seed_match_fp16", "seed_match", ("USE_FP16", "MATRICES")),
    ("seed_mix", "seed_mix", ()),
    ("seed_mix_fp16", "seed_mix", ("USE_FP16", "MATRICES")),
    ("seed_correct", "seed_correct", ()),
    ("seed_correct_fp16", "seed_correct", ("USE_FP16",)),
    ("seed_refine", "seed_refine", ()),
    ("seed_refine_fp16", "seed_refine", ("USE_FP16", "MATRICES")),
    ("seed_answer", "seed_answer", ()),
    ("seed_answer_fp16", "seed_answer", ("USE_FP16",)),
    ("seed_residual_fine", "seed_residual", ("FINE", "REACH=1")),
    ("seed_residual_fine_fp16", "seed_residual", ("FINE", "REACH=1", "USE_FP16", "MATRICES")),
    ("seed_residual1", "seed_residual", ("REACH=1",)),
    ("seed_residual1_fp16", "seed_residual", ("REACH=1", "USE_FP16", "MATRICES")),
    ("seed_residual2", "seed_residual", ("REACH=2",)),
    ("seed_residual2_fp16", "seed_residual", ("REACH=2", "USE_FP16", "MATRICES")),
    ("seed_residual4", "seed_residual", ("REACH=4",)),
    ("seed_residual4_fp16", "seed_residual", ("REACH=4", "USE_FP16", "MATRICES")),
    ("seed_residual8", "seed_residual", ("REACH=8",)),
    ("seed_residual8_fp16", "seed_residual", ("REACH=8", "USE_FP16", "MATRICES")),
    ("half_search", "half_search", ()),
    ("half_search_fp16", "half_search", ("USE_FP16",)),
    ("coarse_wide_search", "half_search", ("WIDE",)),
    ("brightness", "brightness", ()),
    ("tile_search_start", "tile_search", ("START",)),
    ("tile_search_start_fp16", "tile_search", ("START", "USE_FP16")),
    ("tile_search", "tile_search", ()),
    ("tile_search_fp16", "tile_search", ("USE_FP16",)),
    ("coarse_filter", "../coarse_filter", ()),
    ("fine_search", "fine_search", ()),
    ("fine_search_fast", "fine_search", ("SLEET_FAST",)),
    ("fine_search_seed", "fine_search", ("SEED",)),
    ("fine_search_seed_fast", "fine_search", ("SEED", "SLEET_FAST")),
    ("coarse_scale", "coarse_scale", ()),
    ("half_midpoint", "half_midpoint", ()),
    ("half_midpoint_fast", "half_midpoint", ("SLEET_FAST",)),
    ("half_midpoint_follow", "half_midpoint", ("FOLLOW",)),
    ("half_midpoint_follow_fast", "half_midpoint", ("FOLLOW", "SLEET_FAST")),
    ("full_fit_sdr8", "full_fit", ("SDR8",)),
    ("full_fit_sdr8_fast", "full_fit", ("SDR8", "SLEET_FAST")),
    ("full_fit_follow_sdr8", "full_fit", ("FOLLOW", "SDR8")),
    ("full_fit_follow_sdr8_fast", "full_fit", ("FOLLOW", "SDR8", "SLEET_FAST")),
    ("aggregate_motion_trust", "aggregate_motion", ("TRUST",)),
    ("aggregate_motion_trust_fp16", "aggregate_motion", ("TRUST", "USE_FP16")),
    ("synth_timed", "synth_forward_guide", ("TIMED",)),
    ("synth_timed_fast", "synth_forward_guide", ("TIMED", "SLEET_FAST")),
    ("synth_timed_margin_fast", "synth_forward_guide", ("TIMED", "SLEET_FAST", "HOLD_MARGIN")),
    ("synth_plain_evidence", "synth_forward_guide", ("EVIDENCE",)),
    ("synth_plain_evidence_fast", "synth_forward_guide", ("EVIDENCE", "SLEET_FAST")),
    ("synth_plain_evidence_margin_fast", "synth_forward_guide", ("EVIDENCE", "SLEET_FAST", "HOLD_MARGIN")),
    ("synth_plain_evidence_pan", "synth_forward_guide", ("EVIDENCE", "SLEET_PAN_LAYERS",)),
    ("synth_plain_evidence_fast_pan", "synth_forward_guide", ("EVIDENCE", "SLEET_FAST", "SLEET_PAN_EDGE", "SLEET_PAN_LAYERS")),
    ("synth_plain_evidence_margin_fast_pan", "synth_forward_guide", ("EVIDENCE", "SLEET_FAST", "SLEET_PAN_EDGE", "SLEET_PAN_LAYERS", "HOLD_MARGIN")),
    ("synth_select", "synth_select", ()),
    ("synth_plain_ordinary", "synth_forward_guide", ("EVIDENCE", "SLEET_FAST", "PART=ORDINARY")),
    ("synth_plain_turn", "synth_forward_guide", ("EVIDENCE", "SLEET_FAST", "SLEET_PAN_EDGE", "SLEET_PAN_LAYERS", "PART=TURN")),
    ("synth_plain_rest", "synth_forward_guide", ("EVIDENCE", "SLEET_FAST", "SLEET_PAN_EDGE", "SLEET_PAN_LAYERS", "PART=REST")),
    ("synth_plain_other", "synth_forward_guide", ("EVIDENCE", "SLEET_FAST", "PART=REST_AND_TURN")),
    ("synth_timed_ordinary", "synth_forward_guide", ("TIMED", "SLEET_FAST", "PART=ORDINARY")),
    ("synth_timed_other", "synth_forward_guide", ("TIMED", "SLEET_FAST", "PART=REST_AND_TURN")),
    ("synth_plain_ordinary_margin", "synth_forward_guide", ("EVIDENCE", "SLEET_FAST", "HOLD_MARGIN", "PART=ORDINARY")),
    ("synth_plain_turn_margin", "synth_forward_guide", ("EVIDENCE", "SLEET_FAST", "SLEET_PAN_EDGE", "SLEET_PAN_LAYERS", "HOLD_MARGIN", "PART=TURN")),
    ("synth_plain_rest_margin", "synth_forward_guide", ("EVIDENCE", "SLEET_FAST", "SLEET_PAN_EDGE", "SLEET_PAN_LAYERS", "HOLD_MARGIN", "PART=REST")),
    ("synth_plain_other_margin", "synth_forward_guide", ("EVIDENCE", "SLEET_FAST", "HOLD_MARGIN", "PART=REST_AND_TURN")),
    ("synth_timed_ordinary_margin", "synth_forward_guide", ("TIMED", "SLEET_FAST", "HOLD_MARGIN", "PART=ORDINARY")),
    ("synth_timed_other_margin", "synth_forward_guide", ("TIMED", "SLEET_FAST", "HOLD_MARGIN", "PART=REST_AND_TURN")),
)


def source_digest(source, defines):
    data = source.read_bytes()
    digest = hashlib.sha256(repr(defines).encode() + data)
    # Keep --check independent of glslang, including shared shader code.
    for name in re.findall(rb'^\s*#\s*include\s+"([^"]+)"', data, re.MULTILINE):
        digest.update(bytes.fromhex(source_digest(source.parent / name.decode(), ())))
    return digest.hexdigest()


def network_weights(values, sleet, network, precision):
    """Read the three padded 32x32 matrices of one checkpoint network."""
    if sleet and network == "motion" and precision == 16:
        # Five transposed 16x16 tiles for subgroup cooperative matrices.
        return [values[32 * (row + j) + col + i]
                for row, col in ((0, 0), (0, 16), (32, 0), (64, 0), (80, 0))
                for i in range(16) for j in range(16)]

    # Each std140 vector computes four output rows. Sleet uses two
    # 16-wide hidden layers. Drop padding, including the eight unused
    # candidate offsets inside the confidence input.
    if not sleet:
        layers = [(32, range(32))] * 3
    elif network == "motion":
        layers = [(16, range(32)), (16, range(16)), (32, range(16))]
    else:
        layers = [(16, (*range(20), *range(28, 32))), (16, range(16)), (4, range(16))]
    return [values[1024 * layer + 32 * (row + lane) + col]
            for layer, (outputs, inputs) in enumerate(layers)
            for row in range(0, outputs, 4) for col in inputs for lane in range(4)]


def local_weights(source, sleet=False):
    """Pack each 3-layer network into its own std140 block."""
    data = source.read_bytes()
    values = struct.unpack("<6144f", data)
    lines = [f"// {'Sleet' if sleet else 'Local 24k'} checkpoint {hashlib.sha256(data).hexdigest()}"]
    for network, name in enumerate(("motion", "confidence")):
        weights = values[3072 * network:3072 * (network + 1)]
        for precision, fmt in ((16, "e"), (32, "f")):
            packed = network_weights(weights, sleet, name, precision)
            block = struct.pack(f"<{len(packed)}{fmt}", *packed)
            words = struct.unpack(f"<{len(block) // 4}I", block)
            lines.append(f"inline constexpr uint32_t {name}_weights_fp{precision}[] = {{")
            for offset in range(0, len(words), 8):
                lines.append("    " + ", ".join(f"0x{word:08x}" for word in words[offset:offset+8]) + ",")
            lines.append("};")
    return "\n".join(lines)


def generate(directory, shaders, namespace, weights):
    lines = [
        "/* SPDX-License-Identifier: GPL-3.0-or-later */",
        "// Generated by generate-optical-flow-spirv.py.",
        "#pragma once", "", "#include <cstdint>", "",
        f"namespace fgvk::backend::{namespace} {{",
    ]
    with tempfile.TemporaryDirectory() as temporary:
        binary = Path(temporary) / "shader.spv"
        for name, filename, defines in shaders:
            source = directory / f"{filename}.comp"
            target = "vulkan1.3" if name == "aggregate_motion_trust_fp16" or "MATRICES" in defines else "vulkan1.2"
            subprocess.run([
                "glslangValidator", "-V", "--target-env", target, "-Os", "--quiet",
                *(f"-D{define}" for define in defines), str(source), "-o", str(binary),
            ], check=True)
            subprocess.run(["spirv-val", "--target-env", target, str(binary)], check=True)
            data = binary.read_bytes()
            words = struct.unpack(f"<{len(data) // 4}I", data)
            lines.append(f"// {name} {source_digest(source, defines)} {hashlib.sha256(data).hexdigest()}")
            lines.append(f"inline constexpr uint32_t {name}[] = {{")
            for offset in range(0, len(words), 8):
                lines.append("    " + ", ".join(f"0x{word:08x}" for word in words[offset:offset+8]) + ",")
            lines.append("};")
    (directory / "spirv.hpp").write_text("\n".join([*lines, weights, "}", ""]))


def check(directory, shaders, namespace, weights):
    header = (directory / "spirv.hpp").read_text()
    if not header.endswith(weights + "\n}\n"):
        raise SystemExit(f"Stale {namespace} weights. Run {Path(__file__).name}.")
    for name, filename, defines in shaders:
        match = re.search(
            rf"^// {name} (\w+) (\w+)\ninline constexpr uint32_t {name}\[\] = \{{(.*?)\n\}};",
            header, re.MULTILINE | re.DOTALL,
        )
        source = directory / f"{filename}.comp"
        if match and match[1] == source_digest(source, defines):
            words = re.findall(r"0x([a-f0-9]{8})", match[3])
            data = struct.pack(f"<{len(words)}I", *(int(word, 16) for word in words))
            if hashlib.sha256(data).hexdigest() == match[2]:
                continue
        raise SystemExit(f"Stale {namespace} shader {name}. Run {Path(__file__).name}.")
    print("Embedded optical-flow SPIR-V source and payload hashes are current.")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--check", action="store_true")
    action = check if parser.parse_args().check else generate
    action(DIRECTORY, SHADERS, "optical_flow", local_weights(DIRECTORY / "local24k.f32"))
    sleet = DIRECTORY / "sleet"
    layers = sleet / "hud_layers.glsl"
    network = hud_layers(sleet / "hud.f32")
    if action is generate:
        layers.write_text(network)
    elif not layers.exists() or layers.read_text() != network:
        raise SystemExit(f"Stale HUD layers. Run {Path(__file__).name}.")
    action(sleet, SLEET_SHADERS, "sleet", local_weights(sleet / "sleet.f32", True))
