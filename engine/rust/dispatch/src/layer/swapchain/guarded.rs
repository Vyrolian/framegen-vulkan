// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Application commands that name a swapchain or its presentation fence while
//! the output worker may be using it. Everything else about them is unchanged.
//! The present waits are absent. They block, so they cannot share the lock,
//! and an identified present has already left the worker when it returns.
use super::{contain, dispatch_key, mem, vk, with_state, Handle, Proc, State, Status};
use super::{Alloc, DEVICES, FAILED};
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
            marker: Option<vk::PFN_vkSetLatencyMarkerNV>,
            past: Option<PastTiming>,
            reset: Option<vk::PFN_vkResetFences>,
            destroy: Option<vk::PFN_vkDestroyFence>,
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
                        marker: mem::transmute::<Proc, Option<vk::PFN_vkSetLatencyMarkerNV>>(resolve(c"vkSetLatencyMarkerNV")),
                        past: mem::transmute::<Proc, Option<PastTiming>>(resolve(c"vkGetPastPresentationTimingEXT")),
                        reset: mem::transmute::<Proc, Option<vk::PFN_vkResetFences>>(resolve(c"vkResetFences")),
                        destroy: mem::transmute::<Proc, Option<vk::PFN_vkDestroyFence>>(resolve(c"vkDestroyFence")),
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
                b"vkSetLatencyMarkerNV" => proc_address!(marker, vk::PFN_vkSetLatencyMarkerNV),
                b"vkGetPastPresentationTimingEXT" => proc_address!(past, PastTiming),
                b"vkResetFences" => proc_address!(reset, vk::PFN_vkResetFences),
                b"vkDestroyFence" => proc_address!(destroy, vk::PFN_vkDestroyFence),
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
                find(device, $missing, |state| match state.guarded.$field {
                    Some(lower) => state
                        .device(device)
                        .exclusive(swapchain, || lower(device, swapchain, $($arg),*)),
                    None => $missing,
                })
            }
        })*
    };
}

guarded! {
    latency_sleep c"vkLatencySleepNV" (info: *const vk::LatencySleepInfoNV<'_>) -> Status = FAILED;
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
            let Some(lower) = state.guarded.hdr else {
                return;
            };
            for index in 0..count as usize {
                let swapchain = swapchains.add(index);
                state.device(device).exclusive(*swapchain, || {
                    lower(device, 1, swapchain, metadata.add(index))
                });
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
            if let Some(live) = state.origins.live() {
                let (marker, id) = ((*info).marker, (*info).present_id);
                if marker == vk::LatencyMarkerNV::SIMULATION_START {
                    live.simulation(swapchain, id);
                } else {
                    state.reflex.marker(swapchain, marker, id);
                }
            }
            state
                .device(device)
                .exclusive(swapchain, || lower(device, swapchain, info));
        });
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
            let Some(lower) = state.guarded.past else {
                return FAILED;
            };
            state
                .device(device)
                .exclusive((*info).swapchain, || lower(device, info, properties))
        })
    }
}

fn settle(state: &State, fences: &[vk::Fence]) {
    if let Some(factory) = &state.factory {
        factory.private.settle(fences);
    }
}

unsafe extern "system" fn reset(
    device: vk::Device,
    count: u32,
    fences: *const vk::Fence,
) -> Status {
    // SAFETY: the caller's array spans count.
    unsafe {
        with_state(device.as_raw(), |state| {
            let Some(lower) = state.guarded.reset else {
                return FAILED;
            };
            if count != 0 {
                settle(state, std::slice::from_raw_parts(fences, count as usize));
            }
            lower(device, count, fences)
        })
    }
}

unsafe extern "system" fn destroy(device: vk::Device, fence: vk::Fence, alloc: Alloc<'_>) {
    // SAFETY: forwarded unchanged.
    unsafe {
        find(device, (), |state| {
            if let Some(lower) = state.guarded.destroy {
                settle(state, &[fence]);
                lower(device, fence, alloc);
            }
        });
    }
}
