// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Local attached renderer. Only the staging build binds a provider.
use ash::vk;
use fgvk_dispatch::{layer, loader::Interface};

/// # Safety
/// The loader must supply a writable negotiation record.
#[no_mangle]
pub unsafe extern "system" fn vkNegotiateLoaderLayerInterfaceVersion(
    interface: *mut Interface,
) -> vk::Result {
    let Some(adapter) = option_env!("FGVK_ATTACHED_ADAPTER") else {
        return vk::Result::ERROR_INITIALIZATION_FAILED;
    };
    // SAFETY: the loader owns the record for the duration of negotiation.
    unsafe { layer::negotiate_launcher(interface, adapter) }
}
