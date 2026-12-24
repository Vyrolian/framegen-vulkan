// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Sleet: a fixed motion grid with trained weights, layered foreground and
//! camera motion, and a separate model that finds and restores the interface.
use super::*;
use crate::graph::Batch;

const LEVELS: usize = 7;
const QUARTER: usize = 2;
/// Every level of this pyramid has whole dimensions.
const FLOW: vk::Extent2D = extent(3584, 1856);
const _: () = assert!(FLOW.width.is_multiple_of(64) && FLOW.height.is_multiple_of(64));
/// One fitted patch covers 4×4 cells of the quarter level.
const STRIDE: u32 = 4;

/// What the synthesis counts in, whatever the size of the pictures is.
const UNITS: vk::Extent2D = extent(2560, 1440);

struct Chain {
    graph: Graph<&'static str>,
    fast: bool,
    /// The pictures have more than 8 bits.
    high: bool,
}

impl Chain {
    /// The fast model's own variant of a shader.
    fn quick(&self, full: &'static str, fast: &'static str) -> &'static str {
        if self.fast {
            fast
        } else {
            full
        }
    }

    /// The variant of a shader that writes this chain's pictures.
    fn picture(&self, name: &'static str) -> &'static str {
        if !self.high {
            return name;
        }
        match name {
            "hud_detect_kept" => "hud_detect_kept_high",
            "hud_infer" => "hud_infer_high",
            "hud_infer_fp16" => "hud_infer_fp16_high",
            "hud_fill_kept" => "hud_fill_kept_high",
            "hud_restore" => "hud_restore_high",
            "synth_plain_evidence" => "synth_plain_evidence_high",
            "synth_plain_evidence_pan" => "synth_plain_evidence_pan_high",
            "synth_plain_ordinary" => "synth_plain_ordinary_high",
            "synth_plain_turn" => "synth_plain_turn_high",
            "synth_plain_rest" => "synth_plain_rest_high",
            "synth_plain_other" => "synth_plain_other_high",
            "synth_timed" => "synth_timed_high",
            "synth_timed_ordinary" => "synth_timed_ordinary_high",
            "synth_timed_other" => "synth_timed_other_high",
            _ => unreachable!("{name} writes no picture"),
        }
    }

    fn pass(
        &mut self,
        name: &'static str,
        bind: Bind<'_>,
        samplers: &[Sampler],
        constants: Constants,
        groups: vk::Extent2D,
    ) -> usize {
        let program = name;
        self.graph.pass(Pass {
            program,
            sampled: bind.sampled.to_vec(),
            storage: bind.storage.to_vec(),
            rewrites: false,
            fractions: false,
            samplers: samplers.to_vec(),
            constants,
            groups,
            indirect: None,
        })
    }

    /// Reads and updates its storage images.
    fn rewrite(
        &mut self,
        name: &'static str,
        bind: Bind<'_>,
        sampler: Sampler,
        constants: Constants,
        groups: vk::Extent2D,
    ) -> usize {
        let pass = self.pass(name, bind, &[sampler], constants, groups);
        self.graph.passes[pass].rewrites = true;
        pass
    }

    fn scratch(&mut self, extent: vk::Extent2D, format: vk::Format) -> Image {
        self.graph.image(extent, format, Origin::Scratch)
    }
}

/// `wide`: the device has workgroups of 512 invocations.
pub fn build(settings: &Settings, fast: bool, wide: bool) -> Result<Graph<&'static str>> {
    let source = settings.extent;
    // Interface detection works on 32×32 blocks of the pictures.
    let hud = blocks(source, 32, 32);
    let high = settings.encoding != Encoding::Sdr8;
    let picture = if high { HIGH } else { LOW };
    let mut c = Chain {
        graph: Graph::new(
            settings.extent,
            settings.encoding.format(),
            settings.destinations,
        ),
        fast,
        high,
    };
    let level = |level: usize| extent(FLOW.width >> level, FLOW.height >> level);
    let tiles = |i: usize| blocks(level(i), 8, 8);
    let quarter = level(QUARTER);
    let half_tiles = tiles(1);
    let patches = blocks(quarter, STRIDE, STRIDE);

    // The slot of the previous source keeps its own batch's results.
    let kept = Origin::Cleared(0);
    let luma = [(); 2].map(|()| -> Vec<Image> {
        let levels = (1..LEVELS).map(|i| c.graph.image(level(i), BYTE, kept));
        levels.collect()
    });
    let luma = |slot: usize, level: usize| luma[slot][level - 1];
    let samples = extent(quarter.width / 2 + 1, quarter.height / 2 + 1);
    let corners = [(); 2].map(|()| c.graph.image(samples, LOW, kept));
    let centers = [(); 2].map(|()| c.graph.image(quarter, LOW, kept));
    let top = LEVELS - 1;
    let raw: Vec<_> = (QUARTER..=top)
        .map(|i| c.scratch(tiles(i), VECTOR))
        .collect();
    let predicted: Vec<_> = (QUARTER..top)
        .map(|i| c.scratch(tiles(i), VECTOR))
        .collect();
    // The next pair's search reads this field before the filter replaces it.
    let filtered = c.graph.image(tiles(QUARTER), VECTOR, kept);
    let fine = c.scratch(half_tiles, VECTOR);
    let midpoint = c.scratch(half_tiles, HIGH);
    let patch_motion = c.scratch(patches, HIGH);
    let dense = c.scratch(quarter, HIGH);
    let competing = c.scratch(quarter, HIGH);
    // Two planes of 321×181 vertices, or for exposure changes one of them
    // and an 82×92 surface lattice.
    let light = c.scratch(extent(2 * 321, 181), vk::Format::R32G32B32A32_SFLOAT);
    let flags = c.graph.image(hud, vk::Format::R32_UINT, kept);
    let matte = c.graph.image(blocks(source, 2, 2), LOW, kept);
    // The sources without the interface, by slot. The older one keeps its
    // copy from the last pair, so only the newer one is copied as a whole.
    // Until both took part in a pair, more than one source came since.
    let clean = [(); 2].map(|()| c.graph.image(source, picture, kept));
    let since = c
        .graph
        .image(extent(1, 1), vk::Format::R32_UINT, Origin::Cleared(1));
    let first_table = {
        let motion = settings.halves("motion_weights_fp32", "motion_weights_fp16");
        let confidence = settings.halves("confidence_weights_fp32", "confidence_weights_fp16");
        let first = c.graph.table(&table(motion)?);
        c.graph.table(&table(confidence)?);
        first
    };
    let weights = Constants::Tables(first_table, 2);
    let none = Constants::None;
    use Sampler::{Edge, Nearest};

    let step = alternate(|new| {
        let storage = [
            luma(new, 1),
            luma(new, 2),
            luma(new, 3),
            corners[new],
            centers[new],
        ];
        let bind = Bind {
            sampled: &[new],
            storage: &storage,
        };
        c.pass("half_luma", bind, &[Edge], none, blocks(quarter, 16, 8))
    });
    let bind = Bind {
        sampled: &[],
        storage: &[since],
    };
    let count = c.pass("hud_count", bind, &[], none, extent(1, 1));
    c.graph.passes[count].rewrites = true;
    c.graph.source.push(vec![step, vec![count]]);
    let down = alternate(|new| {
        let bind = Bind {
            sampled: &[luma(new, 3)],
            storage: &[luma(new, 4), luma(new, 5), luma(new, 6)],
        };
        c.pass(
            "down_luma3",
            bind,
            &[Nearest],
            none,
            blocks(level(4), 16, 16),
        )
    });

    let mut levels = vec![down];
    // The full model keeps other values where this check leaves its own.
    let details = (fast && wide).then(|| {
        let details = [(); 2].map(|()| {
            c.graph
                .image(extent(321, 181), vk::Format::R32_SFLOAT, kept)
        });
        let detail = alternate(|new| {
            let bind = Bind {
                sampled: &[luma(new, 1)],
                storage: &[details[new]],
            };
            let pass = c.pass("vertex_detail", bind, &[Nearest], none, extent(21, 23));
            c.graph.passes[pass].fractions = true;
            pass
        });
        levels.push(detail);
        details
    });
    c.graph.source.push(levels);
    let mut pair: Vec<Batch> = Vec::new();
    // Motion and lighting keep the original pair. Synthesis projects the
    // cleaned one, which every output shares.
    let detect = alternate(|new| {
        let bind = Bind {
            sampled: &[1 - new, new, since],
            storage: &[flags, clean[1 - new], clean[new], matte],
        };
        c.rewrite(c.picture("hud_detect_kept"), bind, Nearest, none, hud)
    });
    let name = c.picture(settings.halves("hud_infer", "hud_infer_fp16"));
    let infer = alternate(|new| {
        let bind = Bind {
            sampled: &[1 - new, new, flags],
            storage: &[clean[1 - new], clean[new], matte],
        };
        c.rewrite(name, bind, Nearest, none, hud)
    });
    let fill = alternate(|new| {
        let bind = Bind {
            sampled: &[1 - new, new, flags, matte],
            storage: &[clean[1 - new], clean[new], since],
        };
        c.rewrite(c.picture("hud_fill_kept"), bind, Nearest, none, hud)
    });
    let structure = c.scratch(extent(288, 3), vk::Format::R32G32B32A32_SFLOAT);
    let compare = alternate(|new| {
        let bind = Bind {
            sampled: &[centers[1 - new], centers[new]],
            storage: &[structure],
        };
        let groups = extent(288, 1);
        c.pass("compare_structure", bind, &[Edge], none, groups)
    });
    for i in (QUARTER..=top).rev() {
        let name = if i == top {
            "coarse_wide_search"
        } else {
            settings.halves("half_search", "half_search_fp16")
        };
        let to = raw[i - QUARTER];
        let start = (i < top).then(|| predicted[i - QUARTER]);
        let step = alternate(|new| {
            let mut sampled = vec![luma(new, i), luma(1 - new, i)];
            if let Some(start) = start {
                sampled.extend([start, filtered]);
            }
            let bind = Bind {
                sampled: &sampled,
                storage: &[to],
            };
            c.pass(name, bind, &[Nearest], none, tiles(i))
        });
        pair.push(vec![step]);
        if i > QUARTER {
            let step = alternate(|new| {
                let bind = Bind {
                    sampled: &[luma(new, i), luma(1 - new, i), to],
                    storage: &[predicted[i - 1 - QUARTER]],
                };
                let groups = blocks(tiles(i - 1), 4, 4);
                c.pass("coarse_scale", bind, &[Nearest], none, groups)
            });
            pair.push(vec![step]);
        }
    }
    // The coarse levels of the search are too small to fill the GPU. The passes
    // beside them need no motion, so each runs together with one of these steps.
    for (batch, pass) in pair.iter_mut().zip([detect, compare, infer, fill]) {
        batch.push(pass);
    }
    let bind = Bind {
        sampled: &[raw[0]],
        storage: &[filtered],
    };
    let groups = blocks(tiles(QUARTER), 16, 4);
    let step = vec![c.pass("coarse_filter", bind, &[Nearest], none, groups)];
    pair.push(vec![step]);
    // One group for each 32-pixel search block. It splits the block where a
    // followed character shares it with the background.
    let name = c.quick("fine_search", "fine_search_fast");
    let step = alternate(|new| {
        let bind = Bind {
            sampled: &[luma(new, QUARTER), filtered, centers[new], centers[1 - new]],
            storage: &[fine],
        };
        c.pass(name, bind, &[Nearest], none, blocks(half_tiles, 2, 2))
    });
    pair.push(vec![step]);
    let name = c.quick("half_midpoint", "half_midpoint_fast");
    let step = alternate(|new| {
        let bind = Bind {
            sampled: &[luma(new, 1), luma(1 - new, 1), fine],
            storage: &[midpoint],
        };
        c.pass(name, bind, &[Nearest], none, blocks(half_tiles, 16, 8))
    });
    pair.push(vec![step]);
    let name = c.quick("full_fit_sdr8", "full_fit_sdr8_fast");
    let step = alternate(|new| {
        let old = 1 - new;
        let bind = Bind {
            sampled: &[luma(old, QUARTER), luma(new, QUARTER), midpoint, old, new],
            storage: &[patch_motion, competing],
        };
        c.pass(name, bind, &[Nearest], none, blocks(patches, 16, 8))
    });
    pair.push(vec![step]);
    let name = settings.halves("aggregate_motion_trust", "aggregate_motion_trust_fp16");
    let step = alternate(|new| {
        let old = 1 - new;
        let bind = Bind {
            sampled: &[
                luma(old, QUARTER),
                luma(new, QUARTER),
                patch_motion,
                luma(old, 1),
                luma(new, 1),
            ],
            storage: &[dense],
        };
        c.pass(name, bind, &BOTH, weights, blocks(quarter, 64, 8))
    });
    pair.push(vec![step]);

    let layers = alternate(|new| {
        let bind = Bind {
            sampled: &[centers[1 - new], centers[new], dense, structure],
            storage: &[competing],
        };
        c.rewrite("choose_layer_measured", bind, Edge, none, extent(1, 1))
    });
    pair.push(vec![layers]);
    if !fast {
        let step = alternate(|new| {
            let old = 1 - new;
            let bind = Bind {
                sampled: &[
                    corners[old],
                    corners[new],
                    dense,
                    centers[old],
                    centers[new],
                ],
                storage: &[competing],
            };
            c.rewrite("estimate", bind, Edge, none, blocks(quarter, 32, 8))
        });
        pair.push(vec![step]);
    }
    // One output per pair is always the midpoint. More outputs must agree
    // with each other, so all of them leave the midpoint corrections out.
    let single = settings.outputs == 1;
    let name = if single {
        c.quick("stroke_pan", "stroke_fast_pan")
    } else {
        c.quick("stroke", "stroke_fast")
    };
    let stroke = alternate(|new| {
        let bind = Bind {
            sampled: &[1 - new, new, dense],
            storage: &[competing],
        };
        c.rewrite(name, bind, Edge, none, blocks(UNITS, 64, 16))
    });
    pair.push(vec![stroke]);
    c.graph.pair = pair;

    // At most one of these two writes the lattice, whichever the scene needs.
    let time = Constants::Output;
    let name = match (fast, single) {
        (true, true) => "fit_vertices_fast_pan",
        (true, false) => "fit_vertices_fast",
        (false, _) => "fit_vertices",
    };
    let bind = Bind {
        sampled: &[dense, competing],
        storage: &[light],
    };
    let vertices = c.pass(
        name,
        bind,
        &[Edge],
        time,
        extent((321 * 181u32).div_ceil(128), 1),
    );
    let relight = alternate(|new| {
        let bind = Bind {
            sampled: &[1 - new, new, dense, competing],
            storage: &[light],
        };
        // 21×23 tiles of overlay vertices, then four scene vertices each.
        c.pass(
            "relight",
            bind,
            &BOTH,
            time,
            extent(21 * 23 + 82 * 92 / 4, 1),
        )
    });
    c.graph.passes[relight[0]].rewrites = true;
    c.graph.passes[relight[1]].rewrites = true;
    let mut first = vec![vec![vertices]];
    // Group counts for the variants of the synthesis, three words for each.
    let commands = fast.then(|| {
        let table = c.graph.table(&[0; 4 * 3]);
        let bind = Bind {
            sampled: &[competing],
            storage: &[],
        };
        let write = Constants::Buffer(table);
        let select = c.pass("synth_select", bind, &[Nearest], write, extent(1, 1));
        first.push(vec![select]);
        table
    });
    c.graph.shared = vec![first, vec![relight]];
    if let Some(details) = details {
        let check = alternate(|new| {
            let bind = Bind {
                sampled: &[
                    luma(1 - new, 1),
                    luma(new, 1),
                    dense,
                    competing,
                    flags,
                    details[1 - new],
                    details[new],
                ],
                storage: &[light],
            };
            let index = c.pass("check_vertices", bind, &BOTH, time, extent(11, 12));
            let pass = &mut c.graph.passes[index];
            pass.rewrites = true;
            pass.fractions = true;
            index
        });
        c.graph.shared.push(vec![check]);
    }

    // The variants of the synthesis and their commands, see draw_parts.glsl.
    // The full model has one shader for all pictures.
    let middle: &[(_, usize)] = match (fast, single) {
        (false, true) => &[("synth_plain_evidence_pan", 0)],
        (false, false) => &[("synth_plain_evidence", 0)],
        (true, true) => &[
            ("synth_plain_ordinary", 0),
            ("synth_plain_turn", 1),
            ("synth_plain_rest", 2),
        ],
        (true, false) => &[("synth_plain_ordinary", 0), ("synth_plain_other", 3)],
    };
    let timed: &[(_, usize)] = if fast {
        &[("synth_timed_ordinary", 0), ("synth_timed_other", 3)]
    } else {
        &[("synth_timed", 0)]
    };
    for index in 0..settings.destinations {
        let to = Graph::<&'static str>::destination(index);
        let mut synthesize = |variants: &[(&'static str, usize)], constants| -> Vec<Batch> {
            let steps = variants.iter().enumerate().map(|(i, &(name, command))| {
                vec![alternate(|new| {
                    let bind = Bind {
                        sampled: &[clean[1 - new], clean[new], dense, competing, light],
                        storage: &[to],
                    };
                    let name = c.picture(name);
                    let pass = c.pass(name, bind, &BOTH, constants, blocks(UNITS, 64, 16));
                    let pass = &mut c.graph.passes[pass];
                    // A later one adds to the picture of the ones before.
                    pass.rewrites = i > 0;
                    pass.indirect = commands.map(|table| (table, command));
                    c.graph.passes.len() - 1
                })]
            });
            steps.collect()
        };
        let [mut halfway, mut between] = [synthesize(middle, none), synthesize(timed, time)];
        let restore = alternate(|new| {
            let bind = Bind {
                sampled: &[1 - new, new, flags, clean[1 - new], clean[new]],
                storage: &[to],
            };
            c.rewrite(c.picture("hud_restore"), bind, Nearest, time, hud)
        });
        halfway.push(vec![restore.clone()]);
        between.push(vec![restore]);
        c.graph.midpoint.push(halfway);
        c.graph.finish.push(between);
    }
    Ok(c.graph)
}
