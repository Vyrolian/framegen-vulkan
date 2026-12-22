// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Host access to objects that the application names while a worker uses them.
//! vkQueuePresentKHR and vkAcquireNextImageKHR declare the swapchain
//! externally synchronized. The application cannot see the worker's calls, so
//! the layer keeps every other command on that swapchain apart from them.
use std::sync::{Mutex, PoisonError};

/// One lower swapchain. Take it last and hold it for one lower call that
/// does not block. The guarded state belongs to the driver.
#[derive(Default)]
pub struct Host(Mutex<()>);

impl Host {
    pub fn with<R>(&self, call: impl FnOnce() -> R) -> R {
        let _access = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        call()
    }
}
