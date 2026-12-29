// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Per-device WSI forwarding and opt-in private copy probe.
mod anti_lag;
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
pub(super) use direct::{gamescope, Profiles};
use direct::{Allow, Factory, Route};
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
    ) -> Result<Self, Status> {
        let device = &created.device;
        let resolve = |name: &CStr| {
            // SAFETY: called with the resolver for this device.
            unsafe { (device.get_proc)(device.handle, name.as_ptr()) }
        };
        // SAFETY: each name fixes the type. Preserve a missing acquire2.
        unsafe {
            Ok(Self {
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
            .map_or(status, |state| state.observe(status))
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
            .map_or(status, |state| state.observe(status))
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

// Keep internal capability and provider errors within vkCreateSwapchainKHR's
// result set. Forward errors from the actual lower create unchanged.
fn creation_error(error: Status) -> Status {
    match error {
        Status::ERROR_OUT_OF_HOST_MEMORY
        | Status::ERROR_OUT_OF_DEVICE_MEMORY
        | Status::ERROR_DEVICE_LOST
        | Status::ERROR_SURFACE_LOST_KHR
        | Status::ERROR_NATIVE_WINDOW_IN_USE_KHR
        | Status::ERROR_COMPRESSION_EXHAUSTED_EXT
        | Status::ERROR_UNKNOWN
        | Status::ERROR_VALIDATION_FAILED_EXT => error,
        _ => FAILED,
    }
}

/// One try at the lower swapchain. A rejected route is not tried again.
struct Attempt {
    allow: Allow,
    timed: bool,
    /// Images for drawing directly, on top of the application's count.
    first: bool,
    /// Otherwise the application gets the driver's own swapchain.
    managed: bool,
    old: vk::SwapchainKHR,
}

impl Attempt {
    /// Dropping the compression request must also move copies back to compute.
    fn retry_compute_copy(&mut self, error: Status) -> bool {
        if self.allow.separate_copy
            && matches!(
                error,
                Status::ERROR_INITIALIZATION_FAILED
                    | Status::ERROR_FEATURE_NOT_PRESENT
                    | Status::ERROR_FORMAT_NOT_SUPPORTED
                    | Status::ERROR_COMPRESSION_EXHAUSTED_EXT
                    | Status::ERROR_OUT_OF_DEVICE_MEMORY
            )
        {
            self.old = vk::SwapchainKHR::null();
            self.allow.separate_copy = false;
            return true;
        }
        false
    }

    fn request<'a>(
        &self,
        state: &State,
        app: &vk::SwapchainCreateInfoKHR<'a>,
        factory: Option<&'a Factory>,
    ) -> vk::SwapchainCreateInfoKHR<'a> {
        let direct = factory.and_then(Factory::transport);
        let mut lower = *app;
        // The old swapchain must belong to the same Vulkan surface.
        lower.old_swapchain = if state.outputs.contains(self.old) == direct.is_some() {
            self.old
        } else {
            vk::SwapchainKHR::null()
        };
        let Some(factory) = factory else {
            return lower;
        };
        if let Some(transport) = direct {
            // Nothing is ever presented here, so keep its images small.
            lower.surface = transport.shadow();
            lower.image_extent = vk::Extent2D {
                width: 1,
                height: 1,
            };
        } else if let Some(families) = factory.split() {
            lower = lower
                .image_sharing_mode(vk::SharingMode::CONCURRENT)
                .queue_family_indices(families);
        }
        if !app.image_usage.contains(vk::ImageUsageFlags::TRANSFER_DST) {
            lower.image_usage |= vk::ImageUsageFlags::TRANSFER_DST;
            log!("framegen-vulkan: added lower transfer destination");
        }
        lower
    }

    /// Whether a smaller one remains after the driver's swapchain was created
    /// and ours could not be set up on it. `first` and `managed` tell what the
    /// failed one had. A game without generated frames is better than none.
    fn smaller(&mut self, error: Status, first: bool, managed: bool) -> bool {
        self.old = vk::SwapchainKHR::null();
        if matches!(
            error,
            Status::ERROR_DEVICE_LOST | Status::ERROR_SURFACE_LOST_KHR
        ) {
            return false;
        }
        if first {
            self.first = false;
            log!("framegen-vulkan: direct drawing unavailable ({error:?}), copying instead");
            return true;
        }
        if managed && crate::transport::allocation_error(error) {
            self.managed = false;
            log!("framegen-vulkan: no memory for generated frames ({error:?}), native swapchain");
            return true;
        }
        false
    }

    /// Whether another route remains after this one failed.
    fn next(&mut self, error: Status, direct: bool, unadvertised: bool) -> bool {
        // The failed call has already retired the old swapchain.
        self.old = vk::SwapchainKHR::null();
        if direct && error != Status::ERROR_DEVICE_LOST {
            self.allow.direct = false;
            log!(
                "framegen-vulkan: DMA-BUF output failed ({error:?}), retrying Vulkan presentation"
            );
            return true;
        }
        let rejected = matches!(
            error,
            Status::ERROR_INITIALIZATION_FAILED
                | Status::ERROR_FORMAT_NOT_SUPPORTED
                | Status::ERROR_FEATURE_NOT_PRESENT
        );
        if unadvertised && self.allow.compute && rejected {
            self.allow.compute = false;
            log!("framegen-vulkan: NVIDIA compute swapchain rejected ({error:?}), trying other output");
            return true;
        }
        false
    }
}

unsafe extern "system" fn create(
    device: vk::Device,
    info: *const vk::SwapchainCreateInfoKHR<'_>,
    alloc: Alloc<'_>,
    output: *mut vk::SwapchainKHR,
) -> Status {
    if output.is_null() || info.is_null() {
        return FAILED;
    }
    // SAFETY: lower call uses the original device, allocator and output slot.
    unsafe {
        with_creation(device.as_raw(), |state| {
            // vkCreateSwapchainKHR retires the old chain even on failure.
            // Drain before crossing that boundary, outside the map lock.
            let old = (*info).old_swapchain;
            if old != vk::SwapchainKHR::null() {
                if let Some(Entry::Managed(context)) = state.live.find(old) {
                    if let Err(error) = context.with(Route::supersede).unwrap_or(Err(FAILED)) {
                        return creation_error(error);
                    }
                    log!("framegen-vulkan: old swapchain drained");
                }
            }
            // A worker may have reported loss while draining the old chain.
            if state.lost() {
                return Status::ERROR_DEVICE_LOST;
            }
            let app = &*info;
            let prepared = state
                .factory
                .as_ref()
                .map(|factory| factory.prepare(state, app).map(|modes| (factory, modes)))
                .transpose();
            let prepared = match prepared {
                Err(error @ Status::ERROR_FEATURE_NOT_PRESENT)
                    if super::LAUNCHER.get().is_some() =>
                {
                    log!("framegen-vulkan: Rust native swapchain ({error:?}) format={:?} usage={:?} flags={:?} images={}", app.image_format, app.image_usage, app.flags, app.min_image_count);
                    Ok(None)
                }
                other => other,
            };
            if let Err(error) = &prepared {
                if old == vk::SwapchainKHR::null() {
                    return creation_error(*error);
                }
            }
            let mut attempt = Attempt {
                allow: Allow::new(),
                timed: true,
                first: true,
                managed: true,
                old,
            };
            let binding = state.origins.binding(app.surface);
            loop {
                let factory = match &prepared {
                    Ok(Some((factory, _))) if attempt.managed => {
                        match factory.for_surface(state, app, attempt.allow) {
                            Ok(factory) => factory,
                            Err(error) => return creation_error(error),
                        }
                    }
                    _ => None,
                };
                let direct = factory.as_ref().is_some_and(|f| f.transport().is_some());
                let unadvertised = factory.as_ref().is_some_and(|f| f.unadvertised);
                // The driver must find the surface free. Leave an unclaimed
                // one open until it accepts the swapchain.
                if let Some(binding) = binding.as_ref().filter(|b| !direct && !b.unclaimed()) {
                    if let Err(error) = binding.release() {
                        return creation_error(error);
                    }
                }
                let first = match (&prepared, &factory) {
                    (Ok(Some((_, modes))), Some(factory)) if attempt.first => {
                        factory.first_request(state, app, modes)
                    }
                    _ => None,
                };
                let mut adjusted = attempt.request(state, app, factory.as_deref());
                let stock = (adjusted.min_image_count, adjusted.image_usage);
                if let Some(ahead) = first {
                    adjusted.min_image_count = ahead.count;
                    adjusted.image_usage = ahead.usage;
                }
                let stage = factory
                    .as_ref()
                    .filter(|_| attempt.timed)
                    .and_then(|f| f.timed_stage(app.surface));
                if stage.is_some() {
                    adjusted.flags |= vk::SwapchainCreateFlagsKHR::from_raw(direct::PRESENT_TIMING);
                }
                // Both feature nodes were enabled on the private device request.
                let mut cc = vk::ImageCompressionControlEXT::default()
                    .flags(vk::ImageCompressionFlagsEXT::DISABLED);
                let uncompressed = factory.as_ref().is_some_and(|f| f.uncompressed());
                if uncompressed {
                    adjusted = adjusted.push_next(&mut cc);
                    log!("framegen-vulkan: requested uncompressed lower swapchain");
                }
                let result = (state.create)(device, &adjusted, alloc, output);
                if result != Status::SUCCESS {
                    if uncompressed && attempt.retry_compute_copy(result) {
                        log!("framegen-vulkan: uncompressed swapchain rejected ({result:?}), retrying with compute copies");
                        continue;
                    }
                    if first.is_some_and(|ahead| (ahead.count, ahead.usage) != stock)
                        && matches!(
                            result,
                            Status::ERROR_INITIALIZATION_FAILED
                                | Status::ERROR_FORMAT_NOT_SUPPORTED
                                | Status::ERROR_FEATURE_NOT_PRESENT
                                | Status::ERROR_OUT_OF_DEVICE_MEMORY
                        )
                    {
                        // Only the failed call may name the old swapchain.
                        // Restore the ordinary request before dropping a route.
                        attempt.first = false;
                        attempt.old = vk::SwapchainKHR::null();
                        log!(
                            "framegen-vulkan: first direct request rejected ({result:?}), retrying ordinary worker"
                        );
                        continue;
                    }
                    if stage.is_some() && result == Status::ERROR_INITIALIZATION_FAILED {
                        attempt.timed = false;
                        attempt.old = vk::SwapchainKHR::null();
                        continue;
                    }
                    let fresh = old == vk::SwapchainKHR::null()
                        && binding.as_ref().is_some_and(|b| b.unclaimed());
                    if attempt.next(result, direct, unadvertised && fresh) {
                        continue;
                    }
                    return result;
                }
                let handle = output.read();
                if handle == vk::SwapchainKHR::null() {
                    return FAILED;
                }
                let published = contain(Err(FAILED), || match (&prepared, &factory) {
                    (Err(error), _) => Err(*error),
                    (Ok(Some((_, modes))), Some(factory)) => {
                        factory.publish(state, handle, app, modes.clone(), stage, first)
                    }
                    _ => state
                        .live
                        .publish(handle, None)
                        .map_err(|_| Status::ERROR_OUT_OF_HOST_MEMORY),
                });
                let Err(error) = published else {
                    if let Some(binding) = binding.as_ref().filter(|_| !direct) {
                        let _ = binding.release();
                    }
                    if watch::wanted() {
                        let trace = state.origins.trace(app.surface);
                        state.watched.open(handle, app.present_mode, trace);
                    }
                    break;
                };
                (state.destroy)(device, handle, alloc);
                output.write(vk::SwapchainKHR::null());
                let launcher = super::LAUNCHER.get().is_some();
                let managed = launcher && factory.is_some();
                if !attempt.next(error, direct, false)
                    && !attempt.smaller(error, first.is_some(), managed)
                {
                    return creation_error(error);
                }
            }
            if super::LAUNCHER.get().is_none() {
                log!("framegen-vulkan: probe swapchain create");
            }
            Status::SUCCESS
        })
    }
}

unsafe extern "system" fn destroy(
    device: vk::Device,
    swapchain: vk::SwapchainKHR,
    alloc: Alloc<'_>,
) {
    // SAFETY: the application owns retirement and has drained outstanding work.
    unsafe {
        let _ = with_state(device.as_raw(), |state| {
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
            (state.destroy)(device, swapchain, alloc);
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
                state.reflex.woke(waited.clone(), limit);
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
                Answer::Driver(left) => state
                    .outputs
                    .wait(swapchain, id, left)
                    .unwrap_or_else(|| lower(device, swapchain, id, left)),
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
                        lower(device, swapchain, &remaining)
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

#[cfg(test)]
#[test]
fn a_swapchain_that_does_not_fit_gets_smaller_until_it_is_native() {
    use Status as S;
    let start = || Attempt {
        allow: Allow::new(),
        timed: true,
        first: true,
        managed: true,
        old: vk::SwapchainKHR::from_raw(7),
    };
    for error in [S::ERROR_OUT_OF_DEVICE_MEMORY, S::ERROR_OUT_OF_HOST_MEMORY] {
        let mut attempt = start();
        assert!(attempt.smaller(error, true, true));
        // Creating the failed one has retired the old one.
        assert!(!attempt.first && attempt.managed && attempt.old == vk::SwapchainKHR::null());
        assert!(attempt.smaller(error, false, true) && !attempt.managed);
        assert!(!attempt.smaller(error, false, false));
    }
    // Only direct drawing was missing something.
    let mut attempt = start();
    assert!(attempt.smaller(S::ERROR_FEATURE_NOT_PRESENT, true, true));
    assert!(!attempt.smaller(S::ERROR_FEATURE_NOT_PRESENT, false, true));
    for error in [S::ERROR_DEVICE_LOST, S::ERROR_SURFACE_LOST_KHR] {
        assert!(!start().smaller(error, true, true));
        assert!(!start().retry_compute_copy(error));
    }
    let mut attempt = start();
    assert!(attempt.retry_compute_copy(S::ERROR_COMPRESSION_EXHAUSTED_EXT));
    assert!(!attempt.allow.separate_copy && attempt.old == vk::SwapchainKHR::null());
    assert!(attempt.first && attempt.managed);
    assert!(!attempt.retry_compute_copy(S::ERROR_INITIALIZATION_FAILED));
}
