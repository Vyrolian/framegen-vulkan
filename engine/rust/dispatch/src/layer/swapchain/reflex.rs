// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! The application's Reflex state on a managed swapchain. At an output cap
//! the driver's own limiter holds the game, before it samples input. Present
//! markers pass through untouched. See "Reflex" in RUST-RENDERER.md.
use super::Status;
use crate::host::Host;
use ash::vk;
use fgvk_policy::latency::reflex_interval_us;
use std::{
    io::Write,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

#[derive(Clone, Copy)]
struct Request {
    low_latency: vk::Bool32,
    boost: vk::Bool32,
    interval_us: u32,
}

#[derive(Default)]
struct State {
    request: Option<Request>,
    generating: bool,
    cap: f64,
    forwarded_us: u32,
}

/// Submissions to the private presentation queue are not the game's work.
/// Without this the driver counts them as part of the game's frames, and at
/// the GPU's limit its sleep before the next frame shrinks to nothing.
///
/// # Safety
/// The queue is live and idle, and `lower` is its device's command.
pub(super) unsafe fn mark_queue(lower: vk::PFN_vkQueueNotifyOutOfBandNV, queue: vk::Queue) {
    let off = std::env::var_os("FGVK_REFLEX_OUT_OF_BAND").is_some_and(|v| v == "off");
    if !off {
        let info =
            vk::OutOfBandQueueTypeInfoNV::default().queue_type(vk::OutOfBandQueueTypeNV::PRESENT);
        // SAFETY: guaranteed by the caller.
        unsafe { lower(queue, &info) };
    }
    let _ = writeln!(
        std::io::stderr(),
        "framegen-vulkan: reflex out-of-band queue: applied={}",
        !off
    );
}

/// The frame that the application's next present belongs to, from its own
/// markers. Read by the Live panel only.
#[derive(Default)]
struct Markers {
    out_of_band: u64,
    start: Option<u64>,
}

/// One swapchain's sleep mode. The application may set it from any thread,
/// so the driver call stays under the lock that orders the decisions.
pub(super) struct Reflex {
    device: vk::Device,
    handle: vk::SwapchainKHR,
    lower: vk::PFN_vkSetLatencySleepModeNV,
    access: Arc<Host>,
    state: Mutex<State>,
    markers: Mutex<Markers>,
}

impl Reflex {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// # Safety
    /// As for vkSetLatencySleepModeNV on this live swapchain.
    unsafe fn send(&self, info: *const vk::LatencySleepModeInfoNV<'_>) -> Status {
        // SAFETY: guaranteed by the caller, apart from the worker's calls.
        self.access
            .with(|| unsafe { (self.lower)(self.device, self.handle, info) })
    }

    fn marker(&self, marker: vk::LatencyMarkerNV, id: u64) {
        let mut markers = self.markers.lock().unwrap_or_else(PoisonError::into_inner);
        match marker {
            vk::LatencyMarkerNV::OUT_OF_BAND_PRESENT_START => markers.out_of_band = id,
            vk::LatencyMarkerNV::OUT_OF_BAND_PRESENT_END => markers.out_of_band = 0,
            vk::LatencyMarkerNV::PRESENT_START => markers.start = Some(id),
            _ => {}
        }
    }

    /// As ReflexPresentAttribution. Call once per application present. Zero
    /// means that no marker named the frame.
    pub(super) fn frame(&self) -> u64 {
        let mut markers = self.markers.lock().unwrap_or_else(PoisonError::into_inner);
        if markers.out_of_band != 0 {
            return markers.out_of_band;
        }
        markers.start.take().unwrap_or(0)
    }

    /// # Safety
    /// `info` is null or a valid sleep mode whose chain is live.
    unsafe fn request(&self, info: *const vk::LatencySleepModeInfoNV<'_>) -> Status {
        let mut state = self.lock();
        // SAFETY: the caller supplies a live info or null.
        let Some(app) = (unsafe { info.as_ref() }) else {
            // A null request turns the driver's low latency mode off.
            let status = unsafe { self.send(info) };
            if status == Status::SUCCESS {
                state.request = None;
                state.forwarded_us = 0;
            }
            return status;
        };
        let mut sent = *app;
        sent.minimum_interval_us = reflex_interval_us(
            app.minimum_interval_us,
            app.low_latency_mode != vk::FALSE,
            state.generating,
            state.cap,
        );
        // SAFETY: a copy of the live request, with its original chain.
        let status = unsafe { self.send(&sent) };
        if status == Status::SUCCESS {
            state.request = Some(Request {
                low_latency: app.low_latency_mode,
                boost: app.low_latency_boost,
                interval_us: app.minimum_interval_us,
            });
            self.accepted(
                &mut state,
                app.minimum_interval_us,
                sent.minimum_interval_us,
            );
        }
        status
    }

    /// Once per present. Calls the driver only when the interval changes.
    /// Returns whether the game's own limiter is holding it.
    pub(super) fn observe(&self, generating: bool, cap: f64) -> bool {
        let mut state = self.lock();
        state.generating = generating;
        state.cap = cap;
        let Some(request) = state.request else {
            return false;
        };
        let on = request.low_latency != vk::FALSE;
        let interval = reflex_interval_us(request.interval_us, on, generating, cap);
        if interval != state.forwarded_us {
            let info = vk::LatencySleepModeInfoNV {
                low_latency_mode: request.low_latency,
                low_latency_boost: request.boost,
                minimum_interval_us: interval,
                ..Default::default()
            };
            // SAFETY: the swapchain is live for the whole present.
            if unsafe { self.send(&info) } == Status::SUCCESS {
                self.accepted(&mut state, request.interval_us, interval);
            }
        }
        on
    }

    fn accepted(&self, state: &mut State, app: u32, sent: u32) {
        if std::mem::replace(&mut state.forwarded_us, sent) != sent {
            let _ = writeln!(
                std::io::stderr(),
                "framegen-vulkan: reflex frame limit: app_interval_us={app} applied_interval_us={sent}"
            );
        }
    }
}

/// Managed swapchains of one device whose application enabled Reflex.
#[derive(Default)]
pub(super) struct Swapchains(Mutex<Vec<Arc<Reflex>>>);

impl Swapchains {
    fn lock(&self) -> MutexGuard<'_, Vec<Arc<Reflex>>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn track(
        &self,
        device: vk::Device,
        handle: vk::SwapchainKHR,
        lower: Option<vk::PFN_vkSetLatencySleepModeNV>,
        access: &Arc<Host>,
    ) -> Option<Arc<Reflex>> {
        let limit = Arc::new(Reflex {
            device,
            handle,
            lower: lower?,
            access: access.clone(),
            state: Mutex::default(),
            markers: Mutex::default(),
        });
        let mut all = self.lock();
        all.retain(|l| l.handle != handle);
        all.push(limit.clone());
        Some(limit)
    }

    pub(super) fn forget(&self, handle: vk::SwapchainKHR) {
        self.lock().retain(|l| l.handle != handle);
    }

    pub(super) fn marker(&self, handle: vk::SwapchainKHR, marker: vk::LatencyMarkerNV, id: u64) {
        let limit = self.lock().iter().find(|l| l.handle == handle).cloned();
        if let Some(limit) = limit {
            limit.marker(marker, id);
        }
    }

    /// # Safety
    /// Valid vkSetLatencySleepModeNV arguments. None is a native swapchain.
    pub(super) unsafe fn request(
        &self,
        handle: vk::SwapchainKHR,
        info: *const vk::LatencySleepModeInfoNV<'_>,
    ) -> Option<Status> {
        let limit = self.lock().iter().find(|l| l.handle == handle).cloned()?;
        // SAFETY: forwarded from the caller.
        Some(unsafe { limit.request(info) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ash::vk::Handle;
    use std::cell::RefCell;

    thread_local!(static SENT: RefCell<Vec<Option<(u32, u32)>>> = const { RefCell::new(Vec::new()) });
    unsafe extern "system" fn driver(
        _: vk::Device,
        _: vk::SwapchainKHR,
        info: *const vk::LatencySleepModeInfoNV<'_>,
    ) -> Status {
        // SAFETY: the limit passes null or its live copy.
        let sent = unsafe { info.as_ref() }.map(|i| (i.low_latency_mode, i.minimum_interval_us));
        SENT.with_borrow_mut(|s| s.push(sent));
        Status::SUCCESS
    }

    #[test]
    fn the_driver_holds_the_cap_and_hears_only_changes() {
        let chains = Swapchains::default();
        let handle = vk::SwapchainKHR::from_raw(1);
        let access = Arc::default();
        assert!(chains
            .track(vk::Device::null(), handle, None, &access)
            .is_none());
        let limit = chains
            .track(vk::Device::null(), handle, Some(driver), &access)
            .unwrap();
        assert!(!limit.observe(true, 100.0));
        let on = vk::LatencySleepModeInfoNV::default().low_latency_mode(true);
        // SAFETY: live arguments, and the driver is the function above.
        unsafe {
            assert_eq!(chains.request(handle, &on), Some(Status::SUCCESS));
            assert!(limit.observe(true, 100.0));
            assert!(limit.observe(true, 50.0));
            assert!(limit.observe(false, 50.0));
            assert_eq!(
                chains.request(handle, std::ptr::null()),
                Some(Status::SUCCESS)
            );
            assert!(!limit.observe(true, 50.0));
            chains.forget(handle);
            assert_eq!(chains.request(handle, &on), None);
        }
        assert_eq!(
            SENT.take(),
            [Some((1, 10_000)), Some((1, 20_000)), Some((1, 0)), None]
        );
    }
}
