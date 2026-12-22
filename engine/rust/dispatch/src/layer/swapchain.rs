// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Native WSI forwarding. This probe publishes no managed swapchains.
use super::{dispatch_key, Alloc, Proc, DEVICES, FAILED};
use crate::{acquire::Deferred, contain, loader, present, registry::Registry, wsi};
use ash::vk::{self, Handle, Result as Status};
use std::{
    convert::Infallible,
    ffi::CStr,
    io::Write,
    mem,
    sync::atomic::{AtomicU64, Ordering::Relaxed},
};

// A native-only registry cannot construct a managed entry.
impl Deferred for Infallible {
    fn retained(&self) -> bool {
        match *self {}
    }
    fn pending(&self) -> bool {
        match *self {}
    }
    fn overlap(&self) -> bool {
        match *self {}
    }
    fn complete(&mut self, _: u64, _: bool) -> Status {
        match *self {}
    }
    fn poll_spare(&mut self, _: impl FnOnce() -> Status) -> Status {
        match *self {}
    }
    fn wait_overlap(&mut self, _: u64, _: impl FnMut() -> Status) -> Status {
        match *self {}
    }
}
impl wsi::Application for Infallible {
    fn retired(&self) -> bool {
        match *self {}
    }
    fn release_in_ns(&mut self) -> Option<u64> {
        match *self {}
    }
    fn released(&mut self, _: u64, _: bool) {
        match *self {}
    }
    fn observe_internal_acquire(&mut self) {
        match *self {}
    }
}

pub(super) fn wrap(name: &[u8], lower: Proc) -> Proc {
    lower?;
    match name {
        b"vkCreateSwapchainKHR" => proc_address!(create, vk::PFN_vkCreateSwapchainKHR),
        b"vkDestroySwapchainKHR" => proc_address!(destroy, vk::PFN_vkDestroySwapchainKHR),
        b"vkGetSwapchainImagesKHR" => proc_address!(enumerate, vk::PFN_vkGetSwapchainImagesKHR),
        b"vkAcquireNextImageKHR" => proc_address!(acquire, vk::PFN_vkAcquireNextImageKHR),
        b"vkAcquireNextImage2KHR" => proc_address!(acquire2, vk::PFN_vkAcquireNextImage2KHR),
        b"vkQueuePresentKHR" => proc_address!(queue_present, vk::PFN_vkQueuePresentKHR),
        _ => lower,
    }
}

pub(super) struct State {
    live: Registry<Infallible>,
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
    pub(super) unsafe fn load(device: &loader::Device) -> Result<Self, Status> {
        let resolve = |name: &CStr| {
            // SAFETY: called with the resolver for this device.
            unsafe { (device.get_proc)(device.handle, name.as_ptr()) }
        };
        // SAFETY: each name fixes the type. Preserve a missing acquire2.
        unsafe {
            Ok(Self {
                live: Registry::default(),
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

    fn device(&self, handle: vk::Device) -> wsi::Device<'_, Infallible> {
        wsi::Device {
            handle,
            live: &self.live,
        }
    }

    pub(super) fn summary(&self) {
        let _ = writeln!(
            std::io::stderr(),
            "framegen-vulkan: native enumerated={} acquired={} presented={}",
            self.enumerated.load(Relaxed),
            self.acquired.load(Relaxed),
            self.presented.load(Relaxed)
        );
    }
}

unsafe fn with_state(raw: u64, call: impl FnOnce(&State) -> Status) -> Status {
    contain(FAILED, || {
        // SAFETY: a live device or queue from the loader.
        let Some(device) = DEVICES.get(unsafe { dispatch_key(raw) }) else {
            return FAILED;
        };
        device.swapchains.as_ref().map_or(FAILED, call)
    })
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
            let result = (state.create)(device, info, alloc, output);
            if result != Status::SUCCESS {
                return result;
            }
            let handle = output.read();
            if handle == vk::SwapchainKHR::null() {
                return FAILED;
            }
            if state.live.publish(handle, None).is_err() {
                (state.destroy)(device, handle, alloc);
                output.write(vk::SwapchainKHR::null());
                return Status::ERROR_OUT_OF_HOST_MEMORY;
            }
            let _ = writeln!(std::io::stderr(), "framegen-vulkan: probe swapchain create");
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
            if state.live.remove(swapchain).is_some() {
                let _ = writeln!(
                    std::io::stderr(),
                    "framegen-vulkan: probe swapchain destroy"
                );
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
                present::dispatch(
                    queue,
                    info,
                    &state.lower,
                    &state.live,
                    |never, _| match *never {},
                ),
            )
        })
    }
}
