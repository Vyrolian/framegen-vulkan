// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Layer ABI helpers. No linked Vulkan loader or global layer state.

/// One line in the game's log. Unlike `eprintln`, a closed one is no error.
#[cfg(not(test))]
macro_rules! log {
    ($($line:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stderr(), $($line)*);
    }};
}
/// The test harness only holds back the lines of `eprintln`.
#[cfg(test)]
macro_rules! log {
    ($($line:tt)*) => { eprintln!($($line)*) };
}

pub mod acquire;
pub mod backend;
pub mod copy;
pub mod device;
mod device_sizes;
pub mod extensions;
mod features;
mod feed;
pub mod handles;
mod hold;
pub mod host;
pub mod images;
pub mod layer;
pub mod layout;
pub mod loader;
pub mod physical;
pub mod present;
pub mod private;
pub mod queues;
pub mod registry;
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
