// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Sleet: a fixed motion grid with trained weights, layered foreground and
//! camera motion, and a separate model that finds and restores the interface.
use super::*;
use crate::graph::Batch;
use Sampler::{Edge, Nearest};

const LEVELS: usize = 7;
const QUARTER: usize = 2;
/// Every level of this pyramid has whole dimensions.
const FLOW: vk::Extent2D = extent(3584, 1856);
const _: () = assert!(FLOW.width.is_multiple_of(64) && FLOW.height.is_multiple_of(64));
/// One fitted patch covers 4×4 cells of the quarter level.
const STRIDE: u32 = 4;

/// What the synthesis counts in, whatever the size of the pictures is.
const UNITS: vk::Extent2D = extent(2560, 1440);

/// The graph under construction, and what its passes depend on.
struct Chain<'a> {
    graph: Graph<&'static str>,
    settings: &'a Settings,
    fast: bool,
    /// The pictures have more than 8 bits.
    high: bool,
    /// One output for each pair. It is always the midpoint. More outputs must
    /// agree with each other, so all of them leave the midpoint corrections
    /// out.
    single: bool,
}

impl<'a> Chain<'a> {
    fn new(settings: &'a Settings, fast: bool) -> Self {
        Self {
            graph: Graph::new(
                settings.extent,
                settings.encoding.format(),
                settings.destinations,
            ),
            settings,
            fast,
            high: settings.encoding != Encoding::Sdr8,
            single: settings.outputs == 1,
        }
    }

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
        if self.settings.packed_output {
            match name {
                "hud_restore" => return "hud_restore_packed",
                "synth_plain_evidence" => return "synth_plain_evidence_packed",
                "synth_plain_evidence_pan" => return "synth_plain_evidence_pan_packed",
                "synth_plain_ordinary" => return "synth_plain_ordinary_packed",
                "synth_plain_turn" => return "synth_plain_turn_packed",
                "synth_plain_rest" => return "synth_plain_rest_packed",
                "synth_plain_other" => return "synth_plain_other_packed",
                "synth_timed" => return "synth_timed_packed",
                "synth_timed_ordinary" => return "synth_timed_ordinary_packed",
                "synth_timed_other" => return "synth_timed_other_packed",
                _ => {}
            }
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
        self.graph.pass(Pass {
            program: name,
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

    /// The slot of the previous source keeps its own batch's results.
    fn kept(&mut self, extent: vk::Extent2D, format: vk::Format) -> Image {
        self.graph.image(extent, format, Origin::Cleared(0))
    }

    fn kept_twice(&mut self, extent: vk::Extent2D, format: vk::Format) -> [Image; 2] {
        [(); 2].map(|()| self.kept(extent, format))
    }

    /// Interface detection works on 32×32 blocks of the pictures.
    fn hud(&self) -> vk::Extent2D {
        blocks(self.settings.extent, 32, 32)
    }
}

const TOP: usize = LEVELS - 1;

const fn level(level: usize) -> vk::Extent2D {
    extent(FLOW.width >> level, FLOW.height >> level)
}

/// Blocks of 8×8 in a level.
fn tiles(i: usize) -> vk::Extent2D {
    blocks(level(i), 8, 8)
}

/// What the passes hand to each other. Pairs belong to the two sources.
struct Images {
    luma: [Vec<Image>; 2],
    corners: [Image; 2],
    centers: [Image; 2],
    /// The search's results and starts, from the quarter level on.
    raw: Vec<Image>,
    predicted: Vec<Image>,
    /// The next pair's search reads this field before the filter replaces it.
    filtered: Image,
    fine: Image,
    midpoint: Image,
    patch_motion: Image,
    dense: Image,
    competing: Image,
    /// Two planes of 321×181 vertices, or for exposure changes one of them
    /// and an 82×92 surface lattice.
    light: Image,
    flags: Image,
    matte: Image,
    /// The sources without the interface. The older one keeps its copy from
    /// the last pair, so only the newer one is copied as a whole.
    clean: [Image; 2],
    /// Until both sources took part in a pair, more than one came since.
    since: Image,
    /// Only for the check of the fitted motion.
    details: Option<[Image; 2]>,
    structure: Image,
}

impl Images {
    /// `checked`: the fitted motion gets checked.
    fn new(c: &mut Chain<'_>, checked: bool) -> Self {
        let source = c.settings.extent;
        let quarter = level(QUARTER);
        let picture = if c.high { HIGH } else { LOW };
        Self {
            luma: [(); 2].map(|()| (1..LEVELS).map(|i| c.kept(level(i), BYTE)).collect()),
            corners: c.kept_twice(extent(quarter.width / 2 + 1, quarter.height / 2 + 1), LOW),
            centers: c.kept_twice(quarter, LOW),
            raw: (QUARTER..=TOP)
                .map(|i| c.scratch(tiles(i), VECTOR))
                .collect(),
            predicted: (QUARTER..TOP)
                .map(|i| c.scratch(tiles(i), VECTOR))
                .collect(),
            filtered: c.kept(tiles(QUARTER), VECTOR),
            fine: c.scratch(tiles(1), VECTOR),
            midpoint: c.scratch(tiles(1), HIGH),
            patch_motion: c.scratch(blocks(quarter, STRIDE, STRIDE), HIGH),
            dense: c.scratch(quarter, HIGH),
            competing: c.scratch(quarter, HIGH),
            light: c.scratch(extent(2 * 321, 181), vk::Format::R32G32B32A32_SFLOAT),
            flags: c.kept(c.hud(), vk::Format::R32_UINT),
            matte: c.kept(blocks(source, 2, 2), LOW),
            clean: c.kept_twice(source, picture),
            since: c
                .graph
                .image(extent(1, 1), vk::Format::R32_UINT, Origin::Cleared(1)),
            details: checked.then(|| c.kept_twice(extent(321, 181), vk::Format::R32_SFLOAT)),
            structure: c.scratch(extent(288, 3), vk::Format::R32G32B32A32_SFLOAT),
        }
    }

    fn luma(&self, slot: usize, level: usize) -> Image {
        self.luma[slot][level - 1]
    }
}

/// `wide`: the device has workgroups of 512 invocations.
pub fn build(settings: &Settings, fast: bool, wide: bool) -> Result<Graph<&'static str>> {
    let mut c = Chain::new(settings, fast);
    // The full model keeps other values where this check leaves its own.
    let i = Images::new(&mut c, fast && wide);
    let motion = settings.halves("motion_weights_fp32", "motion_weights_fp16");
    let confidence = settings.halves("confidence_weights_fp32", "confidence_weights_fp16");
    let weights = Constants::Tables(c.graph.table(&table(motion)?), 2);
    c.graph.table(&table(confidence)?);

    read_source(&mut c, &i);
    let beside = find_interface(&mut c, &i);
    search(&mut c, &i);
    // The coarse levels of the search are too small to fill the GPU. The
    // passes beside them need no motion, so each runs together with one of
    // these steps.
    for (batch, pass) in c.graph.pair.iter_mut().zip(beside) {
        batch.push(pass);
    }
    refine(&mut c, &i, weights);
    let commands = fit(&mut c, &i);
    // Finish each output before drawing the next one. Only the background
    // of tiles selected for restoration needs an intermediate float image.
    let background = settings
        .packed_output
        .then(|| c.scratch(settings.extent, HIGH));
    for index in 0..settings.destinations {
        if settings.packed_output {
            c.graph.images[Graph::<&str>::destination(index)].format =
                vk::Format::A2B10G10R10_UNORM_PACK32;
        }
        synthesize(&mut c, &i, index, commands, background);
    }
    Ok(c.graph)
}

/// The pyramid and the colors of each new source.
fn read_source(c: &mut Chain<'_>, i: &Images) {
    let none = Constants::None;
    let step = alternate(|new| {
        let storage = [
            i.luma(new, 1),
            i.luma(new, 2),
            i.luma(new, 3),
            i.corners[new],
            i.centers[new],
        ];
        let bind = Bind {
            sampled: &[new],
            storage: &storage,
        };
        let groups = blocks(level(QUARTER), 16, 8);
        c.pass("half_luma", bind, &[Edge], none, groups)
    });
    let bind = Bind {
        sampled: &[],
        storage: &[i.since],
    };
    let count = c.pass("hud_count", bind, &[], none, extent(1, 1));
    c.graph.passes[count].rewrites = true;
    c.graph.source.push(vec![step, vec![count]]);
    let down = alternate(|new| {
        let bind = Bind {
            sampled: &[i.luma(new, 3)],
            storage: &[i.luma(new, 4), i.luma(new, 5), i.luma(new, 6)],
        };
        let groups = blocks(level(4), 16, 16);
        c.pass("down_luma3", bind, &[Nearest], none, groups)
    });
    let mut levels = vec![down];
    if let Some(details) = i.details {
        levels.push(alternate(|new| {
            let bind = Bind {
                sampled: &[i.luma(new, 1)],
                storage: &[details[new]],
            };
            let pass = c.pass("vertex_detail", bind, &[Nearest], none, extent(21, 23));
            c.graph.passes[pass].fractions = true;
            pass
        }));
    }
    c.graph.source.push(levels);
}

/// Four steps that need no motion, in their order. The motion and the
/// lighting use the original pair. The synthesis projects the cleaned one,
/// which every output shares.
fn find_interface(c: &mut Chain<'_>, i: &Images) -> [Step; 4] {
    let (none, hud) = (Constants::None, c.hud());
    let detect = alternate(|new| {
        let bind = Bind {
            sampled: &[1 - new, new, i.since],
            storage: &[i.flags, i.clean[1 - new], i.clean[new], i.matte],
        };
        c.rewrite(c.picture("hud_detect_kept"), bind, Nearest, none, hud)
    });
    let name = c.picture(c.settings.halves("hud_infer", "hud_infer_fp16"));
    let infer = alternate(|new| {
        let bind = Bind {
            sampled: &[1 - new, new, i.flags],
            storage: &[i.clean[1 - new], i.clean[new], i.matte],
        };
        c.rewrite(name, bind, Nearest, none, hud)
    });
    let fill = alternate(|new| {
        let bind = Bind {
            sampled: &[1 - new, new, i.flags, i.matte],
            storage: &[i.clean[1 - new], i.clean[new], i.since],
        };
        c.rewrite(c.picture("hud_fill_kept"), bind, Nearest, none, hud)
    });
    let compare = alternate(|new| {
        let bind = Bind {
            sampled: &[i.centers[1 - new], i.centers[new]],
            storage: &[i.structure],
        };
        c.pass("compare_structure", bind, &[Edge], none, extent(288, 1))
    });
    [detect, compare, infer, fill]
}

/// Search from the coarsest level down to the quarter one. Each level starts
/// where the one above it ended.
fn search(c: &mut Chain<'_>, i: &Images) {
    let none = Constants::None;
    for l in (QUARTER..=TOP).rev() {
        let name = if l == TOP {
            "coarse_wide_search"
        } else {
            c.settings.halves("half_search", "half_search_fp16")
        };
        let to = i.raw[l - QUARTER];
        let step = alternate(|new| {
            let mut sampled = vec![i.luma(new, l), i.luma(1 - new, l)];
            if l < TOP {
                sampled.extend([i.predicted[l - QUARTER], i.filtered]);
            }
            let bind = Bind {
                sampled: &sampled,
                storage: &[to],
            };
            c.pass(name, bind, &[Nearest], none, tiles(l))
        });
        c.graph.pair.push(vec![step]);
        if l > QUARTER {
            let step = alternate(|new| {
                let bind = Bind {
                    sampled: &[i.luma(new, l), i.luma(1 - new, l), to],
                    storage: &[i.predicted[l - 1 - QUARTER]],
                };
                let groups = blocks(tiles(l - 1), 4, 4);
                c.pass("coarse_scale", bind, &[Nearest], none, groups)
            });
            c.graph.pair.push(vec![step]);
        }
    }
}

/// From the search's blocks to one vector for each cell of the quarter level,
/// with a second one where two layers meet.
fn refine(c: &mut Chain<'_>, i: &Images, weights: Constants) {
    let none = Constants::None;
    let quarter = level(QUARTER);
    let luma = |new: usize, level: usize| [i.luma(1 - new, level), i.luma(new, level)];

    let bind = Bind {
        sampled: &[i.raw[0]],
        storage: &[i.filtered],
    };
    let groups = blocks(tiles(QUARTER), 16, 4);
    let step = vec![c.pass("coarse_filter", bind, &[Nearest], none, groups)];
    c.graph.pair.push(vec![step]);

    // One group for each 32-pixel search block. It splits the block where a
    // followed character shares it with the background.
    let name = c.quick("fine_search", "fine_search_fast");
    let step = alternate(|new| {
        let [_, latest] = luma(new, QUARTER);
        let bind = Bind {
            sampled: &[latest, i.filtered, i.centers[new], i.centers[1 - new]],
            storage: &[i.fine],
        };
        c.pass(name, bind, &[Nearest], none, blocks(tiles(1), 2, 2))
    });
    c.graph.pair.push(vec![step]);

    let name = c.quick("half_midpoint", "half_midpoint_fast");
    let step = alternate(|new| {
        let [old, latest] = luma(new, 1);
        let bind = Bind {
            sampled: &[latest, old, i.fine],
            storage: &[i.midpoint],
        };
        c.pass(name, bind, &[Nearest], none, blocks(tiles(1), 16, 8))
    });
    c.graph.pair.push(vec![step]);

    let name = c.quick("full_fit_sdr8", "full_fit_sdr8_fast");
    let step = alternate(|new| {
        let [old, latest] = luma(new, QUARTER);
        let bind = Bind {
            sampled: &[old, latest, i.midpoint, 1 - new, new],
            storage: &[i.patch_motion, i.competing],
        };
        let groups = blocks(blocks(quarter, STRIDE, STRIDE), 16, 8);
        c.pass(name, bind, &[Nearest], none, groups)
    });
    c.graph.pair.push(vec![step]);

    let name = c
        .settings
        .halves("aggregate_motion_trust", "aggregate_motion_trust_fp16");
    let step = alternate(|new| {
        let ([old, latest], [old_half, latest_half]) = (luma(new, QUARTER), luma(new, 1));
        let bind = Bind {
            sampled: &[old, latest, i.patch_motion, old_half, latest_half],
            storage: &[i.dense],
        };
        c.pass(name, bind, &BOTH, weights, blocks(quarter, 64, 8))
    });
    c.graph.pair.push(vec![step]);

    let step = alternate(|new| {
        let bind = Bind {
            sampled: &[i.centers[1 - new], i.centers[new], i.dense, i.structure],
            storage: &[i.competing],
        };
        c.rewrite("choose_layer_measured", bind, Edge, none, extent(1, 1))
    });
    c.graph.pair.push(vec![step]);

    if !c.fast {
        let step = alternate(|new| {
            let old = 1 - new;
            let sampled = [
                i.corners[old],
                i.corners[new],
                i.dense,
                i.centers[old],
                i.centers[new],
            ];
            let bind = Bind {
                sampled: &sampled,
                storage: &[i.competing],
            };
            c.rewrite("estimate", bind, Edge, none, blocks(quarter, 32, 8))
        });
        c.graph.pair.push(vec![step]);
    }

    let name = if c.single {
        c.quick("stroke_pan", "stroke_fast_pan")
    } else {
        c.quick("stroke", "stroke_fast")
    };
    let step = alternate(|new| {
        let bind = Bind {
            sampled: &[1 - new, new, i.dense],
            storage: &[i.competing],
        };
        c.rewrite(name, bind, Edge, none, blocks(UNITS, 64, 16))
    });
    c.graph.pair.push(vec![step]);
}

/// Lay a lattice of vertices over the motion at the time of an output. The
/// fast model also returns the table with the group counts for the variants
/// of its synthesis, three words for each.
fn fit(c: &mut Chain<'_>, i: &Images) -> Option<usize> {
    let time = Constants::Output;
    // At most one of these two writes the lattice, whichever the scene needs.
    let name = match (c.fast, c.single) {
        (true, true) => "fit_vertices_fast_pan",
        (true, false) => "fit_vertices_fast",
        (false, _) => "fit_vertices",
    };
    let bind = Bind {
        sampled: &[i.dense, i.competing],
        storage: &[i.light],
    };
    let groups = extent((321 * 181u32).div_ceil(128), 1);
    let vertices = c.pass(name, bind, &[Edge], time, groups);
    let relight = alternate(|new| {
        let bind = Bind {
            sampled: &[1 - new, new, i.dense, i.competing],
            storage: &[i.light],
        };
        // 21×23 tiles of overlay vertices, then four scene vertices each.
        let groups = extent(21 * 23 + 82 * 92 / 4, 1);
        let pass = c.pass("relight", bind, &BOTH, time, groups);
        c.graph.passes[pass].rewrites = true;
        pass
    });
    let mut first = vec![vec![vertices]];
    let commands = c.fast.then(|| {
        let table = c.graph.table(&[0; 4 * 3]);
        let bind = Bind {
            sampled: &[i.competing],
            storage: &[],
        };
        let write = Constants::Buffer(table);
        let select = c.pass("synth_select", bind, &[Nearest], write, extent(1, 1));
        first.push(vec![select]);
        table
    });
    c.graph.shared = vec![first, vec![relight]];
    if let Some(details) = i.details {
        let check = alternate(|new| {
            let old = 1 - new;
            let sampled = [
                i.luma(old, 1),
                i.luma(new, 1),
                i.dense,
                i.competing,
                i.flags,
                details[old],
                details[new],
            ];
            let bind = Bind {
                sampled: &sampled,
                storage: &[i.light],
            };
            let index = c.pass("check_vertices", bind, &BOTH, time, extent(11, 12));
            let pass = &mut c.graph.passes[index];
            pass.rewrites = true;
            pass.fractions = true;
            index
        });
        c.graph.shared.push(vec![check]);
    }
    commands
}

/// A shader of the synthesis and its command, see draw_parts.glsl.
type Variant = (&'static str, usize);

/// Draw one output, halfway or at any other time, and put the interface back.
fn synthesize(
    c: &mut Chain<'_>,
    i: &Images,
    index: usize,
    commands: Option<usize>,
    background: Option<Image>,
) {
    // The full model has one shader for all pictures.
    let middle: &[Variant] = match (c.fast, c.single) {
        (false, true) => &[("synth_plain_evidence_pan", 0)],
        (false, false) => &[("synth_plain_evidence", 0)],
        (true, true) => &[
            ("synth_plain_ordinary", 0),
            ("synth_plain_turn", 1),
            ("synth_plain_rest", 2),
        ],
        (true, false) => &[("synth_plain_ordinary", 0), ("synth_plain_other", 3)],
    };
    let timed: &[Variant] = if c.fast {
        &[("synth_timed_ordinary", 0), ("synth_timed_other", 3)]
    } else {
        &[("synth_timed", 0)]
    };
    let time = Constants::Output;
    let to = Graph::<&'static str>::destination(index);
    let mut draw = |variants: &[Variant], constants| -> Vec<Batch> {
        let steps = variants.iter().enumerate().map(|(n, &(name, command))| {
            let name = c.picture(name);
            vec![alternate(|new| {
                let bind = Bind {
                    sampled: &[
                        i.clean[1 - new],
                        i.clean[new],
                        i.dense,
                        i.competing,
                        i.light,
                    ],
                    storage: &[to],
                };
                let index = c.pass(name, bind, &BOTH, constants, blocks(UNITS, 64, 16));
                let pass = &mut c.graph.passes[index];
                // A later one adds to the picture of the ones before.
                pass.rewrites = n > 0;
                if let Some(image) = background {
                    pass.sampled.push(i.flags);
                    pass.storage.push(image);
                }
                pass.indirect = commands.map(|table| (table, command));
                index
            })]
        });
        steps.collect()
    };
    let [mut halfway, mut between] = [draw(middle, Constants::None), draw(timed, time)];
    let hud = c.hud();
    let restore = alternate(|new| {
        let bind = Bind {
            sampled: &[
                1 - new,
                new,
                i.flags,
                i.clean[1 - new],
                i.clean[new],
                i.competing,
            ],
            storage: &[to],
        };
        let restore = c.rewrite(c.picture("hud_restore"), bind, Nearest, time, hud);
        if let Some(image) = background {
            c.graph.passes[restore].sampled.push(image);
        }
        restore
    });
    halfway.push(vec![restore.clone()]);
    between.push(vec![restore]);
    c.graph.midpoint.push(halfway);
    c.graph.finish.push(between);
}
