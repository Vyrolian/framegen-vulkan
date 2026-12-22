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
/// Interface detection works on 32×32 blocks of the 2560×1440 source.
const HUD: vk::Extent2D = extent(2560 / 32, 1440 / 32);
/// One fitted patch covers 4×4 cells of the quarter level.
const STRIDE: u32 = 4;

struct Chain<'a> {
    graph: Graph<Program>,
    settings: &'a Settings,
    fast: bool,
}

impl Chain<'_> {
    /// The fast model's own variant of a shader.
    fn quick(&self, full: &'static str, fast: &'static str) -> &'static str {
        if self.fast {
            fast
        } else {
            full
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
        let program = Program::Sleet(name);
        add(&mut self.graph, program, bind, samplers, constants, groups)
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

pub fn build(settings: &Settings, fast: bool) -> Result<Graph<Program>> {
    let source = settings.extent;
    if (source.width, source.height) != (2560, 1440) || settings.encoding != Encoding::Sdr8 {
        return Err(Error::new("Sleet supports 2560×1440 in 8-bit SDR only"));
    }
    let mut c = Chain {
        graph: Graph::new(source, settings.encoding.format(), settings.destinations),
        settings,
        fast,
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
    let raw: Vec<_> = (QUARTER..LEVELS)
        .map(|i| c.scratch(tiles(i), VECTOR))
        .collect();
    let seed: Vec<_> = (QUARTER..LEVELS - 1)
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
    let flags = c.scratch(HUD, vk::Format::R32_UINT);
    let matte = c.scratch(extent(1280, 720), LOW);
    let clean = [(); 2].map(|()| c.scratch(source, LOW));
    let first_table = {
        let motion = settings.halves("motion_weights_fp32", "motion_weights_fp16");
        let confidence = settings.halves("confidence_weights_fp32", "confidence_weights_fp16");
        let first = c.graph.table(&table(motion, true)?);
        c.graph.table(&table(confidence, true)?);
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
    c.graph.source.push(vec![step]);
    let step = alternate(|new| {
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
    c.graph.source.push(vec![step]);

    let mut pair: Vec<Batch> = Vec::new();
    for i in (QUARTER..LEVELS).rev() {
        let seeded = i + 1 < LEVELS;
        let step = alternate(|new| {
            let mut sampled = vec![luma(new, i), luma(1 - new, i)];
            let name = if seeded {
                sampled.extend([seed[i - QUARTER], filtered]);
                c.settings.halves("half_search", "half_search_fp16")
            } else {
                "coarse_wide_search"
            };
            let bind = Bind {
                sampled: &sampled,
                storage: &[raw[i - QUARTER]],
            };
            c.pass(name, bind, &[Nearest], none, tiles(i))
        });
        pair.push(vec![step]);
        let step = if i == QUARTER {
            let bind = Bind {
                sampled: &[raw[0]],
                storage: &[filtered],
            };
            vec![c.pass(
                "coarse_filter",
                bind,
                &[Nearest],
                none,
                blocks(tiles(i), 16, 4),
            )]
        } else {
            alternate(|new| {
                let bind = Bind {
                    sampled: &[luma(new, i), luma(1 - new, i), raw[i - QUARTER]],
                    storage: &[seed[i - 1 - QUARTER]],
                };
                c.pass(
                    "coarse_scale",
                    bind,
                    &[Nearest],
                    none,
                    blocks(tiles(i - 1), 4, 4),
                )
            })
        };
        pair.push(vec![step]);
    }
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

    // Scene classification and interface detection use separate images, so
    // the GPU may run them together. So may the next two.
    let layers = alternate(|new| {
        let bind = Bind {
            sampled: &[centers[1 - new], centers[new], dense],
            storage: &[competing],
        };
        c.rewrite("choose_layer", bind, Edge, none, extent(1, 1))
    });
    // Motion and lighting keep the original pair. Synthesis projects the
    // cleaned one, which every output shares.
    let detect = alternate(|new| {
        let bind = Bind {
            sampled: &[1 - new, new],
            storage: &[flags, clean[0], clean[1], matte],
        };
        c.pass("hud_detect", bind, &[Nearest], none, HUD)
    });
    pair.push(vec![layers, detect]);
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
        c.rewrite(name, bind, Edge, none, blocks(source, 64, 16))
    });
    let name = settings.halves("hud_infer", "hud_infer_fp16");
    let infer = alternate(|new| {
        let bind = Bind {
            sampled: &[1 - new, new, flags],
            storage: &[clean[0], clean[1], matte],
        };
        c.rewrite(name, bind, Nearest, none, HUD)
    });
    pair.push(vec![stroke, infer]);
    let step = alternate(|new| {
        let bind = Bind {
            sampled: &[1 - new, new, flags, matte],
            storage: &clean,
        };
        c.rewrite("hud_fill", bind, Nearest, none, HUD)
    });
    pair.push(vec![step]);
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
    c.graph.shared = vec![vec![vec![vertices]], vec![relight]];

    let name = if single {
        c.quick("synth_plain_evidence_pan", "synth_plain_evidence_fast_pan")
    } else {
        c.quick("synth_plain_evidence", "synth_plain_evidence_fast")
    };
    let timed = c.quick("synth_timed", "synth_timed_fast");
    for index in 0..settings.destinations {
        let to = Graph::<Program>::destination(index);
        let mut synthesize = |name, constants| {
            let bind = Bind {
                sampled: &[clean[0], clean[1], dense, competing, light],
                storage: &[to],
            };
            vec![c.pass(name, bind, &BOTH, constants, blocks(source, 64, 16))]
        };
        let [halfway, between] = [synthesize(name, none), synthesize(timed, time)];
        let restore = alternate(|new| {
            let bind = Bind {
                sampled: &[1 - new, new, flags, clean[0], clean[1]],
                storage: &[to],
            };
            c.rewrite("hud_restore", bind, Nearest, time, HUD)
        });
        c.graph
            .midpoint
            .push(vec![vec![halfway], vec![restore.clone()]]);
        c.graph.finish.push(vec![vec![between], vec![restore]]);
    }
    Ok(c.graph)
}
