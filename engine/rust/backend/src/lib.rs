// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Frame generation models on a borrowed Vulkan device. No Vulkan loader, no
//! window system and no knowledge of presentation.
mod cache;
mod context;
pub mod flow;
mod gpu;
pub mod graph;
pub mod lossless;
mod spirv;

use ash::vk;
use std::fmt;

pub use context::{Context, DirectOutput};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Error {
    pub status: vk::Result,
    message: String,
}

pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    pub(crate) fn new(message: impl Into<String>) -> Self {
        Self {
            status: vk::Result::ERROR_UNKNOWN,
            message: message.into(),
        }
    }
}

impl From<vk::Result> for Error {
    fn from(status: vk::Result) -> Self {
        Self {
            status,
            message: format!("Vulkan call failed with {status:?}"),
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Error {}

/// What the exchanged images hold.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum Encoding {
    Sdr8 = 0,
    SdrHighPrecision = 1,
    ScRgbLinear = 2,
    Hdr10Pq = 3,
}

impl Encoding {
    pub const fn format(self) -> vk::Format {
        match self {
            Self::Sdr8 => vk::Format::R8G8B8A8_UNORM,
            Self::SdrHighPrecision | Self::ScRgbLinear | Self::Hdr10Pq => {
                vk::Format::R16G16B16A16_SFLOAT
            }
        }
    }
}

/// Handles borrowed from the renderer until the context closes. The sources
/// arrive in GENERAL. Destinations are overwritten and left in GENERAL.
pub struct Exchange<'a> {
    pub device: &'a ash::Device,
    pub memory: &'a vk::PhysicalDeviceMemoryProperties,
    /// The loader callback for command buffers created inside a layer.
    pub set_data:
        Option<unsafe extern "system" fn(vk::Device, *mut std::ffi::c_void) -> vk::Result>,
    pub family: u32,
    pub sources: [vk::Image; 2],
    /// `outputs` images for each independent set.
    pub destinations: &'a [vk::Image],
    pub outputs: usize,
    /// Images of another format, one per destination or none. Each output is
    /// converted into its image and that one is left in GENERAL. Then all sets
    /// may name the same destinations, and the family needs graphics support.
    pub converted: &'a [vk::Image],
    /// A timeline at zero, shared with the caller's source copies.
    pub timeline: vk::Semaphore,
    pub extent: vk::Extent2D,
    pub encoding: Encoding,
    /// Where to keep compiled shaders for the next context or game.
    pub cache: Option<&'a std::path::Path>,
}
