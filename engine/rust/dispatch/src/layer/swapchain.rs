// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Per-device WSI forwarding and opt-in private copy probe.
mod direct;
use super::{dispatch_key, Alloc, Proc, DEVICES, FAILED};
use crate::{
    contain,
    device::Created,
    present,
    private::Idle,
    registry::{Entry, Registry, Removed},
    wsi,
};
use ash::vk::{self, Handle, Result as Status};
pub(super) use direct::Profiles;
use direct::{Factory, Route};
use std::{
    ffi::CStr,
    io::Write,
    mem,
    sync::atomic::{AtomicU64, Ordering::Relaxed},
    sync::Arc,
};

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
        _ => lower,
    }
}

pub(super) struct State {
    live: Registry<Route>,
    origins: super::surface::Origins,
    factory: Option<Arc<Factory>>,
    release_ext: Option<vk::PFN_vkReleaseSwapchainImagesEXT>,
    release_khr: Option<vk::PFN_vkReleaseSwapchainImagesEXT>,
    create: vk::PFN_vkCreateSwapchainKHR,
    destroy: vk::PFN_vkDestroySwapchainKHR,
    enumerate: vk::PFN_vkGetSwapchainImagesKHR,
    acquire: vk::PFN_vkAcquireNextImageKHR,
    acquire2: Option<vk::PFN_vkAcquireNextImage2KHR>,
    lower: present::Lower,
    enumerated: AtomicU64,
    acquired: AtomicU64,
    presented: AtomicU64,
}

impl State {
    fn lost(&self) -> bool {
        self.factory.as_ref().is_some_and(|f| f.health.lost())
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

    pub(super) fn shutdown(&self) {
        self.live.visit(|_, context| {
            context.with(|direct| {
                let _ = direct.join();
            });
        });
        if let Some(factory) = &self.factory {
            // SAFETY: invoked once by device destruction after all swapchains
            // and their submissions have retired, before the lower destroy.
            unsafe { factory.private.retire_tails() };
        }
    }

    pub(super) fn summary(&self) {
        let _ = writeln!(
            std::io::stderr(),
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
    contain(FAILED, || unsafe {
        let Some(device) = DEVICES.get(dispatch_key(handle.as_raw())) else {
            return FAILED;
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
    contain(FAILED, || unsafe {
        let Some(device) = DEVICES.get(dispatch_key(queue.as_raw())) else {
            return FAILED;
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

unsafe fn with_state(raw: u64, call: impl FnOnce(&State) -> Status) -> Status {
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
        with_state(device.as_raw(), |state| {
            // vkCreateSwapchainKHR retires the old chain even on failure.
            // Drain before crossing that boundary, outside the map lock.
            let old = (*info).old_swapchain;
            if old != vk::SwapchainKHR::null() {
                if let Some(Entry::Managed(context)) = state.live.find(old) {
                    if let Err(error) = context.with(Route::supersede).unwrap_or(Err(FAILED)) {
                        return creation_error(error);
                    }
                    let _ = writeln!(std::io::stderr(), "framegen-vulkan: old swapchain drained");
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
                .map(|factory| {
                    factory
                        .prepare(state, app)
                        .map(|modes| (factory.for_surface(state, app), modes))
                })
                .transpose();
            let prepared = match prepared {
                Err(error @ Status::ERROR_FEATURE_NOT_PRESENT)
                    if super::ADAPTER.get().is_some() =>
                {
                    let _ = writeln!(std::io::stderr(), "framegen-vulkan: Rust native swapchain ({error:?}) format={:?} usage={:?} flags={:?} images={}", app.image_format, app.image_usage, app.flags, app.min_image_count);
                    Ok(None)
                }
                other => other,
            };
            let mut adjusted;
            let lower = match &prepared {
                Ok(Some((factory, _))) => {
                    adjusted = *app;
                    if let Some(families) = &factory.sharing {
                        adjusted = adjusted
                            .image_sharing_mode(vk::SharingMode::CONCURRENT)
                            .queue_family_indices(families);
                    }
                    if !app.image_usage.contains(vk::ImageUsageFlags::TRANSFER_DST) {
                        adjusted.image_usage |= vk::ImageUsageFlags::TRANSFER_DST;
                        let _ = writeln!(
                            std::io::stderr(),
                            "framegen-vulkan: added lower transfer destination"
                        );
                    }
                    std::ptr::from_ref(&adjusted)
                }
                Err(error) if old == vk::SwapchainKHR::null() => return creation_error(*error),
                // A rejected replacement still retires the driver's old
                // swapchain. Use the unmodified request and roll back below.
                _ => info,
            };
            let result = (state.create)(device, lower, alloc, output);
            if result != Status::SUCCESS {
                return result;
            }
            let handle = output.read();
            if handle == vk::SwapchainKHR::null() {
                return FAILED;
            }
            let published = contain(Err(FAILED), || match prepared? {
                Some((factory, modes)) => factory.publish(state, handle, app, modes),
                None => state
                    .live
                    .publish(handle, None)
                    .map_err(|_| Status::ERROR_OUT_OF_HOST_MEMORY),
            });
            if let Err(error) = published {
                (state.destroy)(device, handle, alloc);
                output.write(vk::SwapchainKHR::null());
                return creation_error(error);
            }
            if super::ADAPTER.get().is_none() {
                let _ = writeln!(std::io::stderr(), "framegen-vulkan: probe swapchain create");
            }
            result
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
            if let Some(removed) = state.live.remove(swapchain) {
                if let Removed::Managed { context, .. } = removed {
                    if let Err(error) = context.retire(state, swapchain) {
                        let _ = writeln!(
                            std::io::stderr(),
                            "framegen-vulkan: private retirement failed {error:?}"
                        );
                        return error;
                    }
                }
                if super::ADAPTER.get().is_none() {
                    let _ = writeln!(
                        std::io::stderr(),
                        "framegen-vulkan: probe swapchain destroy"
                    );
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
            record(
                &state.presented,
                present::dispatch(queue, info, &state.lower, &state.live, |context, call| {
                    if state.lost() {
                        return Status::ERROR_DEVICE_LOST;
                    }
                    context.present(state, call)
                }),
            )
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
