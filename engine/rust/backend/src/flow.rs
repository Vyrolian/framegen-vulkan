// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Built-in optical flow. Motion is fitted once for each source pair, and
//! every output between the two sources reuses it.
mod sleet;

use crate::{
    gpu::Shader,
    graph::{Constants, Graph, Image, Origin, Pass, Sampler, Step},
    spirv::{self, Contract},
    Context, Encoding, Error, Exchange, Result,
};
use ash::vk;
use std::collections::HashMap;

include!(concat!(env!("OUT_DIR"), "/flow.rs"));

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
    /// Workgroups of 512 invocations. Only the check of the fitted motion
    /// needs them. Without them Sleet leaves it out.
    pub wide: bool,
}

impl Support {
    /// A device whose subgroups always have 32 invocations, with no optional
    /// feature enabled. For diagnostics.
    pub const PLAIN: Self = Self {
        lanes: Lanes::Native,
        matrices: false,
        wide: false,
    };
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Model {
    /// Skips the foreground search that only the full model uses.
    pub fast: bool,
    /// Let the GPU schedule other clients between motion search levels.
    pub split: bool,
    pub support: Support,
}

impl Model {
    /// `variable` looks up an environment variable, for the diagnostic
    /// override.
    pub fn select(support: Support, variable: impl Fn(&str) -> Option<String>) -> Self {
        Self {
            fast: variable("FGVK_SLEET_FAST").as_deref() != Some("0"),
            split: variable("FGVK_SLEET_SPLIT").as_deref() == Some("1"),
            support,
        }
    }

    /// Whether to use the 16-bit variants if the profile allows them.
    fn half(self, allowed: bool) -> bool {
        allowed && self.support.matrices
    }

    pub fn describe(self, half: bool, outputs: usize) -> String {
        format!(
            "model=sleet precision={} grid=896x464 hud=neural capacity={outputs} fast={} split={}",
            if self.half(half) { "fp16" } else { "fp32" },
            u32::from(self.fast),
            u32::from(self.split && outputs == 1)
        )
    }
}

// End the first piece after the L6 predictions and the second after L3.
// Each boundary is between whole batches, including their parallel HUD work.
const SEARCH_SPLITS: [usize; 2] = [2, 8];

struct Settings {
    extent: vk::Extent2D,
    encoding: Encoding,
    /// Finish in an A2B10G10R10 storage view.
    packed_output: bool,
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

/// The same pass for each source slot as the newest one.
fn alternate(mut pass: impl FnMut(usize) -> usize) -> Step {
    (0..2).map(&mut pass).collect()
}

fn table(name: &str) -> Result<Vec<u32>> {
    #[cfg(feature = "flow-override")]
    if let Some(folder) = std::env::var_os("FGVK_FLOW_OVERRIDE") {
        let path = std::path::Path::new(&folder).join(format!("{name}.spv"));
        if let Ok(bytes) = std::fs::read(path) {
            return spirv::words(&bytes);
        }
    }
    let (_, bytes) = SLEET
        .iter()
        .find(|(known, _)| *known == name)
        .ok_or_else(|| Error::new(format!("this build has no optical flow data '{name}'")))?;
    spirv::words(bytes)
}

/// Every shader the graph needs, checked against what its passes bind.
fn programs(graph: &Graph<&'static str>) -> Result<HashMap<&'static str, (Vec<u32>, Contract)>> {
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
            debug_assert_eq!(*known, contract, "{}", pass.program);
            continue;
        }
        let code = table(pass.program)?;
        spirv::validate_own(&code, contract)
            .map_err(|error| Error::new(format!("{}: {error}", pass.program)))?;
        programs.insert(pass.program, (code, contract));
    }
    Ok(programs)
}

/// A model with all of its shaders found and checked.
pub struct Prepared {
    graph: Graph<&'static str>,
    programs: HashMap<&'static str, (Vec<u32>, Contract)>,
    lanes: Option<u32>,
    /// The size of the pictures and the curve they need, see picture.glsl.
    constants: [u32; 3],
    /// In swapchain enumeration order. The caller retains ownership.
    direct: Vec<vk::Image>,
}

/// Needs no device. Fails if this build lacks a shader of the model.
pub fn prepare(exchange: &Exchange<'_>, model: Model, half: bool) -> Result<Prepared> {
    prepare_direct(exchange, model, half, &[], None, false)
}

/// Also record a variant of the first output for each of these images.
/// If the normal path converts the picture, direct the same blit to the
/// acquired image. Otherwise Sleet writes the image itself. The two sampled
/// sources may keep the game's HDR10 format independently of the outputs.
/// Packed output requires A2B10G10R10 storage images for all destinations.
pub fn prepare_direct(
    exchange: &Exchange<'_>,
    model: Model,
    half: bool,
    direct: &[vk::Image],
    packed_sources: Option<vk::Format>,
    packed_output: bool,
) -> Result<Prepared> {
    if direct.len() > 64 || direct.contains(&vk::Image::null()) {
        return Err(Error::new("invalid direct output images"));
    }
    if packed_output
        && (packed_sources != Some(vk::Format::A2B10G10R10_UNORM_PACK32)
            || !exchange.converted.is_empty())
    {
        return Err(Error::new("invalid packed HDR10 output"));
    }
    let storage = if exchange.converted.is_empty() {
        direct.len()
    } else {
        0
    };
    let mut graph = sleet::build(
        &Settings {
            extent: exchange.extent,
            encoding: exchange.encoding,
            half: model.half(half),
            packed_output,
            destinations: exchange.destinations.len() + storage,
            outputs: exchange.outputs.max(1),
        },
        model.fast,
        model.support.wide,
    )?;
    if model.split && exchange.outputs == 1 {
        graph.pair_splits = Some(SEARCH_SPLITS);
    }
    if let Some(format) = packed_sources {
        packed_hdr10(&mut graph, exchange.encoding, format)?;
    }
    let programs = programs(&graph)?;
    // The numbers of transfer.glsl.
    let curve = match exchange.encoding {
        Encoding::Sdr8 | Encoding::SdrHighPrecision => 0,
        Encoding::ScRgbLinear => 1,
        Encoding::Hdr10Pq => 2,
    };
    Ok(Prepared {
        graph,
        programs,
        lanes: (model.support.lanes == Lanes::Required).then_some(LANES),
        constants: [exchange.extent.width, exchange.extent.height, curve],
        direct: direct.to_vec(),
    })
}

fn packed_hdr10(
    graph: &mut Graph<&'static str>,
    encoding: Encoding,
    format: vk::Format,
) -> Result<()> {
    if encoding != Encoding::Hdr10Pq
        || !matches!(
            format,
            vk::Format::A2B10G10R10_UNORM_PACK32 | vk::Format::A2R10G10B10_UNORM_PACK32
        )
    {
        return Err(Error::new("invalid packed HDR10 sources"));
    }
    // The originals are only sampled. Cleaning and HUD backgrounds need
    // 16-bit floats, including the alpha channel used by the HUD passes.
    for source in &mut graph.images[..2] {
        source.format = format;
    }
    Ok(())
}

impl Prepared {
    /// The first batch must only record history: one source has no motion.
    ///
    /// # Safety
    /// The exchange must be the prepared one and meet its documented contract
    /// until the context closes. Both sources must match the packed format
    /// when specified and support filtered sampling. With packed output,
    /// all destinations must support A2B10G10R10 storage writes. The device must have
    /// every feature that the model and its precision need. Direct images
    /// must stay live and match
    /// the extent, device, family access and format of the normal outputs.
    /// They require STORAGE for native writes or TRANSFER_DST and blit
    /// support for converted writes. Scheduling supplies the acquire wait.
    pub unsafe fn open(mut self, exchange: &Exchange<'_>) -> Result<Context> {
        let mut constants = [0u32; crate::context::CONSTANTS];
        constants[crate::context::TIMESTAMP] = 0.5f32.to_bits();
        // SAFETY: forwarded from the caller.
        unsafe {
            Context::open_direct(exchange, &self.graph, constants, &self.direct, |program| {
                let (code, contract) = self.programs.remove(&program).expect("one request each");
                Ok(Shader {
                    code: code.into(),
                    second: None,
                    contract,
                    lanes: self.lanes,
                    constants: Some(self.constants),
                })
            })
        }
    }
}

#[cfg(test)]
mod tests;
