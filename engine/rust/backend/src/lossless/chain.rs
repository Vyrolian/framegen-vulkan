// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! The Lossless Scaling frame generation model as a graph.
//!
//! Every output of a batch runs the same passes one after the other on one
//! queue. They share all scratch images and differ only in their constants.
use super::model::{ALPHA, BETA, DELTA, GAMMA, GENERATE, MIPMAPS};
use crate::{
    graph::{groups, half, level, Batch, Constants, Graph, Image, Origin, Pass, Sampler, Step},
    Encoding,
};
use ash::vk;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Program {
    Stage(u32),
    /// The generation stage, writing half floats.
    GenerateHigh,
    PqToLinear,
    LinearToPq,
    LinearToPackedPq,
}

#[derive(Clone, Copy, Debug)]
pub struct Settings {
    pub extent: vk::Extent2D,
    /// Source size divided by the size motion is estimated at.
    pub inverse_scale: f32,
    pub performance: bool,
    pub encoding: Encoding,
    /// Only the final destinations use RGB10_A2. Keep the model inputs unchanged.
    pub packed_output: bool,
    /// Every image any output set can receive.
    pub destinations: usize,
}

const LEVELS: usize = 7;
/// Feature histories kept for each pyramid level, finest first.
const HISTORY: [usize; LEVELS] = [3, 2, 2, 2, 2, 2, 2];
const LOW: vk::Format = vk::Format::R8G8B8A8_UNORM;
const HIGH: vk::Format = vk::Format::R16G16B16A16_SFLOAT;
const MASK: vk::Format = vk::Format::R8_UNORM;

struct Chain {
    graph: Graph<Program>,
    /// Images for each half of a feature set: one in performance mode.
    width: usize,
    black: Image,
    sources: [Image; 2],
}

/// Alpha: features of one pyramid level.
struct Features {
    temporary: [Vec<Image>; 2],
    /// Free again once the history copy is made.
    images: Vec<Image>,
    history: Vec<Vec<Image>>,
}

impl Chain {
    fn stage(
        &mut self,
        id: u32,
        sampled: Vec<Image>,
        storage: &[Image],
        samplers: &[Sampler],
        constants: Constants,
    ) -> usize {
        // Each stage covers its first output with 8×8 groups.
        let groups = groups(self.graph.extent(storage[0]), 8);
        self.graph.pass(Pass {
            program: Program::Stage(id),
            sampled,
            storage: storage.to_vec(),
            rewrites: false,
            fractions: false,
            samplers: samplers.to_vec(),
            constants,
            groups,
            indirect: None,
        })
    }

    /// Most stages only filter features with transparent borders.
    fn filter(&mut self, id: u32, sampled: &[Image], storage: &[Image]) -> Step {
        let border = [Sampler::Black];
        vec![self.stage(id, sampled.to_vec(), storage, &border, Constants::None)]
    }

    fn pyramid(&mut self, flow: vk::Extent2D) -> Vec<Image> {
        let images: Vec<_> = (0..LEVELS as u32)
            .map(|i| self.graph.image(level(flow, i), MASK, Origin::Scratch))
            .collect();
        let step = self.sources.map(|source| {
            self.graph.pass(Pass {
                program: Program::Stage(MIPMAPS),
                sampled: vec![source],
                storage: images.clone(),
                rewrites: false,
                fractions: false,
                samplers: vec![Sampler::Black],
                constants: Constants::Fixed,
                groups: groups(flow, 64),
                indirect: None,
            })
        });
        self.graph.source.push(vec![step.to_vec()]);
        images
    }

    /// Levels share no writable image, so each stage runs on all of them at
    /// once.
    fn features(&mut self, pyramid: &[Image]) -> Vec<Features> {
        let m = self.width;
        let mut batches: [Batch; 4] = Default::default();
        let mut result = Vec::new();
        for (&input, count) in pyramid.iter().zip(HISTORY) {
            let halved = half(self.graph.extent(input));
            let quarter = half(halved);
            let temporary = [(); 2].map(|()| self.graph.scratch(m, halved, LOW));
            let images = self.graph.scratch(2 * m, quarter, LOW);
            let history: Vec<_> = (0..count)
                .map(|_| self.graph.scratch(2 * m, quarter, LOW))
                .collect();
            let [first, second] = &temporary;
            batches[0].push(self.filter(ALPHA[0], &[input], first));
            batches[1].push(self.filter(ALPHA[1], first, second));
            batches[2].push(self.filter(ALPHA[2], second, &images));
            let newest = history
                .iter()
                .flat_map(|slot| self.filter(ALPHA[3], &images, slot))
                .collect();
            batches[3].push(newest);
            result.push(Features {
                temporary,
                images,
                history,
            });
        }
        self.graph.source.extend(batches);
        self.graph.history = HISTORY[0];
        self.graph.fill = self.graph.source.len();
        result
    }

    /// Beta: masks of what changed across the last three frames.
    fn changes(&mut self, features: &Features) -> Vec<Image> {
        let extent = self.graph.extent(features.images[0]);
        let first = self.graph.scratch(2, extent, LOW);
        let history = &features.history;
        let step = (0..history.len())
            .map(|newest| {
                let sampled = (1..=history.len())
                    .flat_map(|i| history[(newest + i) % history.len()].clone())
                    .collect();
                self.stage(BETA[0], sampled, &first, &[Sampler::White], Constants::None)
            })
            .collect();
        self.graph.source.push(vec![step]);

        // The history copy above was the last reader of these features.
        let second = &features.images[..2];
        let masks: Vec<_> = (0..6)
            .map(|i| self.graph.image(level(extent, i), MASK, Origin::Scratch))
            .collect();
        let steps = [
            self.filter(BETA[1], &first, second),
            self.filter(BETA[2], second, &first),
            self.filter(BETA[3], &first, second),
            vec![self.graph.pass(Pass {
                program: Program::Stage(BETA[4]),
                sampled: second.to_vec(),
                storage: masks.clone(),
                rewrites: false,
                fractions: false,
                samplers: vec![Sampler::Black],
                constants: Constants::Fixed,
                groups: groups(extent, 32),
                indirect: None,
            })],
        ];
        self.graph.source.extend(steps.map(|step| vec![step]));
        masks
    }

    /// Match the newest features against the previous ones.
    fn matching(&mut self, id: u32, level: &Features, extra: &[Image], storage: &[Image]) -> Step {
        let history = &level.history;
        (0..history.len())
            .map(|newest| {
                let previous = (newest + history.len() - 1) % history.len();
                let sampled = [&history[previous], &history[newest], extra].concat();
                let samplers = [Sampler::White, Sampler::Edge];
                self.stage(id, sampled, storage, &samplers, Constants::Output)
            })
            .collect()
    }

    fn refine(&mut self, id: u32, sampled: &[&[Image]], storage: Image) -> Step {
        let samplers = [Sampler::Black, Sampler::Edge];
        vec![self.stage(
            id,
            sampled.concat(),
            &[storage],
            &samplers,
            Constants::Output,
        )]
    }

    /// Gamma and delta: motion from the coarsest level to the finest. The
    /// three finest levels also estimate a second motion and its weight.
    fn motion(&mut self, features: &[Features], masks: &[Image]) -> [Image; 3] {
        let m = self.width;
        let mut flow = self.black;
        let mut second = [self.black; 2];
        for i in (0..LEVELS).rev() {
            let current = &features[i];
            let mask = masks[i.min(5)];
            let extent = self.graph.extent(current.images[0]);
            let costs = self.graph.scratch(3, extent, LOW);
            let scratch = self.graph.scratch(2 * m, extent, LOW);
            let refined = self.graph.image(extent, HIGH, Origin::Scratch);
            // Features before their history copy are free during generation.
            let spare = &current.images;
            let steps = [
                self.matching(GAMMA[0], current, &[flow], &costs),
                self.filter(GAMMA[1], &costs, &scratch),
                self.filter(GAMMA[2], &scratch, spare),
                self.filter(GAMMA[3], spare, &scratch),
                self.refine(GAMMA[4], &[&scratch, &[flow, mask]], refined),
            ];
            self.graph.shared.extend(steps.map(|step| vec![step]));
            if i < 3 {
                second = self.second(
                    current,
                    &features[i + 1],
                    second,
                    flow,
                    mask,
                    &costs,
                    &scratch,
                );
            }
            flow = refined;
        }
        [flow, second[0], second[1]]
    }

    #[allow(clippy::too_many_arguments)]
    fn second(
        &mut self,
        current: &Features,
        coarser: &Features,
        [motion, weight]: [Image; 2],
        flow: Image,
        mask: Image,
        costs: &[Image],
        scratch: &[Image],
    ) -> [Image; 2] {
        let m = self.width;
        let extent = self.graph.extent(costs[0]);
        let outputs = [(); 2].map(|()| self.graph.image(extent, HIGH, Origin::Scratch));
        let weights = &scratch[..m];
        let spare = &current.images[..];
        let both = vec![
            self.matching(DELTA[0], current, &[motion], costs),
            self.matching(DELTA[5], current, &[flow, motion], weights),
        ];
        self.graph.shared.push(both);

        // The first filter below is the last reader of the costs. The weights
        // stay live until the second branch has read them.
        let mut reused = costs[..costs.len().min(2 * m)].to_vec();
        reused.extend(&scratch[m..3 * m - reused.len()]);
        let first = [
            self.filter(DELTA[1], costs, spare),
            self.filter(DELTA[2], spare, &reused),
            self.filter(DELTA[3], &reused, spare),
            self.refine(DELTA[4], &[spare, &[motion, mask]], outputs[0]),
        ];
        // The next coarser level's half-size images usually have this size
        // and are free, which lets both branches run side by side. Odd sizes
        // can round differently and then run one after the other.
        let [a, b] = &coarser.temporary;
        let parallel = self.graph.extent(a[0]) == extent;
        let (a, b) = if parallel {
            (&a[..], &b[..])
        } else {
            (&spare[..m], &reused[..m])
        };
        let other = [
            self.filter(DELTA[6], weights, a),
            self.filter(DELTA[7], a, b),
            self.filter(DELTA[8], b, a),
            self.refine(DELTA[9], &[a, &[weight]], outputs[1]),
        ];
        if parallel {
            let pairs = first.into_iter().zip(other);
            self.graph.shared.extend(pairs.map(|(a, b)| vec![a, b]));
        } else {
            let steps = first.into_iter().chain(other);
            self.graph.shared.extend(steps.map(|step| vec![step]));
        }
        outputs
    }
}

fn convert(graph: &mut Graph<Program>, program: Program, from: Image, to: Image) -> usize {
    let groups = groups(graph.extent(to), 8);
    graph.pass(Pass {
        program,
        sampled: vec![from],
        storage: vec![to],
        rewrites: false,
        fractions: false,
        samplers: vec![Sampler::Edge],
        constants: Constants::None,
        groups,
        indirect: None,
    })
}

pub fn build(settings: &Settings) -> Graph<Program> {
    let extent = settings.extent;
    let format = settings.encoding.format();
    let mut graph = Graph::new(extent, format, settings.destinations);
    let black = graph.image(
        vk::Extent2D {
            width: 4,
            height: 4,
        },
        LOW,
        Origin::Black,
    );
    // The model works in linear light. Each batch converts only its newest
    // source, and the other slot keeps the result of its own batch.
    let pq = settings.encoding == Encoding::Hdr10Pq;
    let mut sources = [0, 1];
    if pq {
        let step = [0, 1].map(|slot| {
            sources[slot] = graph.image(extent, HIGH, Origin::Scratch);
            convert(&mut graph, Program::PqToLinear, slot, sources[slot])
        });
        graph.source.push(vec![step.to_vec()]);
    }
    let mut chain = Chain {
        graph,
        width: if settings.performance { 1 } else { 2 },
        black,
        sources,
    };
    let scaled = |size: u32| ((size as f32 / settings.inverse_scale) as u32).max(1);
    let pyramid = chain.pyramid(vk::Extent2D {
        width: scaled(extent.width),
        height: scaled(extent.height),
    });
    let features = chain.features(&pyramid);
    let masks = chain.changes(&features[0]);
    let motion = chain.motion(&features, &masks);

    let mut graph = chain.graph;
    let program = if settings.encoding == Encoding::Sdr8 {
        Program::Stage(GENERATE)
    } else {
        Program::GenerateHigh
    };
    // Outputs finish one at a time, so one working image serves them all.
    let working = pq.then(|| graph.image(extent, HIGH, Origin::Scratch));
    let generate = |graph: &mut Graph<Program>, to| -> Batch {
        let [first, second] = sources;
        let step = [[second, first], [first, second]].map(|[previous, newest]| {
            graph.pass(Pass {
                program,
                sampled: [&[previous, newest], &motion[..]].concat(),
                storage: vec![to],
                rewrites: false,
                fractions: false,
                samplers: vec![Sampler::Black, Sampler::Edge],
                constants: Constants::Output,
                groups: groups(extent, 16),
                indirect: None,
            })
        });
        vec![step.to_vec()]
    };
    if let Some(working) = working {
        let batch = generate(&mut graph, working);
        graph.shared.push(batch);
    }
    let encode = if settings.packed_output {
        debug_assert!(pq);
        Program::LinearToPackedPq
    } else {
        Program::LinearToPq
    };
    for index in 0..settings.destinations {
        let to = Graph::<Program>::destination(index);
        if settings.packed_output {
            graph.images[to].format = vk::Format::A2B10G10R10_UNORM_PACK32;
        }
        let batch = match working {
            Some(working) => vec![vec![convert(&mut graph, encode, working, to)]],
            None => generate(&mut graph, to),
        };
        graph.finish.push(vec![batch]);
    }
    graph
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lossless::model;

    fn settings(width: u32, height: u32) -> Settings {
        Settings {
            extent: vk::Extent2D { width, height },
            inverse_scale: 1.0,
            performance: false,
            encoding: Encoding::Sdr8,
            packed_output: false,
            destinations: 3,
        }
    }

    #[test]
    fn every_mode_and_size_keeps_the_ordering_rules_and_stage_contracts() {
        for performance in [false, true] {
            for encoding in [
                Encoding::Sdr8,
                Encoding::SdrHighPrecision,
                Encoding::ScRgbLinear,
                Encoding::Hdr10Pq,
            ] {
                for (width, height) in [(2560, 1440), (1366, 768), (641, 359), (1, 1)] {
                    for inverse_scale in [1.0, 1.0 / 0.7, 4.0] {
                        let graph = build(&Settings {
                            performance,
                            encoding,
                            inverse_scale,
                            ..settings(width, height)
                        });
                        crate::graph::tests::check(&graph);
                        for pass in &graph.passes {
                            let id = match pass.program {
                                Program::Stage(id) => id,
                                Program::GenerateHigh => GENERATE,
                                _ => continue,
                            };
                            let contract = model::contract(id, performance);
                            assert_eq!(
                                (
                                    pass.sampled.len() as u32,
                                    pass.storage.len() as u32,
                                    pass.samplers.len() as u32,
                                    u32::from(pass.constants != Constants::None),
                                ),
                                (
                                    contract.sampled,
                                    contract.storage,
                                    contract.samplers,
                                    contract.uniforms
                                ),
                                "stage {id}"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn odd_sizes_give_up_side_by_side_branches_only() {
        // 2560×1440 rounds the same way on both paths at every level.
        let batches = |s: Settings| {
            let graph = build(&s);
            let dispatches = |b: &[Batch]| b.iter().map(Vec::len).sum::<usize>();
            (graph.shared.len(), dispatches(&graph.shared))
        };
        assert_eq!(batches(settings(2560, 1440)).1, 35 + 3 * 10);
        for (width, height) in [(2560, 1440), (1366, 768), (643, 361)] {
            let (count, dispatches) = batches(settings(width, height));
            assert_eq!(dispatches, 65);
            assert!((50..=62).contains(&count), "{width}×{height}: {count}");
        }
    }

    #[test]
    fn packed_hdr10_only_changes_the_destinations_and_last_conversion() {
        for performance in [true, false] {
            let settings = Settings {
                encoding: Encoding::Hdr10Pq,
                performance,
                destinations: 12 + 6,
                ..settings(1921, 1081)
            };
            let ordinary = build(&settings);
            let packed = build(&Settings {
                packed_output: true,
                ..settings
            });
            crate::graph::tests::check(&packed);
            assert_eq!(packed.finish.len(), settings.destinations);
            let internal = 2 + settings.destinations;
            assert_eq!(packed.images[..2], ordinary.images[..2]);
            assert!(packed.images[2..internal]
                .iter()
                .all(|i| i.format == vk::Format::A2B10G10R10_UNORM_PACK32));
            assert_eq!(packed.images[internal..], ordinary.images[internal..]);
            assert_eq!(packed.passes.len(), ordinary.passes.len());
            for (p, mut expected) in packed.passes.iter().zip(ordinary.passes) {
                if expected.program == Program::LinearToPq {
                    expected.program = Program::LinearToPackedPq;
                    assert_eq!(packed.images[expected.sampled[0]].format, HIGH);
                }
                assert_eq!(*p, expected);
            }
        }
    }

    #[test]
    fn hdr_conversion_wraps_the_model() {
        let graph = build(&Settings {
            encoding: Encoding::Hdr10Pq,
            ..settings(1920, 1080)
        });
        let programs = |batches: &[Batch]| -> Vec<_> {
            batches
                .iter()
                .flatten()
                .map(|s| graph.passes[s[0]].program)
                .collect()
        };
        assert_eq!(programs(&graph.source)[0], Program::PqToLinear);
        assert_eq!(programs(&graph.shared).last(), Some(&Program::GenerateHigh));
        for finish in &graph.finish {
            assert_eq!(programs(finish), [Program::LinearToPq]);
        }
    }
}
