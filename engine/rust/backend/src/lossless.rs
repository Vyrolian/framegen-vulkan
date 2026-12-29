// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Lossless Scaling frame generation from the user's own Lossless.dll.
mod chain;
mod dll;
mod dxbc;
mod hash;
mod model;
pub(crate) mod shaders;
mod translate;

use crate::{
    gpu::Shader,
    spirv::{self, split},
    Context, Encoding, Error, Exchange, Result,
};
use chain::{Program, Settings};
pub use model::Model;
use std::sync::Arc;

#[derive(Clone, Copy, Debug)]
pub struct Quality {
    /// Source size divided by the size motion is estimated at, 1 to 4.
    pub inverse_scale: f32,
    pub performance: bool,
    /// Give independent outputs their own pipelines. Measured on RADV only.
    pub split_outputs: bool,
}

fn shader(model: &Model, program: Program, quality: Quality) -> Result<Shader> {
    let embedded = |code: &[u32]| Shader {
        code: code.into(),
        second: None,
        contract: spirv::Contract::new(1, 1, 0, 1),
        lanes: None,
        constants: None,
    };
    let id = match program {
        Program::PqToLinear => return Ok(embedded(&shaders::HDR10_PQ_TO_SC_RGB)),
        Program::LinearToPq => return Ok(embedded(&shaders::SC_RGB_TO_HDR10_PQ)),
        Program::GenerateHigh => model::GENERATE,
        Program::Stage(id) => id,
    };
    let mut code = model.code(id, quality.performance)?;
    if id == model::GENERATE {
        // The DLL's own copy may leave its output format open.
        let format = if program == Program::GenerateHigh {
            spirv::RGBA16F
        } else {
            spirv::RGBA8
        };
        spirv::set_storage_format(Arc::make_mut(&mut code), format)?;
    }
    // Measured only with the DLL's own FP16 stages in quality mode.
    let candidate = matches!(id, 270 | 260 | 261 | 264 | 265);
    let halves = (candidate && quality.split_outputs && !quality.performance)
        .then(|| model.native_fp16())
        .filter(|&native| native)
        .and_then(|_| split::split(&code));
    let (code, second) = match halves {
        Some([first, second]) => (first.into(), Some(second.into())),
        None => (code, None),
    };
    Ok(Shader {
        code,
        second,
        contract: model::contract(id, quality.performance),
        lanes: None,
        constants: None,
    })
}

/// # Safety
/// The exchange must meet its documented contract until the context closes.
pub unsafe fn open(exchange: &Exchange<'_>, model: &Model, quality: Quality) -> Result<Context> {
    if !(1.0..=4.0).contains(&quality.inverse_scale) {
        return Err(Error::new("motion scale is outside its supported range"));
    }
    let graph = chain::build(&Settings {
        extent: exchange.extent,
        inverse_scale: quality.inverse_scale,
        performance: quality.performance,
        encoding: exchange.encoding,
        destinations: exchange.destinations.len(),
    });
    let linear = matches!(exchange.encoding, Encoding::ScRgbLinear | Encoding::Hdr10Pq);
    // The model's constant buffer: input offset, first iterations, colour
    // kind, HDR, inverse scale, timestamp, interface threshold.
    let mut constants = [0u32; crate::context::CONSTANTS];
    constants[4] = if linear { 2 } else { 0 };
    constants[5] = u32::from(linear);
    constants[6] = quality.inverse_scale.to_bits();
    constants[crate::context::TIMESTAMP] = 0.5f32.to_bits();
    constants[8] = 0.5f32.to_bits();
    // SAFETY: forwarded from the caller.
    unsafe {
        Context::open(exchange, &graph, constants, |program| {
            shader(model, program, quality)
        })
    }
}
