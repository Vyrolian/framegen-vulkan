// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Single-threaded private swapchain diagnostic. One copy in flight, with a
//! separate presentation fence and binary wait per lower image.
mod readback;
use super::{State, FAILED};
use crate::{
    acquire::Deferred,
    copy,
    device::Created,
    images::Lane,
    layout::{Layouts, Registration},
    loader, present,
    private::{Private, Timeline},
    registry::Registry,
    transport::{Commands, CopyTarget, Pool},
    wsi,
};
use ash::vk::{self, Handle, Result as Status};
use std::{
    io::Write,
    mem, ptr, slice,
    sync::{Arc, Mutex},
};

type Result<T> = std::result::Result<T, Status>;
const UNSUPPORTED: Status = Status::ERROR_FEATURE_NOT_PRESENT;
const TIMEOUT: u64 = 2_000_000_000;

#[derive(Clone, Copy, PartialEq)]
enum Interrupt {
    Acquired,
    Copied,
}

pub(super) struct Factory {
    interrupt: Mutex<Option<Interrupt>>,
    device: ash::Device,
    memory: vk::PhysicalDeviceMemoryProperties,
    queue: vk::Queue,
    family: u32,
    set_data: loader::SetDeviceData,
    private: Arc<Private>,
    layouts: Arc<Layouts>,
}

impl Factory {
    pub(super) unsafe fn new(
        instance: &loader::Instance,
        physical: vk::PhysicalDevice,
        created: &Created,
        layouts: Arc<Layouts>,
    ) -> Result<Arc<Self>> {
        let queues = created.queues.as_ref().ok_or(UNSUPPORTED)?;
        let graphics = queues.graphics.ok_or(UNSUPPORTED)?;
        if !created.maintenance
            || !created.timeline
            || queues.application.len() != 1
            || graphics.location.family != queues.work.location.family
        {
            return Err(UNSUPPORTED);
        }
        let lower = &created.device;
        // SAFETY: use the parent and device's downstream dispatch exclusively.
        unsafe {
            let raw = (instance.get_proc)(
                instance.handle,
                c"vkGetPhysicalDeviceMemoryProperties".as_ptr(),
            )
            .ok_or(FAILED)?;
            let query = mem::transmute::<
                unsafe extern "system" fn(),
                vk::PFN_vkGetPhysicalDeviceMemoryProperties,
            >(raw);
            let mut memory = vk::PhysicalDeviceMemoryProperties::default();
            query(physical, &mut memory);
            let device = ash::Device::load_with(
                |name| {
                    (lower.get_proc)(lower.handle, name.as_ptr())
                        .map_or(ptr::null(), |f| f as *const _)
                },
                lower.handle,
            );
            // Queued acquisition only. No optional device tail to retire.
            let private = Arc::new(Private::create(
                lower.handle,
                graphics.handle,
                None,
                None,
                false,
            ));
            let interrupt = match std::env::var("FGVK_RUST_PROBE_FAULT").as_deref() {
                Ok("acquired") => Some(Interrupt::Acquired),
                Ok("copied") => Some(Interrupt::Copied),
                _ => None,
            };
            Ok(Arc::new(Self {
                interrupt: Mutex::new(interrupt),
                device,
                memory,
                queue: queues.work.handle,
                family: graphics.location.family,
                set_data: lower.set_data,
                private,
                layouts,
            }))
        }
    }

    pub(super) fn publish(
        self: &Arc<Self>,
        state: &State,
        handle: vk::SwapchainKHR,
        app: &vk::SwapchainCreateInfoKHR<'_>,
    ) -> Result<()> {
        if !matches!(
            app.image_format,
            vk::Format::B8G8R8A8_UNORM | vk::Format::R8G8B8A8_UNORM
        ) || app.image_color_space != vk::ColorSpaceKHR::SRGB_NONLINEAR
            || app.image_array_layers != 1
            || !app.flags.is_empty()
            || app.image_sharing_mode != vk::SharingMode::EXCLUSIVE
            || !app.image_usage.contains(vk::ImageUsageFlags::TRANSFER_DST)
            || !(app.image_usage
                & !(vk::ImageUsageFlags::TRANSFER_DST | vk::ImageUsageFlags::TRANSFER_SRC))
                .is_empty()
            || !app.p_next.is_null()
            || app.old_swapchain != vk::SwapchainKHR::null()
            || !(2..=8).contains(&app.min_image_count)
        {
            return Err(UNSUPPORTED);
        }
        if state.release_ext.is_none() {
            return Err(UNSUPPORTED);
        }
        let f = self.device.fp_v1_0();
        let commands = Commands {
            timeline: Timeline {
                create: f.create_semaphore,
                destroy: f.destroy_semaphore,
            },
            submit: f.queue_submit,
            counter: None,
            import: None,
        };
        // SAFETY: feature enablement and same-family private queue checked at setup.
        let pool =
            unsafe { Pool::create(app.min_image_count, self.private.clone(), None, commands)? };
        let mut resources = Storage::default();
        let setup = resources.allocate(self, state, handle, app).and_then(|()| {
            let registration = self.layouts.track(&resources.sources)?;
            let images = wsi::Images::new(&pool, resources.sources.clone().into_boxed_slice())?;
            Ok((registration, images))
        });
        let (registration, images) = match setup {
            Ok(data) => data,
            Err(error) => {
                // SAFETY: no submission can reference unpublished resources.
                unsafe { resources.free(&self.device, pool) };
                return Err(error);
            }
        };
        let direct = Direct {
            owner: self.clone(),
            pool,
            resources,
            registration,
            outstanding: None,
            interrupt: self.interrupt.lock().unwrap().take(),
            extent: app.image_extent,
            copies: 0,
            completed: 0,
            failure: None,
        };
        publish(&state.live, handle, direct, images)
    }
}

fn publish(
    live: &Registry<Direct>,
    handle: vk::SwapchainKHR,
    direct: Direct,
    images: Arc<wsi::Images>,
) -> Result<()> {
    if let Err(unpublished) = live.publish_internal(handle, direct, &images) {
        drop(images);
        drop(unpublished.registration);
        // SAFETY: no command can reference an unpublished allocation.
        unsafe {
            unpublished
                .resources
                .free(&unpublished.owner.device, unpublished.pool)
        };
        return Err(Status::ERROR_OUT_OF_HOST_MEMORY);
    }
    Ok(())
}

#[derive(Default)]
struct Destination {
    image: vk::Image,
    copied: vk::Semaphore,
    presented: vk::Fence,
    pending: bool,
}

#[derive(Default)]
struct Storage {
    sources: Vec<vk::Image>,
    allocations: Vec<vk::DeviceMemory>,
    targets: Vec<Destination>,
    commands: vk::CommandPool,
    command: vk::CommandBuffer,
    acquired: vk::Semaphore,
    copy: vk::Fence,
    ready: vk::Fence,
    readback: Option<readback::Readback>,
}

impl Storage {
    fn allocate(
        &mut self,
        factory: &Factory,
        state: &State,
        handle: vk::SwapchainKHR,
        app: &vk::SwapchainCreateInfoKHR<'_>,
    ) -> Result<()> {
        let device = &factory.device;
        let desc = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(app.image_format)
            .extent(vk::Extent3D {
                width: app.image_extent.width,
                height: app.image_extent.height,
                depth: 1,
            })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::OPTIMAL)
            .usage(app.image_usage | vk::ImageUsageFlags::TRANSFER_SRC);
        if app.image_usage.contains(vk::ImageUsageFlags::TRANSFER_SRC) {
            self.readback
                .get_or_insert_default()
                .allocate(factory, app)?;
        }
        let binary = vk::SemaphoreCreateInfo::default();
        // SAFETY: every successful allocation is retained immediately, including
        // partial targets. On error the factory calls free before rollback.
        unsafe {
            let mut count = 0;
            (state.enumerate)(device.handle(), handle, &mut count, ptr::null_mut()).result()?;
            if count < app.min_image_count || count > 64 {
                return Err(UNSUPPORTED);
            }
            let mut lower = vec![vk::Image::null(); count as usize];
            (state.enumerate)(device.handle(), handle, &mut count, lower.as_mut_ptr()).result()?;
            if lower.len() != count as usize || lower.contains(&vk::Image::null()) {
                return Err(FAILED);
            }
            for image in lower {
                self.targets.push(Destination {
                    image,
                    ..Default::default()
                });
                let target = self.targets.last_mut().unwrap();
                target.copied = device.create_semaphore(&binary, None)?;
                target.presented = device.create_fence(&vk::FenceCreateInfo::default(), None)?;
            }
            for _ in 0..app.min_image_count {
                let image = device.create_image(&desc, None)?;
                self.sources.push(image);
                let req = device.get_image_memory_requirements(image);
                let index = (0..factory.memory.memory_type_count)
                    .find(|&i| {
                        req.memory_type_bits & (1 << i) != 0
                            && factory.memory.memory_types[i as usize]
                                .property_flags
                                .contains(vk::MemoryPropertyFlags::DEVICE_LOCAL)
                    })
                    .ok_or(UNSUPPORTED)?;
                let alloc = vk::MemoryAllocateInfo::default()
                    .allocation_size(req.size)
                    .memory_type_index(index);
                let memory = device.allocate_memory(&alloc, None)?;
                self.allocations.push(memory);
                device.bind_image_memory(image, memory, 0)?;
            }
            self.commands = device.create_command_pool(
                &vk::CommandPoolCreateInfo::default().queue_family_index(factory.family),
                None,
            )?;
            self.command = device.allocate_command_buffers(
                &vk::CommandBufferAllocateInfo::default()
                    .command_pool(self.commands)
                    .command_buffer_count(1),
            )?[0];
            (factory.set_data)(device.handle(), self.command.as_raw() as *mut _).result()?;
            self.acquired = device.create_semaphore(&binary, None)?;
            self.ready = device.create_fence(
                &vk::FenceCreateInfo::default().flags(vk::FenceCreateFlags::SIGNALED),
                None,
            )?;
            self.copy = device.create_fence(
                &vk::FenceCreateInfo::default().flags(vk::FenceCreateFlags::SIGNALED),
                None,
            )?;
        }
        Ok(())
    }

    unsafe fn free(self, device: &ash::Device, pool: Arc<Pool>) {
        // SAFETY: the caller has established completion or no use. Null handles
        // from partial setup are legal destroy arguments.
        unsafe {
            device.destroy_command_pool(self.commands, None);
            if let Some(readback) = self.readback {
                readback.free(device);
            }
            device.destroy_fence(self.ready, None);
            device.destroy_fence(self.copy, None);
            device.destroy_semaphore(self.acquired, None);
            for t in self.targets {
                device.destroy_fence(t.presented, None);
                device.destroy_semaphore(t.copied, None);
            }
            for image in self.sources {
                device.destroy_image(image, None)
            }
            for memory in self.allocations {
                device.free_memory(memory, None)
            }
            Arc::into_inner(pool)
                .expect("exclusive retired pool")
                .retire();
        }
    }
}

pub(super) struct Direct {
    owner: Arc<Factory>,
    pool: Arc<Pool>,
    resources: Storage,
    registration: Registration,
    extent: vk::Extent2D,
    outstanding: Option<u32>,
    interrupt: Option<Interrupt>,
    copies: u64,
    completed: u64,
    failure: Option<Status>,
}

impl Direct {
    fn prepare(
        &mut self,
        acquire: vk::PFN_vkAcquireNextImageKHR,
        handle: vk::SwapchainKHR,
        source: u32,
    ) -> Result<(CopyTarget, bool)> {
        let d = &self.owner.device;
        let r = &mut self.resources;
        // SAFETY: the copy fence protects the command pool and acquisition
        // semaphore. Each lower image separately owns its present resources.
        unsafe {
            d.wait_for_fences(&[r.copy, r.ready], true, TIMEOUT)?;
            if let Some(readback) = &mut r.readback {
                readback.verify(d, self.copies)?;
            }
            d.reset_fences(&[r.ready])?;
            let mut index = 0;
            let status = acquire(d.handle(), handle, TIMEOUT, r.acquired, r.ready, &mut index);
            if !matches!(status, Status::SUCCESS | Status::SUBOPTIMAL_KHR) {
                return Err(status);
            }
            self.outstanding = Some(index);
            if self.interrupt == Some(Interrupt::Acquired) && self.copies == 3 {
                return Err(Status::ERROR_OUT_OF_DATE_KHR);
            }
            let target = r.targets.get_mut(index as usize).ok_or(FAILED)?;
            if target.pending {
                d.wait_for_fences(&[target.presented], true, TIMEOUT)?;
                target.pending = false;
                self.completed += 1;
                d.reset_fences(&[target.presented])?;
            }
            d.reset_command_pool(r.commands, vk::CommandPoolResetFlags::empty())?;
            d.begin_command_buffer(
                r.command,
                &vk::CommandBufferBeginInfo::default()
                    .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
            )?;
            copy::record(
                d,
                r.command,
                r.sources[source as usize],
                target.image,
                self.extent,
                if r.readback.is_some() {
                    copy::Destination::Readback
                } else {
                    copy::Destination::Present
                },
            );
            if let Some(readback) = &r.readback {
                readback.record(d, r.command, target.image);
            }
            d.end_command_buffer(r.command)?;
            d.reset_fences(&[r.copy])?;
            Ok((
                CopyTarget {
                    index,
                    command: r.command,
                    fence: r.copy,
                    acquired: r.acquired,
                    copied: target.copied,
                },
                status == Status::SUBOPTIMAL_KHR,
            ))
        }
    }

    pub(super) fn present(&mut self, state: &State, call: present::Managed<'_>) -> Status {
        if let Some(status) = self.failure {
            return status;
        }
        if !call.chain.is_null() || call.queue != self.owner.queue {
            return UNSUPPORTED;
        }
        let job = match self.pool.present(call.image) {
            Ok(job) => job,
            Err(error) => return error,
        };
        let (queue, handle, waits) = (call.queue, call.swapchain, call.waits);
        call.hand_off();
        let (copy, suboptimal) = match self.prepare(state.acquire, handle, job.index()) {
            Ok(ready) => ready,
            Err(error) => {
                // SAFETY: no copy was submitted. We still own the original waits.
                let release = unsafe { job.release(waits, vk::Fence::null()) };
                return self.stop(if release == Status::SUCCESS {
                    error
                } else {
                    release
                });
            }
        };
        let index = copy.index;
        let copied = copy.copied;
        // SAFETY: prepare proved completion and recorded the copy. The call
        // still owns access to the application's presentation queue.
        unsafe {
            let result = job.copy(Lane::Private, waits, copy);
            if result != Status::SUCCESS {
                return self.stop(result);
            }
            self.copies += 1;
            if self.interrupt == Some(Interrupt::Copied) && self.copies == 4 {
                return self.stop(Status::ERROR_OUT_OF_DATE_KHR);
            }
            let t = &mut self.resources.targets[index as usize];
            let mut fence =
                vk::SwapchainPresentFenceInfoEXT::default().fences(slice::from_ref(&t.presented));
            let info = vk::PresentInfoKHR::default()
                .push_next(&mut fence)
                .swapchains(slice::from_ref(&handle))
                .image_indices(slice::from_ref(&index))
                .wait_semaphores(slice::from_ref(&copied));
            let status = (state.lower.present)(queue, &info);
            t.pending = matches!(
                status,
                Status::SUCCESS
                    | Status::SUBOPTIMAL_KHR
                    | Status::ERROR_OUT_OF_DATE_KHR
                    | Status::ERROR_SURFACE_LOST_KHR
                    | Status::ERROR_FULL_SCREEN_EXCLUSIVE_MODE_LOST_EXT
            );
            if t.pending {
                self.outstanding = None;
            }
            match status {
                Status::SUCCESS if suboptimal => Status::SUBOPTIMAL_KHR,
                Status::SUCCESS | Status::SUBOPTIMAL_KHR => status,
                error => self.stop(error),
            }
        }
    }

    fn stop(&mut self, error: Status) -> Status {
        let error = match error {
            Status::TIMEOUT | Status::NOT_READY => Status::ERROR_OUT_OF_DATE_KHR,
            other => other,
        };
        self.failure = Some(error);
        self.pool.report(error);
        error
    }

    pub(super) fn retire(mut self, state: &State, handle: vk::SwapchainKHR) -> Result<()> {
        let d = &self.owner.device;
        // SAFETY: this diagnostic client is single threaded and has unpublished
        // the mapping. Drain submissions and prove every lower wait separately.
        unsafe {
            let idle = self.owner.private.device_idle(d.fp_v1_0().device_wait_idle);
            if idle != Status::ERROR_DEVICE_LOST {
                idle.result()?;
                for target in &self.resources.targets {
                    if target.pending {
                        d.wait_for_fences(&[target.presented], true, TIMEOUT)?;
                        self.completed += 1;
                    }
                }
                if let Some(index) = self.outstanding {
                    // The acquire signal may have no queue consumer. Device
                    // idle alone does not prove its WSI operation completed.
                    d.wait_for_fences(&[self.resources.ready], true, TIMEOUT)?;
                    let release = state.release_ext.ok_or(UNSUPPORTED)?;
                    let info = vk::ReleaseSwapchainImagesInfoEXT::default()
                        .swapchain(handle)
                        .image_indices(slice::from_ref(&index));
                    release(d.handle(), &info).result()?;
                    let _ = writeln!(
                        std::io::stderr(),
                        "framegen-vulkan: private lower image released"
                    );
                }
                if let Some(readback) = &mut self.resources.readback {
                    if let Err(error) = readback.verify(d, self.copies) {
                        // Completion still permits teardown. The test requires
                        // all 24 frames, so a short verified count fails it.
                        let _ = writeln!(
                            std::io::stderr(),
                            "framegen-vulkan: lower verification failed {error:?}"
                        );
                    }
                }
                let (timeline, submitted) = self.pool.submitted(Lane::Private).ok_or(FAILED)?;
                let value = d.get_semaphore_counter_value(timeline)?;
                if value != submitted {
                    return Err(FAILED);
                }
                let _ =
                    writeln!(std::io::stderr(),
                    "framegen-vulkan: private images={} lower={} copies={} timeline={} retired={}",
                    self.resources.sources.len(), self.resources.targets.len(),
                    self.copies, value, self.completed);
            }
            drop(self.registration);
            self.resources.free(d, self.pool);
        }
        Ok(())
    }
}

impl Deferred for Direct {
    fn retained(&self) -> bool {
        false
    }
    fn pending(&self) -> bool {
        false
    }
    fn overlap(&self) -> bool {
        false
    }
    fn complete(&mut self, _: u64, _: bool) -> Status {
        self.failure.unwrap_or(Status::SUCCESS)
    }
    fn poll_spare(&mut self, poll: impl FnOnce() -> Status) -> Status {
        poll()
    }
    fn wait_overlap(&mut self, _: u64, mut poll: impl FnMut() -> Status) -> Status {
        poll()
    }
}
impl wsi::Application for Direct {
    fn retired(&self) -> bool {
        false
    }
    fn release_in_ns(&mut self) -> Option<u64> {
        None
    }
    fn released(&mut self, _: u64, _: bool) {}
    fn observe_internal_acquire(&mut self) {}
}
