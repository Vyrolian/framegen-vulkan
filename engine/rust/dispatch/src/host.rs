// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Host access to objects that the application names while a worker uses them.
//! vkQueuePresentKHR and vkAcquireNextImageKHR declare the swapchain
//! externally synchronized. The application cannot see the worker's calls, so
//! the layer serializes conflicting commands on that swapchain.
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

    /// Time the lower call, excluding any wait for access. Send the record
    /// after releasing the mutex so the writer cannot delay the worker.
    pub(crate) fn command<R>(&self, name: Command, call: impl FnOnce() -> R) -> R {
        let run = || {
            let Some(capture) = self.capture.get() else {
                return (call(), None);
            };
            let begin = (capture.clock)();
            let result = call();
            let end = (capture.clock)();
            let slow = begin != 0 && end.saturating_sub(begin) >= 1_000_000;
            (result, slow.then_some((capture, begin, end)))
        };
        let (result, report) = match name {
            // vkSetLatencyMarkerNV explicitly allows concurrent swapchain
            // access except destruction. Forward synchronously while the
            // application owns the live handle, never on a deferred task.
            Command::Marker(..) => run(),
            Command::Named(_) => self.with(run),
        };
        if let Some((capture, begin, end)) = report {
            (capture.report)(name, begin, end);
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marker_leaves_worker_access_free_but_sleep_and_timing_queries_exclude_it() {
        let host = Host::default();
        host.command(
            Command::Marker(vk::LatencyMarkerNV::PRESENT_END, 5579),
            || {
                assert!(host.access.try_lock().is_ok());
            },
        );
        for name in [c"vkLatencySleepNV", c"vkGetLatencyTimingsNV"] {
            host.command(Command::Named(name), || {
                assert!(host.access.try_lock().is_err());
            });
        }
    }
}
