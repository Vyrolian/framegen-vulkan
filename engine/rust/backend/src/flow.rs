// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Built-in optical flow. Motion is fitted once for each source pair, and
//! every output between the two sources reuses it.
mod portable;
mod sleet;

use crate::{
    gpu::Shader,
    graph::{Constants, Graph, Image, Origin, Pass, Sampler, Step},
    lossless::shaders,
    spirv::{self, Contract},
    Context, Encoding, Error, Exchange, Result,
};
use ash::vk;
use std::collections::HashMap;

include!(concat!(env!("OUT_DIR"), "/flow.rs"));

/// A shader by the name its generator gives it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Program {
    Portable(&'static str),
    Sleet(&'static str),
    PqToLinear,
    LinearToPq,
}

/// Sleet's shaders count on 32 invocations in each subgroup.
pub const LANES: u32 = 32;

/// How a device comes to that size.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lanes {
    /// Its subgroups always have it.
    Native,
    /// Each pipeline asks for it. The device needs subgroupSizeControl.
    Required,
}

/// What a device that can run Sleet offers it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Support {
    pub lanes: Lanes,
    /// Cooperative matrices of 16×16×16 with 16-bit floats. The 16-bit
    /// variants need them. Without them Sleet runs in full precision.
    pub matrices: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Model {
    /// Needs a device that passed the Sleet checks, 8-bit SDR and 2560×1440.
    Sleet {
        /// Skips the foreground search that only the full model uses.
        fast: bool,
        /// A trained network finds the motion first.
        network: bool,
        support: Support,
    },
    Portable {
        /// The motion model trained for one 8-bit output halfway.
        local: bool,
        /// Size of the images motion is estimated on, against the source.
        scale: u32,
    },
}

impl Model {
    /// The best model for these images, with the diagnostic overrides.
    /// `variable` looks up an environment variable.
    pub fn select(
        encoding: Encoding,
        extent: vk::Extent2D,
        outputs: usize,
        sleet: Option<Support>,
        network: bool,
        variable: impl Fn(&str) -> Option<String>,
    ) -> Self {
        let sdr = encoding == Encoding::Sdr8;
        let trained = (extent.width, extent.height) == (2560, 1440);
        if let Some(support) = sleet.filter(|_| sdr && trained && (1..=4).contains(&outputs)) {
            return Self::Sleet {
                fast: variable("FGVK_SLEET_FAST").as_deref() != Some("0"),
                network,
                support,
            };
        }
        let scale = variable("FGVK_FLOW_SCALE").and_then(|v| v.parse().ok());
        Self::Portable {
            local: sdr && outputs == 1 && variable("FGVK_LOCAL_FLOW").as_deref() != Some("0"),
            scale: scale.filter(|n| [1, 4, 8].contains(n)).unwrap_or(2),
        }
    }

    /// Whether to use the 16-bit variants on a device that allows them.
    fn half(self, allowed: bool) -> bool {
        match self {
            Self::Sleet { support, .. } => allowed && support.matrices,
            Self::Portable { .. } => allowed,
        }
    }

    pub fn describe(self, half: bool, outputs: usize) -> String {
        let precision = if self.half(half) { "fp16" } else { "fp32" };
        match self {
            Self::Sleet { fast, network, .. } => format!(
                "model=sleet precision={precision} grid=896x464 hud=neural capacity={outputs} fast={} network={}",
                u32::from(fast),
                u32::from(network)
            ),
            Self::Portable { local: true, .. } => format!("model=local24k precision={precision}"),
            Self::Portable { scale, .. } => format!("model=portable precision={precision} scale={scale}"),
        }
    }
}

struct Settings {
    extent: vk::Extent2D,
    encoding: Encoding,
    /// Use the 16-bit variants, where a shader has one.
    half: bool,
    /// Every image any output set can receive, and how many a set has.
    destinations: usize,
    outputs: usize,
}

impl Settings {
    fn halves(&self, full: &'static str, half: &'static str) -> &'static str {
        if self.half {
            half
        } else {
            full
        }
    }
}

/// What a pass binds, apart from its samplers and constants.
struct Bind<'a> {
    sampled: &'a [Image],
    storage: &'a [Image],
}

const LOW: vk::Format = vk::Format::R8G8B8A8_UNORM;
const HIGH: vk::Format = vk::Format::R16G16B16A16_SFLOAT;
const VECTOR: vk::Format = vk::Format::R16G16B16A16_SINT;
const BYTE: vk::Format = vk::Format::R8_UINT;
const BOTH: [Sampler; 2] = [Sampler::Nearest, Sampler::Edge];

const fn extent(width: u32, height: u32) -> vk::Extent2D {
    vk::Extent2D { width, height }
}

/// Divide both sides, rounding up.
fn blocks(size: vk::Extent2D, width: u32, height: u32) -> vk::Extent2D {
    extent(size.width.div_ceil(width), size.height.div_ceil(height))
}

fn add(
    graph: &mut Graph<Program>,
    program: Program,
    bind: Bind<'_>,
    samplers: &[Sampler],
    constants: Constants,
    groups: vk::Extent2D,
) -> usize {
    graph.pass(Pass {
        program,
        sampled: bind.sampled.to_vec(),
        storage: bind.storage.to_vec(),
        rewrites: false,
        samplers: samplers.to_vec(),
        constants,
        groups,
        indirect: None,
    })
}

/// The same pass for each source slot as the newest one.
fn alternate(mut pass: impl FnMut(usize) -> usize) -> Step {
    (0..2).map(&mut pass).collect()
}

fn convert(graph: &mut Graph<Program>, program: Program, from: Image, to: Image) -> usize {
    let groups = blocks(graph.extent(to), 8, 8);
    let bind = Bind {
        sampled: &[from],
        storage: &[to],
    };
    add(
        graph,
        program,
        bind,
        &[Sampler::Edge],
        Constants::None,
        groups,
    )
}

fn table(name: &str, sleet: bool) -> Result<Vec<u32>> {
    #[cfg(feature = "flow-override")]
    if let Some(folder) = std::env::var_os("FGVK_FLOW_OVERRIDE") {
        let path = std::path::Path::new(&folder).join(format!("{name}.spv"));
        if let Ok(bytes) = std::fs::read(path) {
            return spirv::words(&bytes);
        }
    }
    let list = if sleet { SLEET } else { PORTABLE };
    let (_, bytes) = list
        .iter()
        .find(|(known, _)| *known == name)
        .ok_or_else(|| Error::new(format!("this build has no optical flow data '{name}'")))?;
    spirv::words(bytes)
}

fn build(settings: &Settings, model: Model) -> Result<Graph<Program>> {
    match model {
        Model::Sleet { fast, network, .. } => sleet::build(settings, fast, network),
        Model::Portable { local, scale } => portable::build(settings, local, scale),
    }
}

/// Every shader the graph needs, checked against what its passes bind.
fn programs(graph: &Graph<Program>) -> Result<HashMap<Program, (Vec<u32>, Contract)>> {
    let mut programs = HashMap::new();
    for pass in &graph.passes {
        let contract = Contract::new(
            pass.sampled.len() as u32,
            pass.storage.len() as u32,
            pass.constants.count() as u32,
            pass.samplers.len() as u32,
        )
        .with_buffers(pass.constants.buffers() as u32);
        if let Some((_, known)) = programs.get(&pass.program) {
            debug_assert_eq!(*known, contract, "{:?}", pass.program);
            continue;
        }
        let code = match pass.program {
            Program::Portable(name) => table(name, false)?,
            Program::Sleet(name) => table(name, true)?,
            Program::PqToLinear => shaders::HDR10_PQ_TO_SC_RGB.to_vec(),
            Program::LinearToPq => shaders::SC_RGB_TO_HDR10_PQ.to_vec(),
        };
        spirv::validate_own(&code, contract)
            .map_err(|error| Error::new(format!("{:?}: {error}", pass.program)))?;
        programs.insert(pass.program, (code, contract));
    }
    Ok(programs)
}

/// A model with all of its shaders found and checked.
pub struct Prepared {
    graph: Graph<Program>,
    programs: HashMap<Program, (Vec<u32>, Contract)>,
    lanes: Option<u32>,
}

/// Needs no device. Fails if the model does not support these images or this
/// build lacks its shaders.
pub fn prepare(exchange: &Exchange<'_>, model: Model, half: bool) -> Result<Prepared> {
    let graph = build(
        &Settings {
            extent: exchange.extent,
            encoding: exchange.encoding,
            half: model.half(half),
            destinations: exchange.destinations.len(),
            outputs: exchange.outputs.max(1),
        },
        model,
    )?;
    let programs = programs(&graph)?;
    let required = matches!(
        model,
        Model::Sleet {
            support: Support {
                lanes: Lanes::Required,
                ..
            },
            ..
        }
    );
    Ok(Prepared {
        graph,
        programs,
        lanes: required.then_some(LANES),
    })
}

impl Prepared {
    /// The first batch must only record history: one source has no motion.
    ///
    /// # Safety
    /// The exchange must be the prepared one and meet its documented contract
    /// until the context closes. The device must have every feature that the
    /// model and its precision need.
    pub unsafe fn open(mut self, exchange: &Exchange<'_>) -> Result<Context> {
        let linear = matches!(exchange.encoding, Encoding::ScRgbLinear | Encoding::Hdr10Pq);
        let mut constants = [0u32; crate::context::CONSTANTS];
        constants[4] = if linear { 2 } else { 0 };
        constants[5] = u32::from(linear);
        constants[6] = 1.0f32.to_bits();
        constants[crate::context::TIMESTAMP] = 0.5f32.to_bits();
        constants[8] = 0.5f32.to_bits();
        // SAFETY: forwarded from the caller.
        unsafe {
            Context::open(exchange, &self.graph, constants, |program| {
                let (code, contract) = self.programs.remove(&program).expect("one request each");
                Ok(Shader {
                    code: code.into(),
                    second: None,
                    contract,
                    lanes: self.lanes,
                })
            })
        }
    }
}

#[cfg(test)]
mod tests;
