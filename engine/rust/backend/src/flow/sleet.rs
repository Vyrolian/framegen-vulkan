// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Sleet: a fixed motion grid with trained weights, layered foreground and
//! camera motion, and a separate model that finds and restores the interface.
use super::*;
use crate::graph::Batch;

const LEVELS: usize = 7;
const QUARTER: usize = 2;
const EIGHTH: usize = 3;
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

/// Finds where each part of the newer source was in the older one by comparing
/// learned features of the whole picture. Its reach needs no search window, so
/// it can follow turns and jumps that the tile search misses.
struct Seed {
    /// Features of the fine and coarse grid and the keys, by source slot.
    fine: [Image; 2],
    body: [Image; 2],
    keys: [Image; 2],
    /// Pixels from the newer to the older source for each quarter level tile,
    /// and the logarithm of the expected error. Kept for the next pair.
    motion: Image,
}

impl Seed {
    const FINE: vk::Extent2D = extent(112, 58);
    const COARSE: vk::Extent2D = extent(56, 29);
    /// Channels of each grid and of the keys, four to a texel. The groups of
    /// four lie side by side in an image.
    const FINE4: u32 = 8;
    const COARSE4: u32 = 16;
    const KEY4: u32 = 12;

    fn new(c: &mut Chain<'_>, kept: Origin) -> Self {
        let mut keep =
            |size, groups| [(); 2].map(|()| c.graph.image(wide(size, groups), HIGH, kept));
        Self {
            fine: keep(Self::FINE, Self::FINE4),
            body: keep(Self::COARSE, Self::COARSE4),
            keys: keep(Self::COARSE, Self::KEY4),
            motion: c.graph.image(Self::FINE, HIGH, kept),
        }
    }

    /// A light layer. Each subgroup computes one of the groups of channels
    /// for 8×4 cells.
    fn layer(
        c: &mut Chain<'_>,
        names: [&'static str; 2],
        weights: Constants,
        bind: Bind<'_>,
        (size, groups): (vk::Extent2D, u32),
    ) -> usize {
        let name = c.settings.halves(names[0], names[1]);
        let samplers: &[_] = match names[0] {
            "seed_first" => &[Sampler::Edge],
            _ => &[],
        };
        // Matrices take 32 cells at once.
        let run = match weights {
            Constants::Buffer(_) if c.settings.half => {
                extent((size.width * size.height).div_ceil(32), 1)
            }
            _ => wide(blocks(size, 8, 4), groups),
        };
        c.pass(name, bind, samplers, weights, run)
    }

    /// Adds a 3×3 convolution of the features to them.
    fn residual(
        c: &mut Chain<'_>,
        names: [&'static str; 2],
        weights: Constants,
        from: Image,
        to: Image,
    ) -> usize {
        let (size, groups) = match names[0] {
            "seed_residual_fine" => (Self::FINE, Self::FINE4),
            _ => (Self::COARSE, Self::COARSE4),
        };
        // Matrices take 32 cells at once.
        let run = if c.settings.half {
            extent((size.width * size.height).div_ceil(32), 1)
        } else {
            wide(blocks(size, 8, 4), groups)
        };
        let bind = Bind {
            sampled: &[from],
            storage: &[to],
        };
        let name = c.settings.halves(names[0], names[1]);
        c.pass(name, bind, &[], weights, run)
    }

    fn uniform(c: &mut Chain<'_>, name: &str) -> Result<Constants> {
        Ok(Constants::Tables(c.graph.table(&table(name, true)?), 1))
    }

    fn buffer(c: &mut Chain<'_>, name: &str) -> Result<Constants> {
        Ok(Constants::Buffer(c.graph.table(&table(name, true)?)))
    }

    /// Everything that depends on one source only.
    fn encode(&self, c: &mut Chain<'_>, centers: [Image; 2]) -> Result<()> {
        let first = c.scratch(wide(Self::FINE, Self::FINE4), HIGH);
        let coarse = c.scratch(wide(Self::COARSE, Self::COARSE4), HIGH);
        let weights = Self::buffer(c, "seed_weights_first")?;
        let step = alternate(|new| {
            let bind = Bind {
                sampled: &[centers[new]],
                storage: &[first],
            };
            let size = (Self::FINE, Self::FINE4);
            Self::layer(c, ["seed_first", "seed_first_fp16"], weights, bind, size)
        });
        c.graph.source.push(vec![step]);
        let weights = Self::buffer(c, "seed_weights_fine")?;
        let names = ["seed_residual_fine", "seed_residual_fine_fp16"];
        let step = alternate(|new| Self::residual(c, names, weights, first, self.fine[new]));
        c.graph.source.push(vec![step]);
        let weights = Self::buffer(c, "seed_weights_coarse")?;
        let step = alternate(|new| {
            let bind = Bind {
                sampled: &[self.fine[new]],
                storage: &[coarse],
            };
            let size = (Self::COARSE, Self::COARSE4);
            Self::layer(c, ["seed_coarse", "seed_coarse_fp16"], weights, bind, size)
        });
        c.graph.source.push(vec![step]);
        let weights = Self::buffer(c, "seed_weights_body")?;
        let names = ["seed_residual1", "seed_residual1_fp16"];
        let step = alternate(|new| Self::residual(c, names, weights, coarse, self.body[new]));
        c.graph.source.push(vec![step]);
        let weights = Self::uniform(c, "seed_weights_key")?;
        let step = alternate(|new| {
            let bind = Bind {
                sampled: &[self.body[new]],
                storage: &[self.keys[new]],
            };
            Self::layer(
                c,
                ["seed_key", "seed_key_fp16"],
                weights,
                bind,
                (Self::COARSE, 1),
            )
        });
        c.graph.source.push(vec![step]);
        Ok(())
    }

    /// Match the two newest sources.
    fn compare(&self, c: &mut Chain<'_>, pair: &mut Vec<Batch>) -> Result<()> {
        let [found, corrected] = [(); 2].map(|()| c.scratch(Self::COARSE, HIGH));
        let state = [(); 2].map(|()| c.scratch(wide(Self::COARSE, Self::COARSE4), HIGH));
        let detail = c.scratch(wide(Self::COARSE, Self::FINE4), HIGH);
        let fine = [(); 2].map(|()| c.scratch(wide(Self::FINE, Self::FINE4), HIGH));

        let weights = Self::uniform(c, "seed_weights_sharpness")?;
        let name = c.settings.halves("seed_match", "seed_match_fp16");
        let cells = if c.settings.half {
            extent((Self::COARSE.width * Self::COARSE.height).div_ceil(32), 1)
        } else {
            Self::COARSE
        };
        let step = alternate(|new| {
            let bind = Bind {
                sampled: &[self.keys[new], self.keys[1 - new]],
                storage: &[found],
            };
            c.pass(name, bind, &[], weights, cells)
        });
        pair.push(vec![step]);
        let weights = Self::buffer(c, "seed_weights_mix")?;
        let step = alternate(|new| {
            let bind = Bind {
                sampled: &[
                    self.keys[new],
                    self.keys[1 - new],
                    self.body[new],
                    found,
                    self.motion,
                ],
                storage: &[state[0]],
            };
            let size = (Self::COARSE, Self::COARSE4);
            Self::layer(c, ["seed_mix", "seed_mix_fp16"], weights, bind, size)
        });
        pair.push(vec![step]);
        // An even number of steps, so the result is back in the first image.
        for (i, (names, weights)) in [
            (
                ["seed_residual1", "seed_residual1_fp16"],
                "seed_weights_spread0",
            ),
            (
                ["seed_residual2", "seed_residual2_fp16"],
                "seed_weights_spread1",
            ),
            (
                ["seed_residual4", "seed_residual4_fp16"],
                "seed_weights_spread2",
            ),
            (
                ["seed_residual8", "seed_residual8_fp16"],
                "seed_weights_spread3",
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let weights = Self::buffer(c, weights)?;
            let pass = Self::residual(c, names, weights, state[i % 2], state[1 - i % 2]);
            pair.push(vec![vec![pass]]);
        }
        let weights = Self::uniform(c, "seed_weights_correct")?;
        let bind = Bind {
            sampled: &[state[0], found],
            storage: &[detail, corrected],
        };
        let size = (Self::COARSE, Self::FINE4 + 1);
        let pass = Self::layer(
            c,
            ["seed_correct", "seed_correct_fp16"],
            weights,
            bind,
            size,
        );
        pair.push(vec![vec![pass]]);
        let weights = Self::buffer(c, "seed_weights_refine")?;
        let step = alternate(|new| {
            let bind = Bind {
                sampled: &[self.fine[new], self.fine[1 - new], detail, corrected],
                storage: &[fine[0]],
            };
            let size = (Self::FINE, Self::FINE4);
            Self::layer(c, ["seed_refine", "seed_refine_fp16"], weights, bind, size)
        });
        pair.push(vec![step]);
        let names = ["seed_residual_fine", "seed_residual_fine_fp16"];
        for (i, weights) in ["seed_weights_refine1", "seed_weights_refine2"]
            .into_iter()
            .enumerate()
        {
            let weights = Self::buffer(c, weights)?;
            let pass = Self::residual(c, names, weights, fine[i], fine[1 - i]);
            pair.push(vec![vec![pass]]);
        }
        let weights = Self::uniform(c, "seed_weights_answer")?;
        let bind = Bind {
            sampled: &[fine[0], corrected],
            storage: &[self.motion],
        };
        let names = ["seed_answer", "seed_answer_fp16"];
        let pass = Self::layer(c, names, weights, bind, (Self::FINE, 1));
        pair.push(vec![vec![pass]]);
        Ok(())
    }
}

/// Room for this many images or groups side by side.
const fn wide(size: vk::Extent2D, count: u32) -> vk::Extent2D {
    extent(size.width * count, size.height)
}

/// With `network`, a trained network first finds the motion over the whole
/// picture, and two levels of the tile search are enough. Without it, the tile
/// search starts at the coarsest level.
pub fn build(settings: &Settings, fast: bool, network: bool) -> Result<Graph<Program>> {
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
    let top = if network { EIGHTH } else { LEVELS - 1 };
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
    let flags = c.graph.image(HUD, vk::Format::R32_UINT, kept);
    let matte = c.graph.image(extent(1280, 720), LOW, kept);
    // The sources without the interface, by slot. The older one keeps its
    // copy from the last pair, so only the newer one is copied as a whole.
    // Until both took part in a pair, more than one source came since.
    let clean = [(); 2].map(|()| c.graph.image(source, LOW, kept));
    let since = c
        .graph
        .image(extent(1, 1), vk::Format::R32_UINT, Origin::Cleared(1));
    let first_table = {
        let motion = settings.halves("motion_weights_fp32", "motion_weights_fp16");
        let confidence = settings.halves("confidence_weights_fp32", "confidence_weights_fp16");
        let first = c.graph.table(&table(motion, true)?);
        c.graph.table(&table(confidence, true)?);
        first
    };
    let weights = Constants::Tables(first_table, 2);
    let net = network.then(|| Seed::new(&mut c, kept));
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

    let mut pair: Vec<Batch> = Vec::new();
    if let Some(net) = &net {
        net.encode(&mut c, centers)?;
        // Together with the first layer of the network.
        c.graph.source[1].push(down);
        net.compare(&mut c, &mut pair)?;
    } else {
        c.graph.source.push(vec![down]);
    }
    // The network's motion, for the passes that read it as their last image.
    let expected = net.as_ref().map(|net| net.motion);
    // Motion and lighting keep the original pair. Synthesis projects the
    // cleaned one, which every output shares.
    let detect = alternate(|new| {
        let bind = Bind {
            sampled: &[1 - new, new, since],
            storage: &[flags, clean[1 - new], clean[new], matte],
        };
        c.rewrite("hud_detect_kept", bind, Nearest, none, HUD)
    });
    let name = settings.halves("hud_infer", "hud_infer_fp16");
    let infer = alternate(|new| {
        let bind = Bind {
            sampled: &[1 - new, new, flags],
            storage: &[clean[1 - new], clean[new], matte],
        };
        c.rewrite(name, bind, Nearest, none, HUD)
    });
    let fill = alternate(|new| {
        let bind = Bind {
            sampled: &[1 - new, new, flags, matte],
            storage: &[clean[1 - new], clean[new], since],
        };
        c.rewrite("hud_fill_kept", bind, Nearest, none, HUD)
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
    let mut beside = vec![detect, compare, infer, fill];
    let brightness = network.then(|| {
        let brightness = c.scratch(extent(1, 1), VECTOR);
        beside.push(alternate(|new| {
            let bind = Bind {
                sampled: &[luma(new, LEVELS - 1), luma(1 - new, LEVELS - 1)],
                storage: &[brightness],
            };
            c.pass("brightness", bind, &[Nearest], none, extent(1, 1))
        }));
        brightness
    });
    for i in (QUARTER..=top).rev() {
        let [name, half] = match (network, i == top) {
            (true, true) => ["tile_search_start", "tile_search_start_fp16"],
            (true, false) => ["tile_search", "tile_search_fp16"],
            (false, true) => ["coarse_wide_search"; 2],
            (false, false) => ["half_search", "half_search_fp16"],
        };
        let name = settings.halves(name, half);
        let to = raw[i - QUARTER];
        let start = if i == top {
            brightness
        } else {
            Some(predicted[i - QUARTER])
        };
        let step = alternate(|new| {
            let mut sampled = vec![luma(new, i), luma(1 - new, i)];
            if let Some(start) = start {
                sampled.extend([start, filtered]);
            }
            sampled.extend(expected);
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
    // The first steps of a pair, the network's layers or the coarse levels of
    // the search, are too small to fill the GPU. The passes beside them need no
    // motion, so each runs together with one of these steps.
    for (batch, pass) in pair.iter_mut().zip(beside) {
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
    let name = if network {
        c.quick("fine_search_seed", "fine_search_seed_fast")
    } else {
        c.quick("fine_search", "fine_search_fast")
    };
    let step = alternate(|new| {
        let mut sampled = vec![luma(new, QUARTER), filtered, centers[new], centers[1 - new]];
        sampled.extend(expected);
        let bind = Bind {
            sampled: &sampled,
            storage: &[fine],
        };
        c.pass(name, bind, &[Nearest], none, blocks(half_tiles, 2, 2))
    });
    pair.push(vec![step]);
    let name = if network {
        c.quick("half_midpoint_follow", "half_midpoint_follow_fast")
    } else {
        c.quick("half_midpoint", "half_midpoint_fast")
    };
    let step = alternate(|new| {
        let bind = Bind {
            sampled: &[luma(new, 1), luma(1 - new, 1), fine],
            storage: &[midpoint],
        };
        c.pass(name, bind, &[Nearest], none, blocks(half_tiles, 16, 8))
    });
    pair.push(vec![step]);
    let name = if network {
        c.quick("full_fit_follow_sdr8", "full_fit_follow_sdr8_fast")
    } else {
        c.quick("full_fit_sdr8", "full_fit_sdr8_fast")
    };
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

    let name = if network {
        "choose_layer_network"
    } else {
        "choose_layer_measured"
    };
    let layers = alternate(|new| {
        let mut sampled = vec![centers[1 - new], centers[new], dense, structure];
        sampled.extend(expected);
        let bind = Bind {
            sampled: &sampled,
            storage: &[competing],
        };
        c.rewrite(name, bind, Edge, none, extent(1, 1))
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
        c.rewrite(name, bind, Edge, none, blocks(source, 64, 16))
    });
    pair.push(vec![stroke]);
    c.graph.pair = pair;

    // At most one of these two writes the lattice, whichever the scene needs.
    let time = Constants::Output;
    let mut sampled = vec![dense, competing];
    let name = match (fast, single) {
        (true, true) => {
            sampled.extend(expected);
            if network {
                "fit_vertices_seed_fast_pan"
            } else {
                "fit_vertices_fast_pan"
            }
        }
        (true, false) => "fit_vertices_fast",
        (false, _) => "fit_vertices",
    };
    let bind = Bind {
        sampled: &sampled,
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

    // The variants of the synthesis and their commands, see draw_parts.glsl.
    // The full model has one shader for all pictures.
    let middle: &[(_, usize)] = match (fast, network, single) {
        (false, _, true) => &[("synth_plain_evidence_pan", 0)],
        (false, _, false) => &[("synth_plain_evidence", 0)],
        (true, true, true) => &[
            ("synth_plain_ordinary_margin", 0),
            ("synth_plain_turn_margin", 1),
            ("synth_plain_rest_margin", 2),
        ],
        (true, true, false) => &[
            ("synth_plain_ordinary_margin", 0),
            ("synth_plain_other_margin", 3),
        ],
        (true, false, true) => &[
            ("synth_plain_ordinary", 0),
            ("synth_plain_turn", 1),
            ("synth_plain_rest", 2),
        ],
        (true, false, false) => &[("synth_plain_ordinary", 0), ("synth_plain_other", 3)],
    };
    let timed: &[(_, usize)] = match (fast, network) {
        (false, _) => &[("synth_timed", 0)],
        (true, true) => &[
            ("synth_timed_ordinary_margin", 0),
            ("synth_timed_other_margin", 3),
        ],
        (true, false) => &[("synth_timed_ordinary", 0), ("synth_timed_other", 3)],
    };
    for index in 0..settings.destinations {
        let to = Graph::<Program>::destination(index);
        let mut synthesize = |variants: &[(&'static str, usize)], constants| -> Vec<Batch> {
            let steps = variants.iter().enumerate().map(|(i, &(name, command))| {
                vec![alternate(|new| {
                    let bind = Bind {
                        sampled: &[clean[1 - new], clean[new], dense, competing, light],
                        storage: &[to],
                    };
                    let pass = c.pass(name, bind, &BOTH, constants, blocks(source, 64, 16));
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
            c.rewrite("hud_restore", bind, Nearest, time, HUD)
        });
        halfway.push(vec![restore.clone()]);
        between.push(vec![restore]);
        c.graph.midpoint.push(halfway);
        c.graph.finish.push(between);
    }
    Ok(c.graph)
}
