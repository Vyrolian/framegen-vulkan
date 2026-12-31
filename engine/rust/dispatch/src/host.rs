// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Host access to objects that the application names while a worker uses them.
//! vkQueuePresentKHR and vkAcquireNextImageKHR declare the swapchain
//! externally synchronized. The application cannot see the worker's calls, so
//! the layer keeps every other command on that swapchain apart from them.
use ash::vk;
use std::{
    ffi::CStr,
    sync::{Mutex, OnceLock, PoisonError},
};

#[derive(Clone, Copy)]
pub(crate) enum Command {
    Named(&'static CStr),
    Marker(vk::LatencyMarkerNV, u64),
}

struct Capture {
    clock: fn() -> u64,
    report: Box<dyn Fn(Command, u64, u64) + Send + Sync>,
}

/// One lower swapchain. Take it last and hold it for one lower call that
/// does not block. The guarded state belongs to the driver.
#[derive(Default)]
pub struct Host {
    access: Mutex<()>,
    capture: OnceLock<Capture>,
}

impl Host {
    pub fn with<R>(&self, call: impl FnOnce() -> R) -> R {
        let _access = self.access.lock().unwrap_or_else(PoisonError::into_inner);
        call()
    }

    pub(crate) fn capture(
        &self,
        clock: fn() -> u64,
        report: impl Fn(Command, u64, u64) + Send + Sync + 'static,
    ) {
        let _ = self.capture.set(Capture {
            clock,
            report: Box::new(report),
        });
    }

    /// Only time the part inside the mutex. A caller queued behind the
    /// worker must never be reported as holding up that worker.
    pub(crate) fn command<R>(&self, name: Command, call: impl FnOnce() -> R) -> R {
        let Some(capture) = self.capture.get() else {
            return self.with(call);
        };
        let (result, begin, end) = self.with(|| {
            let begin = (capture.clock)();
            let result = call();
            (result, begin, (capture.clock)())
        });
        if begin != 0 && end.saturating_sub(begin) >= 1_000_000 {
            (capture.report)(name, begin, end);
        }
        result
    }
}
