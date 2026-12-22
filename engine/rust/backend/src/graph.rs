// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! A model's images and compute passes as plain data. Building one needs no
//! device, so tests can inspect everything that will be recorded.
use ash::vk;

/// Batches that use different descriptor bindings before the cycle repeats.
/// Sources alternate between two slots and the longest history has three.
pub const PHASES: usize = 6;

/// Index into Graph::images.
pub type Image = usize;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
    /// Owned by the caller: a source or a destination.
    Borrowed,
    /// Written by earlier passes.
    Scratch,
    /// Cleared to zero once, then only sampled.
    Black,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Description {
    pub extent: vk::Extent2D,
    pub format: vk::Format,
    pub origin: Origin,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sampler {
    /// Transparent black outside the image.
    Black,
    /// Opaque white outside the image.
    White,
    /// The nearest edge texel outside the image.
    Edge,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Constants {
    None,
    /// The same values in every batch.
    Fixed,
    /// The values of the output being generated.
    Output,
}

/// One dispatch and everything it binds, in register order.
#[derive(Clone, Debug, PartialEq)]
pub struct Pass<P> {
    pub program: P,
    pub sampled: Vec<Image>,
    pub storage: Vec<Image>,
    pub samplers: Vec<Sampler>,
    pub constants: Constants,
    pub groups: vk::Extent2D,
}

/// Index into Graph::passes for each phase. Shorter lists repeat.
pub type Step = Vec<usize>;
/// Dispatched together, behind one barrier. No member may write an image
/// that another one touches.
pub type Batch = Vec<Step>;

#[derive(Clone, Debug)]
pub struct Graph<P> {
    pub images: Vec<Description>,
    pub passes: Vec<Pass<P>>,
    /// Runs once for each source frame, history included.
    pub source: Vec<Batch>,
    /// Runs once for each output, whichever image receives it.
    pub shared: Vec<Batch>,
    /// Finishes into one particular destination.
    pub finish: Vec<Vec<Batch>>,
    /// Source frames the longest history holds. The first frame fills all of
    /// them, as if the scene had been still.
    pub history: usize,
    /// How many of the leading source batches that takes.
    pub fill: usize,
}

impl<P> Graph<P> {
    /// Images zero and one are the sources. The destinations follow.
    pub fn new(extent: vk::Extent2D, format: vk::Format, destinations: usize) -> Self {
        let borrowed = Description {
            extent,
            format,
            origin: Origin::Borrowed,
        };
        Self {
            images: vec![borrowed; 2 + destinations],
            passes: Vec::new(),
            source: Vec::new(),
            shared: Vec::new(),
            finish: Vec::new(),
            history: 1,
            fill: 0,
        }
    }

    pub const fn destination(index: usize) -> Image {
        2 + index
    }

    pub fn image(&mut self, extent: vk::Extent2D, format: vk::Format, origin: Origin) -> Image {
        self.images.push(Description {
            extent,
            format,
            origin,
        });
        self.images.len() - 1
    }

    pub fn scratch(
        &mut self,
        count: usize,
        extent: vk::Extent2D,
        format: vk::Format,
    ) -> Vec<Image> {
        (0..count)
            .map(|_| self.image(extent, format, Origin::Scratch))
            .collect()
    }

    pub fn pass(&mut self, pass: Pass<P>) -> usize {
        self.passes.push(pass);
        self.passes.len() - 1
    }

    pub fn extent(&self, image: Image) -> vk::Extent2D {
        self.images[image].extent
    }
}

pub fn pick(step: &Step, phase: usize) -> usize {
    step[phase % step.len()]
}

/// Groups for one invocation per pixel, rounded up.
pub fn groups(extent: vk::Extent2D, size: u32) -> vk::Extent2D {
    vk::Extent2D {
        width: extent.width.div_ceil(size),
        height: extent.height.div_ceil(size),
    }
}

/// One level of a mip chain. Never empty, however small the source is.
pub fn level(extent: vk::Extent2D, level: u32) -> vk::Extent2D {
    vk::Extent2D {
        width: (extent.width >> level).max(1),
        height: (extent.height >> level).max(1),
    }
}

/// Half the size, rounded up.
pub fn half(extent: vk::Extent2D) -> vk::Extent2D {
    groups(extent, 2)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::collections::BTreeSet;

    /// Replay two cycles and prove the graph's ordering rules: a batch has no
    /// dependency inside it, no pass touches its own output twice, and
    /// nothing samples content that no earlier pass produced.
    pub fn check<P: std::fmt::Debug>(graph: &Graph<P>) {
        let mut written: BTreeSet<Image> = (0..2).collect();
        let mut run = |batches: &[Batch], frame: usize| {
            for batch in batches {
                let passes: Vec<_> = batch
                    .iter()
                    .map(|step| &graph.passes[pick(step, frame)])
                    .collect();
                for (i, pass) in passes.iter().enumerate() {
                    for image in &pass.sampled {
                        let known =
                            written.contains(image) || graph.images[*image].origin == Origin::Black;
                        assert!(known, "image {image} was never written: {pass:?}");
                    }
                    for image in &pass.storage {
                        assert_ne!(graph.images[*image].origin, Origin::Black);
                        assert!(!pass.sampled.contains(image), "{pass:?}");
                        let writers = passes.iter().flat_map(|p| &p.storage);
                        assert_eq!(writers.filter(|w| *w == image).count(), 1, "{pass:?}");
                        let shared = |other: &&Pass<P>| other.sampled.contains(image);
                        let others = passes[..i].iter().chain(&passes[i + 1..]);
                        assert!(!others.copied().any(|p| shared(&p)), "{pass:?}");
                    }
                }
                written.extend(passes.iter().flat_map(|pass| &pass.storage));
            }
        };
        for frame in 1..graph.history {
            run(&graph.source[..graph.fill], frame);
        }
        for frame in 0..2 * PHASES {
            run(&graph.source, frame);
        }
        for frame in 0..PHASES {
            for finish in &graph.finish {
                run(&graph.source, frame);
                run(&graph.shared, frame);
                run(finish, frame);
            }
        }
        let used: BTreeSet<_> = graph
            .passes
            .iter()
            .flat_map(|p| p.sampled.iter().chain(&p.storage).copied())
            .collect();
        assert_eq!(used, (0..graph.images.len()).collect(), "unused images");
    }

    #[test]
    fn extents_round_like_the_model() {
        let e = |width, height| vk::Extent2D { width, height };
        assert_eq!(groups(e(2560, 1440), 64), e(40, 23));
        assert_eq!(level(e(5, 1), 2), e(1, 1));
        assert_eq!(half(e(1281, 720)), e(641, 360));
    }
}
