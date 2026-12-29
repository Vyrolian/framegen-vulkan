#!/usr/bin/env python3
"""Regenerate or verify the embedded optical-flow compute shaders."""

from contextlib import nullcontext
import argparse
import hashlib
from pathlib import Path
import re
import struct
import subprocess
import tempfile

from sleet_hud import hud_layers

DIRECTORY = Path(__file__).resolve().parents[1] / "rust/backend/shaders/sleet"
# engine/rust/backend/build.rs reads this file.
OUTPUT = DIRECTORY / "spirv.txt"
SHADERS = (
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
    ("relight", "relight", ()),
    ("check_vertices", "check_vertices", ()),
    ("vertex_detail", "vertex_detail", ()),
    ("choose_layer", "choose_layer", ()),
    ("choose_layer_measured", "choose_layer", ("STRUCTURE",)),
    ("compare_structure", "compare_structure", ()),
    ("half_luma", "half_luma", ()),
    ("down_luma3", "down_luma3", ()),
    ("half_search", "half_search", ()),
    ("half_search_fp16", "half_search", ("USE_FP16",)),
    ("coarse_wide_search", "half_search", ("WIDE",)),
    ("coarse_filter", "coarse_filter", ()),
    ("fine_search", "fine_search", ()),
    ("fine_search_fast", "fine_search", ("SLEET_FAST",)),
    ("coarse_scale", "coarse_scale", ()),
    ("half_midpoint", "half_midpoint", ()),
    ("half_midpoint_fast", "half_midpoint", ("SLEET_FAST",)),
    ("full_fit_sdr8", "full_fit", ("SDR8",)),
    ("full_fit_sdr8_fast", "full_fit", ("SDR8", "SLEET_FAST")),
    ("aggregate_motion_trust", "aggregate_motion", ("TRUST",)),
    ("aggregate_motion_trust_fp16", "aggregate_motion", ("TRUST", "USE_FP16")),
    ("synth_timed", "synth_forward_guide", ("TIMED",)),
    ("synth_timed_fast", "synth_forward_guide", ("TIMED", "SLEET_FAST")),
    ("synth_plain_evidence", "synth_forward_guide", ("EVIDENCE",)),
    ("synth_plain_evidence_fast", "synth_forward_guide", ("EVIDENCE", "SLEET_FAST")),
    ("synth_plain_evidence_pan", "synth_forward_guide", ("EVIDENCE", "SLEET_PAN_LAYERS",)),
    ("synth_plain_evidence_fast_pan", "synth_forward_guide", ("EVIDENCE", "SLEET_FAST", "SLEET_PAN_EDGE", "SLEET_PAN_LAYERS")),
    ("synth_select", "synth_select", ()),
    ("synth_plain_ordinary", "synth_forward_guide", ("EVIDENCE", "SLEET_FAST", "PART=ORDINARY")),
    ("synth_plain_turn", "synth_forward_guide", ("EVIDENCE", "SLEET_FAST", "SLEET_PAN_EDGE", "SLEET_PAN_LAYERS", "PART=TURN")),
    ("synth_plain_rest", "synth_forward_guide", ("EVIDENCE", "SLEET_FAST", "SLEET_PAN_EDGE", "SLEET_PAN_LAYERS", "PART=REST")),
    ("synth_plain_other", "synth_forward_guide", ("EVIDENCE", "SLEET_FAST", "PART=REST_AND_TURN")),
    ("synth_timed_ordinary", "synth_forward_guide", ("TIMED", "SLEET_FAST", "PART=ORDINARY")),
    ("synth_timed_other", "synth_forward_guide", ("TIMED", "SLEET_FAST", "PART=REST_AND_TURN")),
)
# The passes that write pictures, for pictures of more than 8 bits.
SHADERS += tuple(
    (f"{name}_high", source, (*defines, "HIGH_PRECISION"))
    for name, source, defines in SHADERS
    if name in (
        "hud_detect_kept", "hud_infer", "hud_infer_fp16", "hud_fill_kept", "hud_restore",
        "synth_plain_evidence", "synth_plain_evidence_pan", "synth_plain_ordinary", "synth_plain_turn",
        "synth_plain_rest", "synth_plain_other", "synth_timed", "synth_timed_ordinary", "synth_timed_other",
    )
)

# Only synthesis and HUD restoration write the final HDR10 image.
SHADERS += tuple(
    (name.removesuffix("_high") + "_packed", source, (*defines, "PACKED_OUTPUT"))
    for name, source, defines in SHADERS
    if source in ("synth_forward_guide", "hud_restore") and name.endswith("_high")
)


def source_digest(source, defines):
    data = source.read_bytes()
    digest = hashlib.sha256(repr(defines).encode() + data)
    # Keep --check independent of glslang, including shared shader code.
    for name in re.findall(rb'^\s*#\s*include\s+"([^"]+)"', data, re.MULTILINE):
        digest.update(bytes.fromhex(source_digest(source.parent / name.decode(), ())))
    return digest.hexdigest()


def network_weights(values, network, precision):
    """Read the three padded 32x32 matrices of one checkpoint network."""
    if network == "motion" and precision == 16:
        # Five transposed 16x16 tiles for subgroup cooperative matrices.
        return [values[32 * (row + j) + col + i]
                for row, col in ((0, 0), (0, 16), (32, 0), (64, 0), (80, 0))
                for i in range(16) for j in range(16)]

    # Each std140 vector computes four output rows. Sleet uses two
    # 16-wide hidden layers. Drop padding, including the eight unused
    # candidate offsets inside the confidence input.
    if network == "motion":
        layers = [(16, range(32)), (16, range(16)), (32, range(16))]
    else:
        layers = [(16, (*range(20), *range(28, 32))), (16, range(16)), (4, range(16))]
    return [values[1024 * layer + 32 * (row + lane) + col]
            for layer, (outputs, inputs) in enumerate(layers)
            for row in range(0, outputs, 4) for col in inputs for lane in range(4)]


def entry(name, note, data):
    """One named list of 32-bit words. The note is a comment above it."""
    words = struct.unpack(f"<{len(data) // 4}I", data)
    rows = (" ".join(f"{word:08x}" for word in words[at:at + 8]) for at in range(0, len(words), 8))
    return "\n".join((f"# {note}", f"[{name}]", *rows, ""))


def weight_entries():
    """Pack each 3-layer network into its own std140 block."""
    data = (DIRECTORY / "sleet.f32").read_bytes()
    values = struct.unpack("<6144f", data)
    note = f"checkpoint {hashlib.sha256(data).hexdigest()}"
    entries = []
    for network, name in enumerate(("motion", "confidence")):
        weights = values[3072 * network:3072 * (network + 1)]
        for precision, fmt in ((16, "e"), (32, "f")):
            packed = network_weights(weights, name, precision)
            entries.append(entry(f"{name}_weights_fp{precision}", note, struct.pack(f"<{len(packed)}{fmt}", *packed)))
    return "".join(entries)


HEADER = """# SPDX-License-Identifier: GPL-3.0-or-later
# Generated by engine/scripts/generate-optical-flow-spirv.py. Do not edit.
# Each entry has a name and its 32-bit words in hexadecimal. The comment above a
# shader has the SHA-256 of its source and of its words.
"""


def generate():
    entries = []
    with nullcontext(tempfile.mkdtemp()) as temporary:
        for name, filename, defines in SHADERS:
            binary = Path(temporary) / f"{name}.spv"
            source = DIRECTORY / f"{filename}.comp"
            target = "vulkan1.3" if name == "aggregate_motion_trust_fp16" else "vulkan1.2"
            subprocess.run([
                "glslangValidator", "-V", "--target-env", target, "-Os", "--quiet",
                *(f"-D{define}" for define in defines), str(source), "-o", str(binary),
            ], check=True)
            subprocess.run(["spirv-val", "--target-env", target, str(binary)], check=True)
            data = binary.read_bytes()
            entries.append(entry(name, f"{source_digest(source, defines)} {hashlib.sha256(data).hexdigest()}", data))
    OUTPUT.write_text(HEADER + "".join(entries) + weight_entries())


def check():
    text = OUTPUT.read_text()
    for name, filename, defines in SHADERS:
        match = re.search(rf"^# (\w+) (\w+)\n\[{name}\]\n([0-9a-f \n]*)", text, re.MULTILINE)
        if match and match[1] == source_digest(DIRECTORY / f"{filename}.comp", defines):
            words = [int(word, 16) for word in match[3].split()]
            if hashlib.sha256(struct.pack(f"<{len(words)}I", *words)).hexdigest() == match[2]:
                continue
        raise SystemExit(f"Stale shader {name}. Run {Path(__file__).name}.")
    names = re.findall(r"^\[(\w+)\]$", text, re.MULTILINE)
    if not text.startswith(HEADER) or not text.endswith(weight_entries()) or len(names) != len(SHADERS) + 4:
        raise SystemExit(f"Stale weights or entries. Run {Path(__file__).name}.")
    print("Embedded optical-flow SPIR-V source and payload hashes are current.")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--check", action="store_true")
    layers = DIRECTORY / "hud_layers.glsl"
    network = hud_layers(DIRECTORY / "hud.f32")
    if parser.parse_args().check:
        if layers.read_text() != network:
            raise SystemExit(f"Stale HUD layers. Run {Path(__file__).name}.")
        check()
    else:
        if not layers.exists() or layers.read_text() != network:
            layers.write_text(network)
        generate()
