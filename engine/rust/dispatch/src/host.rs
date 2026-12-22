// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Host access to objects that the application names while a worker uses them.
//! vkQueuePresentKHR and vkAcquireNextImageKHR declare the swapchain
//! externally synchronized. The application cannot see the worker's calls, so
//! the layer keeps every other command on that swapchain apart from them.
use ash::vk::{self, Handle};
use std::sync::{
    atomic::{AtomicU64, Ordering::SeqCst},
    Mutex, PoisonError,
};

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

/// The fence that a private queue command currently names. The GPU can signal
/// it before that command returns, and the application may then reset or
/// destroy it. Written only under the private queue lock.
#[derive(Default)]
pub(crate) struct Named(AtomicU64);

pub(crate) struct Naming<'a>(&'a Named);

impl Named {
    pub fn enter(&self, fence: vk::Fence) -> Naming<'_> {
        self.0.store(fence.as_raw(), SeqCst);
        Naming(self)
    }

    pub fn contains(&self, fences: &[vk::Fence]) -> bool {
        let current = self.0.load(SeqCst);
        current != 0 && fences.iter().any(|f| f.as_raw() == current)
    }
}

impl Drop for Naming<'_> {
    fn drop(&mut self) {
        self.0 .0.store(0, SeqCst);
    }
}
