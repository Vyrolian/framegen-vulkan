// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Application commands that name a swapchain while the output worker may be
//! using it. Everything else about them is unchanged.
//! The present waits are absent. They block, so they cannot share the lock,
//! and an identified present has already left the worker when it returns.
use super::{anti_lag, contain, dispatch_key, mem, vk, with_state, Handle, Proc, State, Status};
use super::{DEVICES, FAILED};
use crate::host::Command;
use std::ffi::{c_void, CStr};

type HdrMetadata = unsafe extern "system" fn(
    vk::Device,
    u32,
    *const vk::SwapchainKHR,
    *const vk::HdrMetadataEXT<'_>,
);
type PastTiming =
    unsafe extern "system" fn(vk::Device, *const PastTimingInfo, *mut c_void) -> Status;

/// VkPastPresentationTimingInfoEXT, newer than the bindings.
#[repr(C)]
struct PastTimingInfo {
    s_type: vk::StructureType,
    p_next: *const c_void,
    flags: u32,
    swapchain: vk::SwapchainKHR,
}

macro_rules! guarded {
    ($($field:ident $name:literal ($($arg:ident: $ty:ty),*) -> $ret:ty = $missing:expr;)*) => {
        /// The next layer's commands.
        pub(super) struct Commands {
            hdr: Option<HdrMetadata>,
            anti_lag: Option<anti_lag::Update>,
            marker: Option<vk::PFN_vkSetLatencyMarkerNV>,
            past: Option<PastTiming>,
            sleep: Option<vk::PFN_vkLatencySleepNV>,
            $($field: Option<unsafe extern "system" fn(vk::Device, vk::SwapchainKHR, $($ty),*) -> $ret>,)*
        }

        impl Commands {
            /// # Safety
            /// `resolve` returns this device's own next-layer commands.
            pub(super) unsafe fn load(resolve: impl Fn(&CStr) -> Proc) -> Self {
                // SAFETY: each name fixes its command's type.
                unsafe {
                    Self {
                        hdr: mem::transmute::<Proc, Option<HdrMetadata>>(resolve(c"vkSetHdrMetadataEXT")),
                        anti_lag: mem::transmute::<Proc, Option<anti_lag::Update>>(resolve(c"vkAntiLagUpdateAMD")),
                        marker: mem::transmute::<Proc, Option<vk::PFN_vkSetLatencyMarkerNV>>(resolve(c"vkSetLatencyMarkerNV")),
                        past: mem::transmute::<Proc, Option<PastTiming>>(resolve(c"vkGetPastPresentationTimingEXT")),
                        sleep: mem::transmute::<Proc, Option<vk::PFN_vkLatencySleepNV>>(resolve(c"vkLatencySleepNV")),
                        $($field: mem::transmute::<
                            Proc,
                            Option<unsafe extern "system" fn(vk::Device, vk::SwapchainKHR, $($ty),*) -> $ret>,
                        >(resolve($name)),)*
                    }
                }
            }
        }

        pub(super) fn wrap(name: &[u8]) -> Option<Proc> {
            $(if name == $name.to_bytes() {
                return Some(proc_address!(
                    $field,
                    unsafe extern "system" fn(vk::Device, vk::SwapchainKHR, $($ty),*) -> $ret
                ));
            })*
            Some(match name {
                b"vkSetHdrMetadataEXT" => proc_address!(hdr, HdrMetadata),
                b"vkAntiLagUpdateAMD" => proc_address!(anti_lag, anti_lag::Update),
                b"vkSetLatencyMarkerNV" => proc_address!(marker, vk::PFN_vkSetLatencyMarkerNV),
                b"vkLatencySleepNV" => proc_address!(sleep, vk::PFN_vkLatencySleepNV),
                b"vkGetPastPresentationTimingEXT" => proc_address!(past, PastTiming),
                _ => return None,
            })
        }

        $(unsafe extern "system" fn $field(
            device: vk::Device,
            swapchain: vk::SwapchainKHR,
            $($arg: $ty),*
        ) -> $ret {
            // SAFETY: the caller's own arguments, forwarded unchanged.
            unsafe {
                find(device, $missing, |state| {
                    let display=state.displays.get(swapchain);
                    let (owner,commands)=display.as_ref().map_or((device,&state.guarded),|d|(d.handle(),&d.guarded));
                    match commands.$field {
                    Some(lower) => state
                        .device(device)
                        .command(swapchain, Command::Named($name), || lower(owner, swapchain, $($arg),*)),
                    None => $missing,
                }})
            }
        })*
    };
}

guarded! {
    latency_timings c"vkGetLatencyTimingsNV" (info: *mut vk::GetLatencyMarkerInfoNV<'_>) -> () = ();
    status c"vkGetSwapchainStatusKHR" () -> Status = FAILED;
    counter c"vkGetSwapchainCounterEXT" (counter: vk::SurfaceCounterFlagsEXT, value: *mut u64) -> Status = FAILED;
    local_dimming c"vkSetLocalDimmingAMD" (enable: vk::Bool32) -> () = ();
    refresh_cycle c"vkGetRefreshCycleDurationGOOGLE" (cycle: *mut c_void) -> Status = FAILED;
    past_google c"vkGetPastPresentationTimingGOOGLE" (count: *mut u32, timings: *mut c_void) -> Status = FAILED;
    timing_queue c"vkSetSwapchainPresentTimingQueueSizeEXT" (size: u32) -> Status = FAILED;
    timing_properties c"vkGetSwapchainTimingPropertiesEXT" (timing: *mut c_void, counter: *mut u64) -> Status = FAILED;
    timing_domains c"vkGetSwapchainTimeDomainPropertiesEXT" (domains: *mut c_void, counter: *mut u64) -> Status = FAILED;
}

/// # Safety
/// `device` is a live device from the loader.
unsafe fn find<R>(device: vk::Device, missing: R, call: impl FnOnce(&State) -> R) -> R
where
    R: Copy,
{
    contain(missing, || {
        // SAFETY: guaranteed by the caller.
        let Some(device) = DEVICES.get(unsafe { dispatch_key(device.as_raw()) }) else {
            return missing;
        };
        device.swapchains.as_ref().map_or(missing, call)
    })
}

unsafe extern "system" fn hdr(
    device: vk::Device,
    count: u32,
    swapchains: *const vk::SwapchainKHR,
    metadata: *const vk::HdrMetadataEXT<'_>,
) {
    // SAFETY: both arrays span count. Each element is independent of the others.
    unsafe {
        find(device, (), |state| {
            for index in 0..count as usize {
                let swapchain = swapchains.add(index);
                let display = state.displays.get(*swapchain);
                let (owner, commands) = display
                    .as_ref()
                    .map_or((device, &state.guarded), |d| (d.handle(), &d.guarded));
                let Some(lower) = commands.hdr else { continue };
                state.device(device).command(
                    *swapchain,
                    Command::Named(c"vkSetHdrMetadataEXT"),
                    || lower(owner, 1, swapchain, metadata.add(index)),
                );
            }
        });
    }
}

unsafe extern "system" fn anti_lag(device: vk::Device, data: *const anti_lag::Data) {
    // SAFETY: the caller's data is live for the call.
    unsafe {
        find(device, (), |state| {
            if let Some(lower) = state.guarded.anti_lag {
                state.anti_lag.update(device, data, lower);
            }
        });
    }
}

unsafe extern "system" fn marker(
    device: vk::Device,
    swapchain: vk::SwapchainKHR,
    info: *const vk::SetLatencyMarkerInfoNV<'_>,
) {
    // SAFETY: the caller's info is live for the call and forwarded unchanged.
    unsafe {
        find(device, (), |state| {
            let Some(lower) = state.guarded.marker else {
                return;
            };
            let (marker, id) = ((*info).marker, (*info).present_id);
            if marker == vk::LatencyMarkerNV::SIMULATION_START && state.origins.follows_markers() {
                state.origins.simulation(swapchain, id);
            }
            state.reflex.marker(swapchain, marker, id);
            state.watched.marker(swapchain, marker, id);
            state
                .device(device)
                .command(swapchain, Command::Marker(marker, id), || {
                    lower(device, swapchain, info)
                });
        });
    }
}

unsafe extern "system" fn sleep(
    device: vk::Device,
    swapchain: vk::SwapchainKHR,
    info: *const vk::LatencySleepInfoNV<'_>,
) -> Status {
    // SAFETY: the caller's info is live for the call and forwarded unchanged.
    unsafe {
        find(device, FAILED, |state| {
            let Some(lower) = state.guarded.sleep else {
                return FAILED;
            };
            let started = state.origins.sleep();
            state.reflex.adopt(swapchain);
            let status = state.device(device).command(
                swapchain,
                Command::Named(c"vkLatencySleepNV"),
                || lower(device, swapchain, info),
            );
            if status == Status::SUCCESS {
                let info = &*info;
                state
                    .reflex
                    .sleep(swapchain, info.signal_semaphore, info.value, started);
            }
            status
        })
    }
}

unsafe extern "system" fn past(
    device: vk::Device,
    info: *const PastTimingInfo,
    properties: *mut c_void,
) -> Status {
    // SAFETY: the caller's info is live for the call.
    unsafe {
        with_state(device.as_raw(), |state| {
            let display = state.displays.get((*info).swapchain);
            let (owner, commands) = display
                .as_ref()
                .map_or((device, &state.guarded), |d| (d.handle(), &d.guarded));
            let Some(lower) = commands.past else {
                return FAILED;
            };
            state.device(device).command(
                (*info).swapchain,
                Command::Named(c"vkGetPastPresentationTimingEXT"),
                || lower(owner, info, properties),
            )
        })
    }
}
