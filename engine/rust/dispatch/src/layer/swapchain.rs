// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Per-device WSI forwarding and opt-in private copy probe.
mod anti_lag;
mod creation;
mod direct;
mod guarded;
mod ids;
mod reflex;
mod watch;
use super::{dispatch_key, Alloc, Proc, DEVICES, FAILED};
use crate::{
    contain,
    device::Created,
    feed::Feed,
    present,
    private::Idle,
    registry::{Entry, Registry, Removed},
    release::{self, GATE},
    wsi,
};
use ash::vk::{self, Handle, Result as Status};
use creation::create;
pub(super) use direct::{gamescope, Profiles};
use direct::{Factory, Route};
use fgvk_policy::Time;
use ids::Answer;
use std::{
    ffi::CStr,
    mem,
    sync::atomic::{AtomicU64, Ordering::Relaxed},
    sync::Arc,
};
pub(super) use watch::wanted as watching;

/// Recording needs surface and swapchain lifetimes, presents and latency
/// markers. Leave the game's queues, submissions and image layouts alone.
pub(super) fn watch_command(name: &[u8], lower: Proc) -> Proc {
    match name {
        b"vkCreateSwapchainKHR"
        | b"vkDestroySwapchainKHR"
        | b"vkQueuePresentKHR"
        | b"vkSetLatencySleepModeNV"
        | b"vkLatencySleepNV"
        | b"vkSetLatencyMarkerNV" => wrap(name, lower),
        b"vkAntiLagUpdateAMD" if reflex::refused() => wrap(name, lower),
        _ => lower,
    }
}

pub(super) fn wrap(name: &[u8], lower: Proc) -> Proc {
    lower?;
    match name {
        b"vkDeviceWaitIdle" => proc_address!(device_idle, vk::PFN_vkDeviceWaitIdle),
        b"vkQueueWaitIdle" => proc_address!(queue_idle, vk::PFN_vkQueueWaitIdle),
        b"vkCreateSwapchainKHR" => proc_address!(create, vk::PFN_vkCreateSwapchainKHR),
        b"vkDestroySwapchainKHR" => proc_address!(destroy, vk::PFN_vkDestroySwapchainKHR),
        b"vkGetSwapchainImagesKHR" => proc_address!(enumerate, vk::PFN_vkGetSwapchainImagesKHR),
        b"vkAcquireNextImageKHR" => proc_address!(acquire, vk::PFN_vkAcquireNextImageKHR),
        b"vkAcquireNextImage2KHR" => proc_address!(acquire2, vk::PFN_vkAcquireNextImage2KHR),
        b"vkReleaseSwapchainImagesEXT" => {
            proc_address!(release_ext, vk::PFN_vkReleaseSwapchainImagesEXT)
        }
        b"vkReleaseSwapchainImagesKHR" => {
            proc_address!(release_khr, vk::PFN_vkReleaseSwapchainImagesEXT)
        }
        b"vkQueuePresentKHR" => proc_address!(queue_present, vk::PFN_vkQueuePresentKHR),
        b"vkQueueSubmit" => proc_address!(submit, vk::PFN_vkQueueSubmit),
        b"vkQueueSubmit2" | b"vkQueueSubmit2KHR" => {
            proc_address!(submit2, vk::PFN_vkQueueSubmit2)
        }
        b"vkWaitSemaphores" | b"vkWaitSemaphoresKHR" => {
            proc_address!(wait_semaphores, vk::PFN_vkWaitSemaphores)
        }
        b"vkWaitForPresentKHR" => proc_address!(wait_present, vk::PFN_vkWaitForPresentKHR),
        b"vkWaitForPresent2KHR" => proc_address!(wait_present2, WaitForPresent2),
        b"vkSetLatencySleepModeNV" => {
            proc_address!(sleep_mode, vk::PFN_vkSetLatencySleepModeNV)
        }
        _ => guarded::wrap(name).unwrap_or(lower),
    }
}

/// VkPresentWait2InfoKHR, newer than the bindings.
#[derive(Clone, Copy)]
#[repr(C)]
struct PresentWait2 {
    s_type: vk::StructureType,
    p_next: *const std::ffi::c_void,
    present_id: u64,
    timeout: u64,
}
type WaitForPresent2 =
    unsafe extern "system" fn(vk::Device, vk::SwapchainKHR, *const PresentWait2) -> Status;

type ReleaseImages = vk::PFN_vkReleaseSwapchainImagesEXT;

pub(super) struct State {
    displays: direct::isolation::Owners,
    output: fgvk_policy::profile::Output,
    pub(super) mismatch: Option<super::surface::Mismatch>,
    live: Registry<Route>,
    origins: super::surface::Origins,
    outputs: super::dmabuf::Outputs,
    ids: ids::Deliveries,
    factory: Option<Arc<Factory>>,
    release_ext: Option<vk::PFN_vkReleaseSwapchainImagesEXT>,
    release_khr: Option<vk::PFN_vkReleaseSwapchainImagesEXT>,
    create: vk::PFN_vkCreateSwapchainKHR,
    destroy: vk::PFN_vkDestroySwapchainKHR,
    enumerate: vk::PFN_vkGetSwapchainImagesKHR,
    acquire: vk::PFN_vkAcquireNextImageKHR,
    acquire2: Option<vk::PFN_vkAcquireNextImage2KHR>,
    lower: present::Lower,
    submit2: Option<vk::PFN_vkQueueSubmit2>,
    wait_semaphores: Option<vk::PFN_vkWaitSemaphores>,
    wait_present: Option<vk::PFN_vkWaitForPresentKHR>,
    wait_present2: Option<WaitForPresent2>,
    sleep_mode: Option<vk::PFN_vkSetLatencySleepModeNV>,
    reflex: reflex::Swapchains,
    anti_lag: anti_lag::AntiLag,
    guarded: guarded::Commands,
    watched: watch::Swapchains,
    enumerated: AtomicU64,
    acquired: AtomicU64,
    presented: AtomicU64,
}

impl State {
    fn lost(&self) -> bool {
        self.factory.as_ref().is_some_and(|f| f.health.lost())
    }

    /// Gives lower images back that are not presented.
    fn release_images(&self) -> Option<ReleaseImages> {
        self.release_khr.or(self.release_ext)
    }

    fn feed(&self) -> Option<&Feed> {
        Some(&self.factory.as_ref()?.feed)
    }

    fn idle_result(&self, status: Status) -> Status {
        self.observe(if status == Status::SUCCESS {
            self.displays.idle()
        } else {
            status
        })
    }

    fn observe(&self, result: Status) -> Status {
        if let Some(factory) = &self.factory {
            factory.health.observe(result);
        }
        result
    }

    pub(super) unsafe fn load(
        instance: &super::Instance,
        physical: vk::PhysicalDevice,
        created: &Created,
        barriers: &super::barrier::Commands,
        profiles: Option<Profiles>,
        mismatch: Option<super::surface::Mismatch>,
    ) -> Result<Self, Status> {
        let device = &created.device;
        let resolve = |name: &CStr| {
            // SAFETY: called with the resolver for this device.
            unsafe { (device.get_proc)(device.handle, name.as_ptr()) }
        };
        // SAFETY: each name fixes the type. Preserve a missing acquire2.
        unsafe {
            Ok(Self {
                displays: Default::default(),
                output: profiles
                    .as_ref()
                    .map(|p| p.startup.startup.output)
                    .unwrap_or_default(),
                mismatch,
                live: Registry::default(),
                origins: instance.origins.clone(),
                outputs: Default::default(),
                ids: Default::default(),
                factory: if created.queues.is_some()
                    && (instance.private_probe || instance.independent)
                {
                    Some(Factory::new(
                        &instance.lower,
                        physical,
                        created,
                        barriers.layouts.clone(),
                        instance.independent,
                        profiles,
                        instance.origins.gpu_enabled(),
                    )?)
                } else {
                    None
                },
                release_ext: mem::transmute::<Proc, Option<vk::PFN_vkReleaseSwapchainImagesEXT>>(
                    resolve(c"vkReleaseSwapchainImagesEXT"),
                ),
                release_khr: mem::transmute::<Proc, Option<vk::PFN_vkReleaseSwapchainImagesEXT>>(
                    resolve(c"vkReleaseSwapchainImagesKHR"),
                ),
                create: mem::transmute::<unsafe extern "system" fn(), vk::PFN_vkCreateSwapchainKHR>(
                    resolve(c"vkCreateSwapchainKHR").ok_or(FAILED)?,
                ),
                destroy: mem::transmute::<unsafe extern "system" fn(), vk::PFN_vkDestroySwapchainKHR>(
                    resolve(c"vkDestroySwapchainKHR").ok_or(FAILED)?,
                ),
                enumerate: mem::transmute::<
                    unsafe extern "system" fn(),
                    vk::PFN_vkGetSwapchainImagesKHR,
                >(resolve(c"vkGetSwapchainImagesKHR").ok_or(FAILED)?),
                acquire: mem::transmute::<unsafe extern "system" fn(), vk::PFN_vkAcquireNextImageKHR>(
                    resolve(c"vkAcquireNextImageKHR").ok_or(FAILED)?,
                ),
                acquire2: mem::transmute::<Proc, Option<vk::PFN_vkAcquireNextImage2KHR>>(resolve(
                    c"vkAcquireNextImage2KHR",
                )),
                lower: present::Lower {
                    present: mem::transmute::<unsafe extern "system" fn(), vk::PFN_vkQueuePresentKHR>(
                        resolve(c"vkQueuePresentKHR").ok_or(FAILED)?,
                    ),
                    submit: mem::transmute::<unsafe extern "system" fn(), vk::PFN_vkQueueSubmit>(
                        resolve(c"vkQueueSubmit").ok_or(FAILED)?,
                    ),
                },
                submit2: mem::transmute::<Proc, Option<vk::PFN_vkQueueSubmit2>>(
                    resolve(c"vkQueueSubmit2").or_else(|| resolve(c"vkQueueSubmit2KHR")),
                ),
                wait_semaphores: mem::transmute::<Proc, Option<vk::PFN_vkWaitSemaphores>>(
                    resolve(c"vkWaitSemaphores").or_else(|| resolve(c"vkWaitSemaphoresKHR")),
                ),
                wait_present: mem::transmute::<Proc, Option<vk::PFN_vkWaitForPresentKHR>>(resolve(
                    c"vkWaitForPresentKHR",
                )),
                wait_present2: mem::transmute::<Proc, Option<WaitForPresent2>>(resolve(
                    c"vkWaitForPresent2KHR",
                )),
                sleep_mode: mem::transmute::<Proc, Option<vk::PFN_vkSetLatencySleepModeNV>>(
                    resolve(c"vkSetLatencySleepModeNV"),
                ),
                reflex: reflex::Swapchains::default(),
                anti_lag: Default::default(),
                guarded: guarded::Commands::load(resolve),
                watched: Default::default(),
                enumerated: AtomicU64::new(0),
                acquired: AtomicU64::new(0),
                presented: AtomicU64::new(0),
            })
        }
    }

    fn device(&self, handle: vk::Device) -> wsi::Device<'_, Route> {
        wsi::Device {
            handle,
            live: &self.live,
        }
    }

    pub(super) fn shutdown(&self, idle: vk::PFN_vkQueueWaitIdle) {
        self.live.visit(|_, context| {
            context.with(|direct| {
                let _ = direct.join();
            });
        });
        if let Some(factory) = &self.factory {
            // SAFETY: invoked once by device destruction after all swapchains
            // and their submissions have retired, before the lower destroy.
            unsafe {
                factory.private.retire_tails();
                factory.feed.retire(idle);
            }
        }
    }

    pub(super) fn summary(&self) {
        log!(
            "framegen-vulkan: {} enumerated={} acquired={} presented={}",
            if self.factory.is_some() {
                "managed"
            } else {
                "native"
            },
            self.enumerated.load(Relaxed),
            self.acquired.load(Relaxed),
            self.presented.load(Relaxed)
        );
    }
}

fn idle_owner(device: &super::Device) -> Option<Idle<'_, Route>> {
    let state = device.swapchains.as_ref()?;
    Some(Idle {
        device: device.created.device.handle,
        application: &device.created.queues.as_ref()?.application,
        private: Some(&state.factory.as_ref()?.private),
        live: &state.live,
    })
}

unsafe extern "system" fn device_idle(handle: vk::Device) -> Status {
    // SAFETY: the application has synchronized all of its queues. Drain
    // outstanding lower calls before taking the private queue lock.
    contain(Status::ERROR_UNKNOWN, || unsafe {
        let Some(device) = DEVICES.get(dispatch_key(handle.as_raw())) else {
            return Status::ERROR_UNKNOWN;
        };
        let status = match idle_owner(&device) {
            Some(owner) => owner.device_idle(device.device_idle, |direct| direct.flush(true)),
            None => (device.device_idle)(handle),
        };
        device
            .swapchains
            .as_ref()
            .map_or(status, |state| state.idle_result(status))
    })
}

unsafe extern "system" fn queue_idle(queue: vk::Queue) -> Status {
    // SAFETY: the application holds host access to this queue. The device
    // dispatch key is also valid for queues without swapchain support.
    contain(Status::ERROR_UNKNOWN, || unsafe {
        let Some(device) = DEVICES.get(dispatch_key(queue.as_raw())) else {
            return Status::ERROR_UNKNOWN;
        };
        let status = match idle_owner(&device) {
            Some(owner) => owner.queue_idle(queue, device.queue_idle, |direct| direct.flush(false)),
            None => (device.queue_idle)(queue),
        };
        device
            .swapchains
            .as_ref()
            .map_or(status, |state| state.idle_result(status))
    })
}

/// Internal refusals use codes that only creation may return. Report them to
/// the application within the result set of the other commands.
fn defined(status: Status) -> Status {
    match status {
        Status::ERROR_INITIALIZATION_FAILED
        | Status::ERROR_EXTENSION_NOT_PRESENT
        | Status::ERROR_FEATURE_NOT_PRESENT
        | Status::ERROR_FORMAT_NOT_SUPPORTED => Status::ERROR_UNKNOWN,
        other => other,
    }
}

unsafe fn with_state(raw: u64, call: impl FnOnce(&State) -> Status) -> Status {
    // SAFETY: guaranteed by the caller.
    defined(unsafe { with_creation(raw, call) })
}

unsafe fn with_creation(raw: u64, call: impl FnOnce(&State) -> Status) -> Status {
    contain(FAILED, || {
        // SAFETY: a live device or queue from the loader.
        let Some(device) = DEVICES.get(unsafe { dispatch_key(raw) }) else {
            return FAILED;
        };
        let Some(state) = device.swapchains.as_ref() else {
            return FAILED;
        };
        state.observe(call(state))
    })
}

unsafe extern "system" fn destroy(
    device: vk::Device,
    swapchain: vk::SwapchainKHR,
    alloc: Alloc<'_>,
) {
    // SAFETY: the application owns retirement and has drained outstanding work.
    unsafe {
        let _ = with_state(device.as_raw(), |state| {
            if let Some(mismatch) = &state.mismatch {
                (state.destroy)(device, swapchain, alloc);
                if swapchain != vk::SwapchainKHR::null() {
                    mismatch.closed();
                }
                return Status::SUCCESS;
            }
            state.reflex.forget(swapchain);
            state.ids.forget(swapchain);
            state.watched.close(swapchain);
            let _transport = state.outputs.remove(swapchain);
            if let Some(removed) = state.live.remove(swapchain) {
                if let Removed::Managed { context, .. } = removed {
                    if let Err(error) = context.retire(state, swapchain) {
                        log!("framegen-vulkan: private retirement failed {error:?}");
                        return error;
                    }
                }
                if super::LAUNCHER.get().is_none() {
                    log!("framegen-vulkan: probe swapchain destroy");
                }
            }
            if let Some(owner) = state.displays.remove(swapchain) {
                (owner.wsi.destroy_swapchain_khr)(owner.handle(), swapchain, alloc);
            } else {
                (state.destroy)(device, swapchain, alloc);
            }
            Status::SUCCESS
        });
    }
}

unsafe extern "system" fn enumerate(
    device: vk::Device,
    handle: vk::SwapchainKHR,
    count: *mut u32,
    output: *mut vk::Image,
) -> Status {
    // SAFETY: the application provides the count and output array.
    unsafe {
        with_state(device.as_raw(), |state| {
            let result =
                state
                    .device(device)
                    .enumerate(handle, count, output, Some(state.enumerate));
            if result == Status::SUCCESS {
                state.enumerated.fetch_add(1, Relaxed);
            }
            result
        })
    }
}

fn record(count: &AtomicU64, status: Status) -> Status {
    if matches!(status, Status::SUCCESS | Status::SUBOPTIMAL_KHR) {
        count.fetch_add(1, Relaxed);
    }
    status
}

unsafe extern "system" fn acquire(
    device: vk::Device,
    handle: vk::SwapchainKHR,
    timeout: u64,
    semaphore: vk::Semaphore,
    fence: vk::Fence,
    index: *mut u32,
) -> Status {
    // SAFETY: the caller owns the signal targets and output slot.
    unsafe {
        with_state(device.as_raw(), |state| {
            if state.lost() {
                return Status::ERROR_DEVICE_LOST;
            }
            record(
                &state.acquired,
                state.device(device).acquire(
                    handle,
                    timeout,
                    semaphore,
                    fence,
                    index,
                    state.acquire,
                ),
            )
        })
    }
}

unsafe extern "system" fn acquire2(
    device: vk::Device,
    info: *const vk::AcquireNextImageInfoKHR<'_>,
    index: *mut u32,
) -> Status {
    // SAFETY: the caller retains the request and output for the call.
    unsafe {
        with_state(device.as_raw(), |state| {
            if state.lost() {
                return Status::ERROR_DEVICE_LOST;
            }
            record(
                &state.acquired,
                state.device(device).acquire2(info, index, state.acquire2),
            )
        })
    }
}

unsafe extern "system" fn queue_present(
    queue: vk::Queue,
    info: *const vk::PresentInfoKHR<'_>,
) -> Status {
    // SAFETY: the application holds queue access and owns the present arrays.
    unsafe {
        with_state(queue.as_raw(), |state| {
            if watch::wanted() {
                let call = || (state.lower.present)(queue, info);
                return record(&state.presented, state.watched.present(info, call));
            }
            record(
                &state.presented,
                present::dispatch(queue, info, &state.lower, &state.live, |context, call| {
                    if state.lost() {
                        return Status::ERROR_DEVICE_LOST;
                    }
                    // Also the value written to pResults.
                    defined(context.present(state, call))
                }),
            )
        })
    }
}

/// The batches of a submission. None for a call that only carries a fence.
///
/// # Safety
/// The array must be readable unless one of the two is zero.
unsafe fn readable<'a, T>(batches: *const T, count: u32) -> Option<&'a [T]> {
    // SAFETY: guaranteed by the caller.
    (count != 0 && !batches.is_null())
        .then(|| unsafe { std::slice::from_raw_parts(batches, count as usize) })
}

// An instance-level proc can be used on a device with no swapchain extension.
// Only resolve the forwarding entry point on that cold path.
unsafe fn submission(
    raw: u64,
    managed: impl FnOnce(&State) -> Status,
    native: impl FnOnce(&crate::loader::Device) -> Status,
) -> Status {
    contain(FAILED, || {
        // SAFETY: the caller passes a live queue or device.
        let Some(device) = DEVICES.get(unsafe { dispatch_key(raw) }) else {
            return FAILED;
        };
        match &device.swapchains {
            Some(state) => defined(state.observe(managed(state))),
            None => native(&device.created.device),
        }
    })
}

unsafe extern "system" fn submit(
    queue: vk::Queue,
    count: u32,
    submits: *const vk::SubmitInfo<'_>,
    fence: vk::Fence,
) -> Status {
    // SAFETY: the application holds queue access and owns the arrays.
    unsafe {
        submission(
            queue.as_raw(),
            |state| {
                let lower = state.lower.submit;
                let started = release::now();
                let status = match state.feed().zip(readable(submits, count)) {
                    Some((feed, all)) => feed.submit(lower, started, queue, all, fence),
                    None => lower(queue, count, submits, fence),
                };
                release::submitted(queue, release::now().since(started));
                status
            },
            |lower| {
                let proc = (lower.get_proc)(lower.handle, c"vkQueueSubmit".as_ptr());
                // The core and KHR names have the same signature.
                match mem::transmute::<Proc, Option<vk::PFN_vkQueueSubmit>>(proc) {
                    Some(call) => call(queue, count, submits, fence),
                    None => FAILED,
                }
            },
        )
    }
}

unsafe extern "system" fn submit2(
    queue: vk::Queue,
    count: u32,
    submits: *const vk::SubmitInfo2<'_>,
    fence: vk::Fence,
) -> Status {
    // SAFETY: the application holds queue access and owns the arrays.
    unsafe {
        submission(
            queue.as_raw(),
            |state| {
                let Some(lower) = state.submit2 else {
                    return FAILED;
                };
                let all = readable(submits, count);
                release::observe_submit(&GATE, queue, all.unwrap_or_default(), fence);
                let started = release::now();
                let status = match state.feed().zip(all) {
                    Some((feed, all)) => feed.submit2(lower, started, queue, all, fence),
                    None => lower(queue, count, submits, fence),
                };
                release::submitted(queue, release::now().since(started));
                status
            },
            |lower| {
                let proc = (lower.get_proc)(lower.handle, c"vkQueueSubmit2".as_ptr())
                    .or_else(|| (lower.get_proc)(lower.handle, c"vkQueueSubmit2KHR".as_ptr()));
                // The core and KHR names have the same signature.
                match mem::transmute::<Proc, Option<vk::PFN_vkQueueSubmit2>>(proc) {
                    Some(call) => call(queue, count, submits, fence),
                    None => FAILED,
                }
            },
        )
    }
}

unsafe extern "system" fn wait_semaphores(
    device: vk::Device,
    info: *const vk::SemaphoreWaitInfo<'_>,
    timeout: u64,
) -> Status {
    // SAFETY: the caller owns the wait arrays for the call.
    unsafe {
        submission(
            device.as_raw(),
            |state| {
                let Some(lower) = state.wait_semaphores else {
                    return FAILED;
                };
                let started = release::now();
                let status = lower(device, info, timeout);
                if status != Status::SUCCESS {
                    return status;
                }
                let info = &*info;
                // A wait for any value proves nothing about each of them.
                if info.semaphore_count == 0
                    || info.semaphore_count > 1 && info.flags.contains(vk::SemaphoreWaitFlags::ANY)
                {
                    return status;
                }
                let count = info.semaphore_count as usize;
                let waited = std::slice::from_raw_parts(info.p_semaphores, count)
                    .iter()
                    .copied()
                    .zip(
                        std::slice::from_raw_parts(info.p_values, count)
                            .iter()
                            .copied(),
                    );
                let limit = release::limit(started, timeout);
                if let Some(wake) = state.reflex.woke(waited.clone(), limit) {
                    state.origins.reflex_wake(wake);
                }
                if GATE.is_empty() {
                    return status;
                }
                match GATE.semaphores(waited, release::now(), limit) {
                    Some(release) => release.finish(limit, status),
                    None => status,
                }
            },
            |lower| {
                let proc = (lower.get_proc)(lower.handle, c"vkWaitSemaphores".as_ptr())
                    .or_else(|| (lower.get_proc)(lower.handle, c"vkWaitSemaphoresKHR".as_ptr()));
                // The core and KHR names have the same signature.
                match mem::transmute::<Proc, Option<vk::PFN_vkWaitSemaphores>>(proc) {
                    Some(call) => call(device, info, timeout),
                    None => FAILED,
                }
            },
        )
    }
}

fn hold_present(
    swapchain: vk::SwapchainKHR,
    id: u64,
    timeout: u64,
    started: Time,
    status: Status,
) -> Status {
    if !matches!(status, Status::SUCCESS | Status::SUBOPTIMAL_KHR) || GATE.is_empty() {
        return status;
    }
    let limit = release::limit(started, timeout);
    match GATE.present(swapchain, id, release::now(), limit) {
        Some(release) => release.finish(limit, status),
        None => status,
    }
}

unsafe extern "system" fn wait_present(
    device: vk::Device,
    swapchain: vk::SwapchainKHR,
    id: u64,
    timeout: u64,
) -> Status {
    // SAFETY: forwarded unchanged.
    unsafe {
        with_state(device.as_raw(), |state| {
            let Some(lower) = state.wait_present else {
                return FAILED;
            };
            let started = release::now();
            let status = match state.ids.wait(swapchain, id, timeout) {
                Answer::Layer(status) => status,
                Answer::Driver(left) => {
                    state.outputs.wait(swapchain, id, left).unwrap_or_else(|| {
                        match state.displays.get(swapchain) {
                            Some(d) => d
                                .wait
                                .map_or(FAILED, |wait| wait(d.handle(), swapchain, id, left)),
                            None => lower(device, swapchain, id, left),
                        }
                    })
                }
            };
            hold_present(swapchain, id, timeout, started, status)
        })
    }
}

unsafe extern "system" fn wait_present2(
    device: vk::Device,
    swapchain: vk::SwapchainKHR,
    info: *const PresentWait2,
) -> Status {
    // SAFETY: forwarded unchanged. The caller's info is live for the call.
    unsafe {
        with_state(device.as_raw(), |state| {
            let Some(lower) = state.wait_present2 else {
                return FAILED;
            };
            let started = release::now();
            let request = &*info;
            let id = request.present_id;
            let status = match state.ids.wait(swapchain, id, request.timeout) {
                Answer::Layer(status) => status,
                Answer::Driver(left) => {
                    state.outputs.wait(swapchain, id, left).unwrap_or_else(|| {
                        let remaining = PresentWait2 {
                            timeout: left,
                            ..*request
                        };
                        match state.displays.get(swapchain) {
                            Some(d) => d
                                .wait2
                                .map_or(FAILED, |wait| wait(d.handle(), swapchain, &remaining)),
                            None => lower(device, swapchain, &remaining),
                        }
                    })
                }
            };
            let info = request;
            hold_present(swapchain, info.present_id, info.timeout, started, status)
        })
    }
}

unsafe extern "system" fn sleep_mode(
    device: vk::Device,
    swapchain: vk::SwapchainKHR,
    info: *const vk::LatencySleepModeInfoNV<'_>,
) -> Status {
    // Null means the same, but NVIDIA's driver crashes on it.
    let off = vk::LatencySleepModeInfoNV::default();
    let info = if reflex::refused() { &off } else { info };
    // SAFETY: the caller's info is null or live for the call.
    unsafe {
        with_creation(device.as_raw(), |state| {
            // Null turns the mode off.
            let mode = info.as_ref().map_or((false, false, 0), |i| {
                let on = |flag| flag != vk::FALSE;
                (
                    on(i.low_latency_mode),
                    on(i.low_latency_boost),
                    i.minimum_interval_us,
                )
            });
            state.origins.reflex(mode);
            match (state.reflex.request(swapchain, info), state.sleep_mode) {
                (Some(status), _) => status,
                (None, Some(lower)) => lower(device, swapchain, info.as_ref().unwrap_or(&off)),
                (None, None) => FAILED,
            }
        })
    }
}

macro_rules! release {
    ($name:ident) => {
        unsafe extern "system" fn $name(
            device: vk::Device,
            info: *const vk::ReleaseSwapchainImagesInfoEXT<'_>,
        ) -> Status {
            // SAFETY: both spellings share the same input structure.
            unsafe {
                with_state(device.as_raw(), |state| {
                    state.device(device).release(info, state.$name)
                })
            }
        }
    };
}
release!(release_ext);
release!(release_khr);
