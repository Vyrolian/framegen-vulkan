// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! The portable model: every size, every encoding and any number of outputs.
use super::*;
use crate::graph::Batch;

const LEVELS: usize = 7;
const QUARTER: usize = 2;
const SHADE: vk::Format = vk::Format::R8_UNORM;
const WORD: vk::Format = vk::Format::R32_UINT;

/// Divide by a power of two, rounding up. Tiny images still get one texel.
fn shrink(size: vk::Extent2D, level: usize) -> vk::Extent2D {
    blocks(size, 1 << level, 1 << level)
}

pub fn build(settings: &Settings, local: bool, scale: u32) -> Result<Graph<Program>> {
    let source = settings.extent;
    let sdr = settings.encoding == Encoding::Sdr8;
    if local && (!sdr || settings.outputs != 1) {
        return Err(Error::new(
            "the local motion model needs 8-bit SDR and one output",
        ));
    }
    let mut g = Graph::new(source, settings.encoding.format(), settings.destinations);
    // Motion runs on a virtual source this much larger than the real one, so
    // the dense field keeps detail that a plain quarter level would lose.
    let flow = extent(source.width * scale, source.height * scale);
    let sizes: [_; LEVELS] = std::array::from_fn(|i| {
        if i <= 3 {
            shrink(flow, i)
        } else {
            crate::graph::level(flow, i as u32)
        }
    });
    let tiles = |i: usize| shrink(flow, i + 3);
    let quarter = sizes[QUARTER];
    // 8-bit SDR fits one patch for each midpoint cell. The forward guide of
    // the other encodings was made for patches that overlap more.
    let stride = if sdr { 4 } else { 3 };
    let patches = blocks(quarter, stride, stride);
    let groups = blocks(source, 64, 16);

    // Shaders work in linear light. Each batch converts its newest source.
    let pq = settings.encoding == Encoding::Hdr10Pq;
    let mut sources = [0, 1];
    let working = pq.then(|| g.image(source, HIGH, Origin::Scratch));
    if pq {
        let step = [0, 1].map(|slot| {
            sources[slot] = g.image(source, HIGH, Origin::Scratch);
            convert(&mut g, Program::PqToLinear, slot, sources[slot])
        });
        g.source.push(vec![step.to_vec()]);
    }

    let levels = LEVELS as u32;
    let search_tables: Vec<_> = (QUARTER..LEVELS)
        .map(|i| g.table(&[0, 0, i as u32, levels]))
        .collect();
    let midpoint_table = g.table(&[sizes[1].width, sizes[1].height, 0, 0, 0, 0, 0, 0]);
    let stride_table = g.table(&[0, 0, 0, 0, 0, stride, 0, 0]);
    let stride = Constants::Tables(stride_table, 1);

    let kept = Origin::Cleared(0);
    let luma = [(); 2]
        .map(|()| -> Vec<Image> { (1..LEVELS).map(|i| g.image(sizes[i], BYTE, kept)).collect() });
    let luma = |slot: usize, level: usize| luma[slot][level - 1];
    let mut vectors = |levels: std::ops::Range<usize>| -> Vec<Image> {
        levels
            .map(|i| g.image(tiles(i), VECTOR, Origin::Scratch))
            .collect()
    };
    let raw = vectors(QUARTER..LEVELS);
    let seed = vectors(QUARTER..LEVELS - 1);
    // The coarsest search has no seed, but still binds one.
    let unseeded = g.image(tiles(LEVELS - 1), VECTOR, kept);
    let filtered = g.image(tiles(QUARTER), VECTOR, Origin::Scratch);
    let fine = g.image(tiles(1), VECTOR, Origin::Scratch);
    let midpoint = g.image(tiles(1), HIGH, Origin::Scratch);
    let patch_motion = g.image(patches, HIGH, Origin::Scratch);
    // The local model has no patch support, but synthesis still binds it.
    let guide = if sdr {
        g.image(patches, SHADE, if local { kept } else { Origin::Scratch })
    } else {
        g.image(tiles(QUARTER), HIGH, Origin::Scratch)
    };
    let dense = g.image(quarter, HIGH, Origin::Scratch);
    let competing = g.image(quarter, HIGH, if local { kept } else { Origin::Scratch });

    // Interface detection counts how long each texel stood still. One flag
    // for each 16×16 block says whether it holds any interface.
    let hud = blocks(source, 16, 16);
    let counters = g.image(source, BYTE, kept);
    let core_tiles = [(); 2].map(|()| g.image(hud, BYTE, kept));
    let moving = g.image(hud, SHADE, kept);
    let gate = g.image(hud, SHADE, kept);
    let core = g.image(blocks(source, 8, 8), vk::Format::R32G32_UINT, kept);
    // One where the tile's distances below may hold values under 16.
    let near_dirty = g.image(hud, BYTE, kept);
    let near = g.image(source, BYTE, Origin::Cleared(16));
    let hud_groups = g.image(groups, BYTE, Origin::Scratch);
    let hud_tiles = g.image(hud, SHADE, Origin::Scratch);
    let work = g.image(hud, BYTE, Origin::Scratch);
    let core_version = g.image(hud, WORD, kept);
    let near_stamp = g.image(hud, WORD, kept);
    let row_distance = g.image(hud, BYTE, Origin::Scratch);
    let distance = g.image(hud, BYTE, Origin::Scratch);

    let weights = if local {
        let motion = settings.halves("motion_weights_fp32", "motion_weights_fp16");
        let confidence = settings.halves("confidence_weights_fp32", "confidence_weights_fp16");
        let first = g.table(&table(motion, false)?);
        g.table(&table(confidence, false)?);
        Constants::Tables(first, 2)
    } else {
        stride
    };

    let none = Constants::None;
    let near_only = [Sampler::Nearest];
    let mut pass =
        |name, sampled: &[Image], storage: &[Image], samplers: &[Sampler], constants, groups| {
            let bind = Bind { sampled, storage };
            add(
                &mut g,
                Program::Portable(name),
                bind,
                samplers,
                constants,
                groups,
            )
        };

    let first = alternate(|new| {
        let storage = [luma(new, 1), luma(new, 2), luma(new, 3)];
        pass(
            "half_luma",
            &[sources[new]],
            &storage,
            &BOTH,
            none,
            blocks(flow, 32, 16),
        )
    });
    let second = alternate(|new| {
        let storage = [luma(new, 4), luma(new, 5), luma(new, 6)];
        let groups = blocks(sizes[4], 16, 16);
        pass(
            "down_luma3",
            &[luma(new, 3)],
            &storage,
            &near_only,
            none,
            groups,
        )
    });
    let every_source: [Batch; 2] = [vec![first], vec![second]];

    let mut pair: Vec<Batch> = Vec::new();
    for i in (QUARTER..LEVELS).rev() {
        let constants = Constants::Tables(search_tables[i - QUARTER], 1);
        let top = i + 1 == LEVELS;
        let (name, prediction) = if top {
            ("coarse_wide_search", unseeded)
        } else {
            (
                settings.halves("half_search", "half_search_fp16"),
                seed[i - QUARTER],
            )
        };
        let step = alternate(|new| {
            let sampled = [luma(new, i), luma(1 - new, i), prediction];
            pass(
                name,
                &sampled,
                &[raw[i - QUARTER]],
                &BOTH,
                constants,
                tiles(i),
            )
        });
        pair.push(vec![step]);
        let step = if i == QUARTER {
            let groups = blocks(tiles(i), 16, 4);
            vec![pass(
                "coarse_filter",
                &[raw[0]],
                &[filtered],
                &near_only,
                none,
                groups,
            )]
        } else {
            alternate(|new| {
                let sampled = [luma(new, i), luma(1 - new, i), raw[i - QUARTER]];
                let groups = blocks(tiles(i - 1), 4, 4);
                let to = [seed[i - 1 - QUARTER]];
                pass("coarse_scale", &sampled, &to, &near_only, none, groups)
            })
        };
        pair.push(vec![step]);
    }
    // One group for each 32-pixel search block. It splits the block where a
    // followed character shares it with the background.
    pair.push(vec![alternate(|new| {
        let old = 1 - new;
        let sampled = [
            luma(new, QUARTER),
            luma(old, QUARTER),
            filtered,
            sources[new],
            sources[old],
        ];
        pass(
            "fine_search",
            &sampled,
            &[fine],
            &BOTH,
            none,
            blocks(tiles(1), 2, 2),
        )
    })]);
    let constants = Constants::Tables(midpoint_table, 1);
    pair.push(vec![alternate(|new| {
        let sampled = [luma(new, 1), luma(1 - new, 1), fine];
        pass(
            "half_midpoint",
            &sampled,
            &[midpoint],
            &BOTH,
            constants,
            blocks(tiles(1), 16, 8),
        )
    })]);
    let ends = |new: usize| [luma(1 - new, QUARTER), luma(new, QUARTER)];
    let name = if sdr { "full_fit_sdr8" } else { "full_fit" };
    pair.push(vec![alternate(|new| {
        let [a, c] = ends(new);
        pass(
            name,
            &[a, c, midpoint],
            &[patch_motion],
            &BOTH,
            stride,
            blocks(patches, 16, 8),
        )
    })]);
    if !sdr {
        pair.push(vec![alternate(|new| {
            let [a, c] = ends(new);
            let groups = blocks(tiles(QUARTER), 16, 8);
            pass(
                "source_patch",
                &[a, c, midpoint],
                &[guide],
                &BOTH,
                stride,
                groups,
            )
        })]);
    } else if !local {
        pair.push(vec![alternate(|new| {
            let sampled = [patch_motion, ends(new)[0]];
            pass(
                "support",
                &sampled,
                &[guide],
                &near_only,
                stride,
                blocks(patches, 16, 8),
            )
        })]);
    }
    pair.push(vec![alternate(|new| {
        let [a, c] = ends(new);
        let mut sampled = vec![a, c, patch_motion];
        if sdr {
            // The synthesis fade needs each vector's score on the sources.
            sampled.extend([luma(1 - new, 1), luma(new, 1)]);
        }
        if local {
            let name = settings.halves("local_flow", "local_flow_fp16");
            // Each invocation predicts four texels.
            return pass(
                name,
                &sampled,
                &[dense],
                &BOTH,
                weights,
                blocks(quarter, 32, 16),
            );
        }
        let name = if sdr {
            sampled.push(guide);
            "aggregate_motion_trust"
        } else {
            "aggregate_motion"
        };
        pass(
            name,
            &sampled,
            &[dense, competing],
            &BOTH,
            stride,
            blocks(quarter, 16, 8),
        )
    })]);
    let hud_batches = blocks(hud, 16, 16);
    let steps = [
        // Mark the tiles whose distances can have changed, about a tenth.
        pass(
            "hud_work",
            &[core_tiles[0], core_tiles[1], near_dirty, core_version],
            &[work, near_stamp],
            &near_only,
            none,
            hud_batches,
        ),
        pass(
            "hud_near",
            &[core, core_tiles[0], core_tiles[1], work],
            &[near, hud_tiles, near_dirty],
            &near_only,
            none,
            hud,
        ),
        pass(
            "hud_gate",
            &[moving],
            &[gate],
            &near_only,
            none,
            hud_batches,
        ),
        pass(
            "hud_distance_rows",
            &[hud_tiles],
            &[row_distance],
            &near_only,
            none,
            hud_batches,
        ),
        pass(
            "hud_distance_cols",
            &[row_distance],
            &[distance],
            &near_only,
            none,
            hud_batches,
        ),
    ];
    pair.extend(steps.map(|step| vec![vec![step]]));

    let time = Constants::Output;
    let mut synthesize = |to: Image, index: usize| -> Vec<Batch> {
        // The first output of a set also updates the interface counters.
        let evidence = index.is_multiple_of(settings.outputs);
        let plain = alternate(|new| {
            let (old, new) = (sources[1 - new], sources[new]);
            let mut sampled = vec![old, new, dense, competing, guide, distance];
            let mut storage = vec![to, hud_groups];
            if evidence {
                sampled.push(gate);
                storage.extend([
                    counters,
                    core,
                    core_tiles[0],
                    moving,
                    core_tiles[1],
                    core_version,
                ]);
            }
            let name = match (evidence, local, sdr) {
                (true, true, _) => "local_evidence",
                (true, false, true) => "synth_plain_evidence",
                (true, false, false) => "synth_plain_evidence_high_precision",
                (false, _, true) => "synth_plain",
                (false, _, false) => "synth_plain_high_precision",
            };
            pass(name, &sampled, &storage, &BOTH, time, groups)
        });
        let hud = alternate(|new| {
            let (old, new) = (sources[1 - new], sources[new]);
            let sampled = [
                old, new, dense, competing, guide, distance, near, hud_groups,
            ];
            let name = match (local, sdr) {
                (true, _) => "local_hud",
                (false, true) => "synth_hud",
                (false, false) => "synth_hud_high_precision",
            };
            pass(name, &sampled, &[to], &BOTH, time, groups)
        });
        vec![vec![plain], vec![hud]]
    };
    // Outputs finish one at a time, so one working image serves them all.
    let finish: Vec<_> = (0..settings.destinations)
        .map(|index| {
            let to = Graph::<Program>::destination(index);
            synthesize(working.unwrap_or(to), index)
        })
        .collect();
    g.source.extend(every_source);
    g.pair = pair;
    g.finish = finish;
    if let Some(working) = working {
        for index in 0..settings.destinations {
            let to = Graph::<Program>::destination(index);
            let step = vec![convert(&mut g, Program::LinearToPq, working, to)];
            g.finish[index].push(vec![step]);
        }
    }
    Ok(g)
}
