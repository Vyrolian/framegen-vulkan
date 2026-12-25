// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Layer ABI helpers. No linked Vulkan loader or global layer state.
pub mod acquire;
#[cfg(feature = "backend-probe")]
pub mod backend;
pub mod copy;
pub mod device;
mod device_sizes;
pub mod extensions;
mod features;
#[cfg(feature = "layer-probe")]
mod feed;
pub mod handles;
#[cfg(feature = "layer-probe")]
mod hold;
pub mod host;
pub mod images;
#[cfg(feature = "layer-probe")]
pub mod layer;
pub mod layout;
pub mod loader;
pub mod physical;
pub mod present;
pub mod private;
pub mod queues;
pub mod registry;
#[cfg(feature = "layer-probe")]
mod release;
pub mod transport;
pub mod wsi;

use std::panic::{catch_unwind, AssertUnwindSafe};

fn contain<T>(failure: T, operation: impl FnOnce() -> T) -> T {
    match catch_unwind(AssertUnwindSafe(operation)) {
        Ok(status) => status,
        Err(payload) => {
            // A user-supplied panic payload can itself panic when dropped.
            if let Err(second) = catch_unwind(AssertUnwindSafe(|| drop(payload))) {
                std::mem::forget(second);
            }
            failure
        }
    }
}
