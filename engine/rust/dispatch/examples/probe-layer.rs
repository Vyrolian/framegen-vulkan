// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! Explicit diagnostic layer. Never install this example.
use fgvk_dispatch::{layer, loader::Interface};

/// # Safety
/// Only a Vulkan loader may negotiate with a writable interface record.
#[no_mangle]
pub unsafe extern "system" fn vkNegotiateLoaderLayerInterfaceVersion(
    interface: *mut Interface,
) -> ash::vk::Result {
    // SAFETY: the loader owns the negotiation record for this call.
    unsafe { layer::negotiate(interface) }
}
