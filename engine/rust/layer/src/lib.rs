// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! The Vulkan layer that `fgvk` starts games with.
use ash::vk;
use fgvk_dispatch::{layer, loader::Interface};

/// Names the build once per Vulkan instance.
const IDENTITY: &str = concat!(
    "framegen-vulkan: render layer active; identity=",
    env!("FGVK_LAYER_NAME"),
    "; build=",
    env!("FGVK_VERSION"),
    "; fingerprint=",
    env!("FGVK_BUILD_FINGERPRINT")
);

/// # Safety
/// The loader must supply a writable negotiation record.
#[no_mangle]
pub unsafe extern "system" fn vkNegotiateLoaderLayerInterfaceVersion(
    interface: *mut Interface,
) -> vk::Result {
    // SAFETY: the loader owns the record for the duration of negotiation.
    unsafe { layer::negotiate_launcher(interface, IDENTITY) }
}
