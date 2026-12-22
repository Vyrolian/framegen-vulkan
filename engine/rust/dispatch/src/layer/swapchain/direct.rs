// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Private swapchain diagnostic. Three copy slots, with a
//! separate presentation fence and binary wait per lower image.
mod batch;
mod generation;
mod gpu;
pub(in crate::layer) use generation::Profiles;
mod output;
mod readback;
mod route;
pub(in crate::layer) use route::gamescope;
pub(super) use route::Allow;
mod slots;
mod support;
mod timing;
mod transfers;
use super::{State, FAILED};
use crate::layer::dmabuf;
use crate::{
    acquire::Deferred,
    copy,
    device::Created,
    images::Lane,
    layout::{Layouts, Registration},
    loader, present,
    private::{Private, Timeline},
    registry::Registry,
    release,
    transport::{Commands, CopyTarget, Job, Pool},
    wsi,
};
use ash::vk::{self, Handle, Result as Status};
use batch::Scheduled;
use output::{Reply, Request, Worker};
use std::{
    io::Write,
    mem, ptr, slice,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
};

type Result<T> = std::result::Result<T, Status>;
const UNSUPPORTED: Status = Status::ERROR_FEATURE_NOT_PRESENT;
// VK_KHR_present_id2 and VK_KHR_present_wait2 postdate ash 0.38.
const PRESENT_ID2: u32 = 0x40;
const PRESENT_WAIT2: u32 = 0x80;
const PRESENT_TIMING: u32 = 0x200;
/// Copies in flight.
const SLOTS: usize = 3;
/// Batches in flight at most. See `Generator::sets`.
const BATCHES: usize = 4;
const TIMEOUT: u64 = 2_000_000_000;

#[derive(Clone, Copy, PartialEq)]
enum Interrupt {
    Acquired,
    Copied,
    Cancelled,
    Enqueued,
    Suboptimal,
    Retry,
    Drain,
    Late,
    RejectedBatch,
    SourceAllocation,
    ProviderSubmit(u32),
}

// Surface-specific queue views share one logical device. Only device loss
// survives swapchain replacement. A newly created device gets a fresh flag.
#[derive(Default, Clone)]
pub(super) struct Health(Arc<AtomicBool>);

impl Health {
    pub(super) fn observe(&self, status: Status) {
        if status == Status::ERROR_DEVICE_LOST {
            self.0.store(true, Ordering::Release);
        }
    }

    pub(super) fn lost(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

#[cfg(test)]
#[test]
fn device_loss_survives_replacement_but_not_device_recreation() {
    let device = Health::default();
    let surface = device.clone();
    for status in [
        Status::SUBOPTIMAL_KHR,
        Status::ERROR_OUT_OF_DATE_KHR,
        Status::ERROR_SURFACE_LOST_KHR,
    ] {
        surface.observe(status);
        assert!(!device.lost());
    }
    surface.observe(Status::ERROR_DEVICE_LOST);
    device.observe(Status::SUCCESS);
    assert!(device.lost());
    assert!(!Health::default().lost());
}

#[derive(Clone)]
pub(super) struct Factory {
    pub(super) health: Health,
    pub(super) sharing: Option<[u32; 2]>,
    /// Direct output on the real Wayland surface, for this swapchain only.
    pub(super) transport: Option<Arc<dmabuf::Transport>>,
    /// Compute presentation that the driver does not advertise.
    pub(super) unadvertised: bool,
    /// The device enabled the extensions for direct output.
    dma_buf: bool,
    get_proc: vk::PFN_vkGetDeviceProcAddr,
    interrupt: Arc<Mutex<Option<Interrupt>>>,
    device: ash::Device,
    host: Option<support::Host>,
    clock: Option<gpu::Clock>,
    support: support::Queries,
    memory: vk::PhysicalDeviceMemoryProperties,
    queues: Vec<vk::Queue>,
    /// The application presents from another queue family. Shared by all
    /// swapchains of the device, whose later ones stay native.
    foreign: Arc<AtomicBool>,
    family: u32,
    provider_family: u32,
    set_data: loader::SetDeviceData,
    pub(super) private: Arc<Private>,
    deferred: bool,
    independent: bool,
    group_size: Option<usize>,
    backend: Option<generation::Setup>,
    layouts: Arc<Layouts>,
}

impl Factory {
    pub(super) unsafe fn new(
        instance: &loader::Instance,
        physical: vk::PhysicalDevice,
        created: &Created,
        layouts: Arc<Layouts>,
        independent: bool,
        profiles: Option<Profiles>,
    ) -> Result<Arc<Self>> {
        let queues = created.queues.as_ref().ok_or(UNSUPPORTED)?;
        let graphics = queues.graphics.ok_or(UNSUPPORTED)?;
        if !created.maintenance
            || !created.timeline
            || (!independent && queues.application.len() != 1)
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
            let shared = !independent
                && std::env::var("FGVK_RUST_PROBE_FAULT").as_deref() == Ok("generated-shared");
            let worker = queues.worker.filter(|_| !shared);
            // Allocate the shared private graphics tail lazily.
            let private = Arc::new(Private::create(
                lower.handle,
                graphics.handle,
                worker.map(|q| q.handle),
                None,
                false,
            ));
            if created.reflex {
                if let Some(notify) =
                    (lower.get_proc)(lower.handle, c"vkQueueNotifyOutOfBandNV".as_ptr())
                {
                    super::reflex::mark_queue(
                        mem::transmute::<
                            unsafe extern "system" fn(),
                            vk::PFN_vkQueueNotifyOutOfBandNV,
                        >(notify),
                        worker.unwrap_or(graphics).handle,
                    );
                }
            }
            let probe = |key| {
                if independent {
                    Err(std::env::VarError::NotPresent)
                } else {
                    std::env::var(key)
                }
            };
            let interrupt = match probe("FGVK_RUST_PROBE_FAULT").as_deref() {
                Ok("acquired") => Some(Interrupt::Acquired),
                Ok("late") => Some(Interrupt::Late),
                Ok("generated-backend") => Some(Interrupt::ProviderSubmit(1)),
                Ok("generated-partial") => Some(Interrupt::ProviderSubmit(2)),
                Ok("generated-recovery") => Some(Interrupt::SourceAllocation),
                Ok("generated-reject") => Some(Interrupt::RejectedBatch),
                Ok("copied" | "batch-failure" | "generated-failure") => Some(Interrupt::Copied),
                Ok("cancelled" | "ahead") => Some(Interrupt::Cancelled),
                Ok("enqueued") => Some(Interrupt::Enqueued),
                Ok("suboptimal") => Some(Interrupt::Suboptimal),
                Ok("retry") => Some(Interrupt::Retry),
                Ok("drain") => Some(Interrupt::Drain),
                _ => None,
            };
            let group_size = match probe("FGVK_RUST_PROBE_BATCH") {
                Ok(value) => Some(
                    value
                        .parse::<usize>()
                        .ok()
                        .filter(|n| (2..=slots::MAX).contains(n))
                        .ok_or(UNSUPPORTED)?,
                ),
                Err(std::env::VarError::NotPresent) => None,
                Err(_) => return Err(UNSUPPORTED),
            };
            let backend = generation::Setup::new(
                instance,
                physical,
                lower,
                group_size,
                independent,
                profiles,
            )?;
            let group_size = backend
                .as_ref()
                .map(|setup| setup.capacity + 1)
                .or(group_size);
            Ok(Arc::new(Self {
                backend,
                group_size,
                health: Health::default(),
                sharing: None,
                transport: None,
                unadvertised: false,
                dma_buf: queues.dma_buf,
                get_proc: lower.get_proc,
                host: support::Host::load(instance, physical, lower),
                clock: gpu::Clock::load(instance, physical, lower),
                interrupt: Arc::new(Mutex::new(interrupt)),
                device,
                support: support::Queries::load(instance, physical)?,
                memory,
                queues: queues
                    .application
                    .iter()
                    .filter(|q| q.location.family == graphics.location.family)
                    .map(|q| q.handle)
                    .collect(),
                foreign: Arc::default(),
                family: graphics.location.family,
                provider_family: worker.unwrap_or(graphics).location.family,
                set_data: lower.set_data,
                private,
                independent,
                deferred: independent
                    || std::env::var("FGVK_RUST_PROBE_WORKER").as_deref() == Ok("1"),
                layouts,
            }))
        }
    }

    /// # Safety
    /// The original create chain and all referenced arrays must remain
    /// readable throughout preparation.
    pub(super) unsafe fn prepare(
        &self,
        state: &State,
        app: &vk::SwapchainCreateInfoKHR<'_>,
    ) -> Result<Vec<vk::PresentModeKHR>> {
        let usage = vk::ImageUsageFlags::TRANSFER_DST
            | vk::ImageUsageFlags::TRANSFER_SRC
            | vk::ImageUsageFlags::COLOR_ATTACHMENT;
        let flags = if self.independent {
            PRESENT_ID2 | PRESENT_WAIT2 | PRESENT_TIMING
        } else {
            0
        };
        if self.foreign.load(Ordering::Acquire) {
            return Err(UNSUPPORTED);
        }
        if self.independent {
            generation::color::Color::classify(app, state.origins.wine_wayland(app.surface))?;
        } else if !matches!(
            app.image_format,
            vk::Format::B8G8R8A8_UNORM | vk::Format::R8G8B8A8_UNORM
        ) || app.image_color_space != vk::ColorSpaceKHR::SRGB_NONLINEAR
        {
            return Err(UNSUPPORTED);
        }
        if app.image_array_layers != 1
            || app.flags.as_raw() & !flags != 0
            || app.image_sharing_mode != vk::SharingMode::EXCLUSIVE
            || !app.image_usage.intersects(
                vk::ImageUsageFlags::TRANSFER_DST | vk::ImageUsageFlags::COLOR_ATTACHMENT,
            )
            || !(app.image_usage & !usage).is_empty()
            || (!self.independent && !app.p_next.is_null())
            || !(2..=8).contains(&app.min_image_count)
        {
            return Err(UNSUPPORTED);
        }
        if self.group_size.is_some_and(|count| {
            !self.deferred || (self.backend.is_none() && count > app.min_image_count as usize)
        }) {
            return Err(UNSUPPORTED);
        }
        if state.release_khr.or(state.release_ext).is_none() {
            return Err(UNSUPPORTED);
        }
        // SAFETY: the original creation chain and all its arrays remain
        // live through publication. Only owned modes enter the mapping.
        let modes = unsafe { output::id::declared_modes(app)? };
        self.support.check(app)?;
        Ok(modes)
    }

    /// The source copies use graphics commands on the presenting queue. Ask
    /// an application that presents elsewhere for a native swapchain instead.
    fn foreign(&self, call: &present::Managed<'_>) -> bool {
        let foreign = self.independent && !self.queues.contains(&call.queue);
        if foreign && !self.foreign.swap(true, Ordering::AcqRel) {
            let _ = writeln!(
                std::io::stderr(),
                "framegen-vulkan: the application presents from another queue family, continuing without frame generation"
            );
        }
        foreign
    }

    /// A real frame keeps its image until it is shown. At a target rate that
    /// takes longer, and the application would wait for an image.
    fn source_count(&self, app: &vk::SwapchainCreateInfoKHR<'_>) -> u32 {
        let target = self.sharing.is_some() && self.backend.as_ref().is_some_and(|b| b.target());
        if target {
            (app.min_image_count + 1).min(8)
        } else {
            app.min_image_count
        }
    }

    pub(super) fn publish(
        self: &Arc<Self>,
        state: &State,
        handle: vk::SwapchainKHR,
        app: &vk::SwapchainCreateInfoKHR<'_>,
        modes: Vec<vk::PresentModeKHR>,
    ) -> Result<()> {
        let f = self.device.fp_v1_0();
        let commands = Commands {
            timeline: Timeline {
                create: f.create_semaphore,
                destroy: f.destroy_semaphore,
            },
            submit: f.queue_submit,
            counter: self.host.map(|h| h.counter),
            import: self.host.map(|h| h.import),
        };
        if self.host.is_some() {
            // SAFETY: the queue belongs to this timeline-enabled device.
            unsafe { self.private.enable_tail(&commands.timeline) };
        }
        // SAFETY: feature enablement and same-family private queue checked at setup.
        let pool =
            unsafe { Pool::create(self.source_count(app), self.private.clone(), None, commands)? };
        let mut resources = Storage::default();
        let setup = resources.allocate(self, state, handle, app).and_then(|()| {
            let registration = self
                .layouts
                .track_with_usage(&resources.sources, app.image_usage)?;
            let images = wsi::Images::new(&pool, resources.sources.clone().into_boxed_slice())?;
            let schedule = self
                .group_size
                .map(|size| Scheduled::new(size, self.sharing.is_some()))
                .transpose()?;
            let worker = if self.deferred && schedule.is_none() {
                let queue = self.private.clone();
                let releases = pool.clone();
                let present = state.lower.present;
                Some(Worker::start(move |request| {
                    request.on_private(&queue, &releases, present, None)
                })?)
            } else {
                None
            };
            Ok((registration, images, worker, schedule))
        });
        let (registration, images, worker, schedule) = match setup {
            Ok(data) => data,
            Err(error) => {
                // SAFETY: no submission can reference unpublished resources.
                unsafe { resources.free(&self.device, pool) };
                state.outputs.remove(handle);
                state.ids.forget(handle);
                return Err(error);
            }
        };
        let trace = state.origins.trace(app.surface);
        let reflex = state.reflex.track(
            self.device.handle(),
            handle,
            state.sleep_mode,
            pool.swapchain(),
        );
        if let Some(generation::Exchange::Live(live)) = &mut resources.generator {
            live.attach(state.origins.refresh(app.surface), reflex);
        }
        if self.sharing.is_some() {
            if let (Some(clock), Some(trace)) = (self.clock, trace.as_ref()) {
                // SAFETY: the device and timestamp-capable mixed family are live.
                resources.gpu = unsafe { gpu::Queries::new(&self.device, clock, trace) };
            }
        }
        let direct = Direct {
            trace,
            sampler: state.origins.sampler(app.surface),
            owner: self.clone(),
            pool,
            resources,
            registration,
            worker,
            handoffs: 0,
            queue_drains: 0,
            device_drains: 0,
            outstanding: None,
            unconsumed: false,
            drain_fence: None,
            interrupt: self.interrupt.lock().unwrap().take(),
            modes,
            timing: app.flags.as_raw() & PRESENT_TIMING != 0,
            id2: app.flags.as_raw() & PRESENT_ID2 != 0,
            extent: app.image_extent,
            copies: 0,
            drained: 0,
            completed: 0,
            failure: None,
        };
        let route = match schedule {
            Some(schedule) => {
                Route::Scheduled(schedule.attach(direct, state, handle, app.present_mode))
            }
            None => Route::Single(Box::new(direct)),
        };
        publish(&state.live, handle, route, images).inspect_err(|_| {
            state.outputs.remove(handle);
            state.ids.forget(handle);
        })
    }
}

fn publish(
    live: &Registry<Route>,
    handle: vk::SwapchainKHR,
    direct: Route,
    images: Arc<wsi::Images>,
) -> Result<()> {
    if let Err(unpublished) = live.publish_internal(handle, direct, &images) {
        drop(images);
        let unpublished = unpublished.into_direct()?;
        drop(unpublished.worker);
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
struct Bridge {
    ready: vk::Semaphore,
    submitted: vk::Fence,
    pending: bool,
}

#[derive(Default)]
struct Storage {
    sources: Vec<vk::Image>,
    allocations: Vec<vk::DeviceMemory>,
    targets: Vec<Destination>,
    slots: [CopySlot; SLOTS],
    gpu: Option<gpu::Queries>,
    transfer: Option<copy::TransferBuffer>,
    epoch: u64,
    stopping: Arc<AtomicBool>,
    overlap: Option<generation::Overlap>,
    bridges: Vec<Bridge>,
    generator: Option<generation::Exchange>,
    direct: Option<Arc<dmabuf::Output>>,
}

#[derive(Default)]
struct CopySlot {
    commands: vk::CommandPool,
    cache: transfers::Cache,
    command: vk::CommandBuffer,
    acquired: vk::Semaphore,
    copy: vk::Fence,
    ready: vk::Fence,
    readback: Option<readback::Readback>,
    generated: bool,
}

impl CopySlot {
    fn allocate(&mut self, factory: &Factory, app: &vk::SwapchainCreateInfoKHR<'_>) -> Result<()> {
        let device = &factory.device;
        if !factory.independent && app.image_usage.contains(vk::ImageUsageFlags::TRANSFER_SRC) {
            self.readback
                .get_or_insert_default()
                .allocate(factory, app)?;
        }
        let binary = vk::SemaphoreCreateInfo::default();
        // SAFETY: Storage retains partially initialized slots for cleanup.
        unsafe {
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
            self.ready = device.create_fence(&vk::FenceCreateInfo::default(), None)?;
            self.copy = device.create_fence(&vk::FenceCreateInfo::default(), None)?;
        }
        Ok(())
    }

    unsafe fn free(self, device: &ash::Device) {
        // SAFETY: this slot was never submitted or all its work completed.
        unsafe {
            device.destroy_command_pool(self.commands, None);
            if let Some(readback) = self.readback {
                readback.free(device);
            }
            device.destroy_fence(self.ready, None);
            device.destroy_fence(self.copy, None);
            device.destroy_semaphore(self.acquired, None);
        }
    }
}

fn allocate_image(
    factory: &Factory,
    desc: &vk::ImageCreateInfo<'_>,
    images: &mut Vec<vk::Image>,
    allocations: &mut Vec<vk::DeviceMemory>,
) -> Result<()> {
    let device = &factory.device;
    // SAFETY: retain each partial allocation through rollback.
    unsafe {
        let image = device.create_image(desc, None)?;
        images.push(image);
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
        allocations.push(memory);
        device.bind_image_memory(image, memory, 0)?;
    }
    Ok(())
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
        let desc = match &factory.sharing {
            Some(families) => desc
                .sharing_mode(vk::SharingMode::CONCURRENT)
                .queue_family_indices(families),
            None => desc,
        };
        if factory.sharing.is_some() {
            // SAFETY: both output kinds use this swapchain's format, extent
            // and private compute queue. Storage owns rollback and retirement.
            let transfer = unsafe {
                copy::TransferBuffer::create(
                    device,
                    &factory.memory,
                    app.image_format,
                    app.image_extent,
                )?
            };
            let _ = writeln!(
                std::io::stderr(),
                "framegen-vulkan: compute output transfer format={:?} width={} height={} bytes={}",
                app.image_format,
                app.image_extent.width,
                app.image_extent.height,
                transfer.size()
            );
            self.transfer = Some(transfer);
        }
        for slot in &mut self.slots {
            slot.allocate(factory, app)?;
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
            if let Some(transport) = &factory.transport {
                // The driver's images only back its handle. Present these.
                let setup = dmabuf::Setup {
                    device,
                    get_proc: factory.get_proc,
                    memory: &factory.memory,
                    format: app.image_format,
                    extent: app.image_extent,
                    count: lower.len(),
                };
                let output = dmabuf::Output::create(transport, &setup)?;
                lower = output.images().collect();
                state.outputs.insert(handle, output.clone());
                self.direct = Some(output);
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
            if factory.independent {
                self.bridges
                    .try_reserve_exact(factory.source_count(app) as usize)
                    .map_err(|_| Status::ERROR_OUT_OF_HOST_MEMORY)?;
            }
            for _ in 0..factory.source_count(app) {
                allocate_image(factory, &desc, &mut self.sources, &mut self.allocations)?;
                if factory.independent {
                    self.bridges.push(Bridge {
                        ready: device.create_semaphore(&binary, None)?,
                        ..Default::default()
                    });
                    self.bridges.last_mut().unwrap().submitted =
                        device.create_fence(&vk::FenceCreateInfo::default(), None)?;
                }
            }
            if let Some(setup) = &factory.backend {
                self.overlap = setup.measure.then(generation::Overlap::default);
                let color = generation::color::Color::classify(
                    app,
                    state.origins.wine_wayland(app.surface),
                )?;
                self.generator = Some(generation::Exchange::create(
                    factory, setup, app, count, color,
                )?);
            }
        }
        Ok(())
    }

    unsafe fn free(self, device: &ash::Device, pool: Arc<Pool>) {
        // SAFETY: the caller has established completion or no use. Null handles
        // from partial setup are legal destroy arguments.
        unsafe {
            if let Some(generator) = self.generator {
                if let Some(stats) = self.overlap {
                    stats.report();
                }
                generator.free(device);
            }
            for bridge in self.bridges {
                device.destroy_fence(bridge.submitted, None);
                device.destroy_semaphore(bridge.ready, None);
            }
            for slot in self.slots {
                slot.free(device);
            }
            if let Some(transfer) = self.transfer {
                transfer.retire(device);
            }
            if let Some(gpu) = self.gpu {
                gpu.free(device);
            }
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
    trace: Option<crate::layer::surface::Trace>,
    sampler: Option<crate::layer::surface::Sampler>,
    owner: Arc<Factory>,
    pool: Arc<Pool>,
    resources: Storage,
    registration: Registration,
    worker: Option<Worker>,
    handoffs: u64,
    queue_drains: u64,
    device_drains: u64,
    extent: vk::Extent2D,
    outstanding: Option<(usize, u32)>,
    // No accepted copy waits on the outstanding acquisition yet.
    unconsumed: bool,
    drain_fence: Option<vk::Fence>,
    interrupt: Option<Interrupt>,
    modes: Vec<vk::PresentModeKHR>,
    id2: bool,
    timing: bool,
    copies: u64,
    drained: u64,
    completed: u64,
    failure: Option<Status>,
}

fn slot_for(frame: u64) -> usize {
    (frame % SLOTS as u64) as usize
}

impl Request {
    fn on_private(
        self,
        queue: &Private,
        releases: &Pool,
        present: vk::PFN_vkQueuePresentKHR,
        direct: Option<(&dmabuf::Output, bool)>,
    ) -> Reply {
        if let Some((output, tearing)) = direct {
            let frame = dmabuf::Frame {
                index: self.index,
                copied: self.copied,
                fence: self.fence,
                id: self.metadata.id(),
                tearing,
            };
            // SAFETY: the copy into this acquired image signals the wait on
            // the same private queue.
            return self.deferred(
                |_| unsafe { output.present(queue, &frame) },
                |error, copied, fence| unsafe { releases.drain_rejected(error, copied, fence) },
            );
        }
        // SAFETY: the private graphics queue shares the presenting family.
        // The owner pins all handles until join. Both allocation errors
        // leave the copy wait and fence untouched for the drain.
        self.deferred(
            |info| unsafe { queue.present(present, info, releases.swapchain()) },
            |error, copied, fence| unsafe { releases.drain_rejected(error, copied, fence) },
        )
    }
}

impl Direct {
    fn drain_oldest(&mut self) -> Result<()> {
        let d = &self.owner.device;
        let slot = &self.resources.slots[slot_for(self.drained)];
        // SAFETY: only successful submissions advance copies. The copy fence
        // proves that the acquire signal was consumed. The graphics fallback
        // also attached a fence to its acquisition, which must be reset.
        unsafe {
            let fences = [slot.copy, slot.ready];
            let count = if self.resources.transfer.is_some() {
                1
            } else {
                2
            };
            d.wait_for_fences(&fences[..count], true, TIMEOUT)?;
            if let (Some(gpu), Some(trace)) = (&mut self.resources.gpu, &self.trace) {
                gpu.collect(d, self.drained, trace);
            }
            if let Some(readback) = &slot.readback {
                readback.verify(
                    d,
                    self.drained,
                    self.interrupt == Some(Interrupt::RejectedBatch),
                    slot.generated,
                )?;
            }
        }
        self.drained += 1;
        Ok(())
    }

    /// Retire the copy slot that the next output reuses. A worker calls this
    /// before it waits for the output's deadline. Otherwise the fence, query
    /// and reset calls delay the copy after its slot has already begun.
    fn recycle(&mut self) -> Result<()> {
        if self.copies - self.drained < SLOTS as u64 {
            return Ok(());
        }
        self.drain_oldest()?;
        let d = &self.owner.device;
        let r = &self.resources.slots[slot_for(self.copies)];
        // SAFETY: the drain proved that this slot's last copy has completed.
        unsafe {
            d.reset_fences(&[r.ready, r.copy])?;
            if self.resources.transfer.is_none() {
                d.reset_command_pool(r.commands, vk::CommandPoolResetFlags::empty())?;
            }
        }
        Ok(())
    }

    fn prepare(
        &mut self,
        acquire: vk::PFN_vkAcquireNextImageKHR,
        handle: vk::SwapchainKHR,
        source: vk::Image,
        generated: bool,
    ) -> Result<(CopyTarget, bool)> {
        self.recycle()?;
        let slot = slot_for(self.copies);
        let d = &self.owner.device;
        let r = &mut self.resources.slots[slot];
        r.generated = generated;
        // SAFETY: unused slots start with unsignaled fences. Reuse requires
        // the recycling above. Lower indices own their presentation waits.
        unsafe {
            let mut index = 0;
            let mixed = self.resources.transfer.is_some();
            let access = self.pool.swapchain();
            let begun = std::time::Instant::now();
            // Poll without a timeout. The application's own commands on this
            // swapchain wait for each attempt.
            let status = transfers::poll(
                || {
                    if let Some(output) = &self.resources.direct {
                        return output.acquire(r.acquired, &mut index);
                    }
                    if !mixed {
                        return access.with(|| {
                            acquire(d.handle(), handle, 0, r.acquired, r.ready, &mut index)
                        });
                    }
                    // As in tryAcquireLowerLocked, without a fence. Rollback
                    // drains the semaphore at retirement.
                    let none = vk::Fence::null();
                    self.owner
                        .private
                        .schedule(|_| {
                            Ok(access.with(|| {
                                acquire(d.handle(), handle, 0, r.acquired, none, &mut index)
                            }))
                        })
                        .unwrap_or_else(|error| error)
                },
                || {
                    self.resources.stopping.load(Ordering::Acquire)
                        || !mixed && begun.elapsed().as_nanos() >= u128::from(TIMEOUT)
                },
                std::thread::sleep,
            );
            if !matches!(status, Status::SUCCESS | Status::SUBOPTIMAL_KHR) {
                return Err(status);
            }
            self.outstanding = Some((slot, index));
            self.unconsumed = true;
            if let Some(trace) = &mut self.trace {
                trace.copy_acquired();
            }
            if self.interrupt == Some(Interrupt::Acquired) && self.copies == 3 {
                return Err(Status::ERROR_OUT_OF_DATE_KHR);
            }
            let target = self
                .resources
                .targets
                .get_mut(index as usize)
                .ok_or(FAILED)?;
            if target.pending {
                d.wait_for_fences(&[target.presented], true, TIMEOUT)?;
                d.reset_fences(&[target.presented])?;
                target.pending = false;
                self.completed += 1;
            }
            let record = |cmd, readback: Option<&readback::Readback>| -> Result<()> {
                d.begin_command_buffer(
                    cmd,
                    &vk::CommandBufferBeginInfo::default().flags(if mixed {
                        vk::CommandBufferUsageFlags::empty()
                    } else {
                        vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT
                    }),
                )?;
                if let Some(gpu) = &self.resources.gpu {
                    gpu.begin(d, cmd, slot, generated);
                }
                copy::transfer(
                    d,
                    cmd,
                    source,
                    target.image,
                    self.extent,
                    if self.resources.direct.is_some() {
                        copy::Destination::Foreign(self.owner.family)
                    } else if readback.is_some() {
                        copy::Destination::Readback
                    } else {
                        copy::Destination::Present
                    },
                    copy::Method::output(self.resources.transfer.as_ref(), generated),
                );
                if let Some(gpu) = &self.resources.gpu {
                    gpu.end(d, cmd, slot);
                }
                if let Some(readback) = readback {
                    readback.record(d, cmd, target.image);
                }
                d.end_command_buffer(cmd)?;
                Ok(())
            };
            let command = if mixed {
                r.transfer_command(
                    &self.owner,
                    self.resources.epoch,
                    source,
                    target.image,
                    |cmd| record(cmd, None),
                )?
            } else {
                record(r.command, r.readback.as_ref())?;
                r.command
            };
            Ok((
                CopyTarget {
                    index,
                    command,
                    fence: r.copy,
                    acquired: r.acquired,
                    copied: target.copied,
                },
                status == Status::SUBOPTIMAL_KHR,
            ))
        }
    }

    // Mixed output acquires without a fence. Consume the signal of an image
    // that never reached a copy, so that retirement can observe it.
    unsafe fn drain_acquired(&self, slot: &CopySlot) -> Result<()> {
        let info = vk::SubmitInfo::default()
            .wait_semaphores(slice::from_ref(&slot.acquired))
            .wait_dst_stage_mask(&[vk::PipelineStageFlags::ALL_COMMANDS]);
        // SAFETY: the acquisition succeeded and nothing else waits on it. Both
        // handles stay live until the caller observes the unsignaled fence.
        crate::transport::retry_allocation(|| unsafe {
            self.owner.private.submit(
                self.owner.device.fp_v1_0().queue_submit,
                &info,
                slot.ready,
                crate::private::Tag::default(),
            )
        })
        .result()
    }

    fn metadata(&self, call: &present::Managed<'_>) -> Result<output::id::Metadata> {
        if !self.owner.independent && !call.chain.is_null() {
            return Err(UNSUPPORTED);
        }
        // SAFETY: the present dispatcher validated the single-swapchain
        // envelope. The original pNext chain is live only in this call.
        let metadata = unsafe { output::id::Metadata::read(call.chain, &self.modes, self.id2) }?;
        if metadata.timed() && !self.timing {
            return Err(UNSUPPORTED);
        }
        Ok(metadata)
    }

    // Only the presenting thread owns the application queue. With no
    // application waits, signal a binary after its preceding work. A bridge
    // per source permits consecutive stale presents after the worker joins.
    fn take_source(&mut self, call: &present::Managed<'_>) -> Result<(Job, Option<vk::Semaphore>)> {
        Self::reserve_source(&self.owner, &self.pool, &mut self.resources.bridges, call)
            .map_err(|error| self.stop(error))
    }

    fn reserve_source(
        owner: &Factory,
        pool: &Arc<Pool>,
        bridges: &mut [Bridge],
        call: &present::Managed<'_>,
    ) -> Result<(Job, Option<vk::Semaphore>)> {
        let job = pool.present(call.image)?;
        if !owner.independent || !call.waits.is_empty() {
            return Ok((job, None));
        }
        let bridge = &mut bridges[call.image as usize];
        let signal = vk::SubmitInfo::default().signal_semaphores(slice::from_ref(&bridge.ready));
        let device = &owner.device;
        // SAFETY: the caller holds queue access. Reacquiring the image
        // orders reuse after the consuming wait. The fence also covers a
        // signal whose matching submission failed.
        let result = (|| unsafe {
            if bridge.pending {
                device.wait_for_fences(&[bridge.submitted], true, TIMEOUT)?;
                device.reset_fences(&[bridge.submitted])?;
                bridge.pending = false;
            }
            crate::transport::retry_allocation(|| {
                (device.fp_v1_0().queue_submit)(call.queue, 1, &signal, bridge.submitted)
            })
            .result()
        })();
        result?;
        bridge.pending = true;
        Ok((job, Some(bridge.ready)))
    }

    // An image can already have been acquired when a deferred error
    // reaches the producer. Return its waits exactly once without acquiring
    // a new lower image, on either presentation path.
    fn reject(&mut self, call: present::Managed<'_>, error: Status) -> Status {
        // The private queue consumes the waits, which any queue may signal.
        let known = self.owner.independent || self.owner.queues.contains(&call.queue);
        if error == Status::ERROR_DEVICE_LOST || !known {
            return error;
        }
        let fence = match self.metadata(&call) {
            Ok(mut metadata) => metadata.take_fence(),
            Err(invalid) => return invalid,
        };
        let (job, bridge) = match self.take_source(&call) {
            Ok(source) => source,
            Err(invalid) => return invalid,
        };
        let waits = if bridge.is_some() {
            bridge.as_slice()
        } else {
            call.waits
        };
        call.hand_off();
        self.release_failed(job, waits, error, fence)
    }

    fn release_failed(
        &mut self,
        job: Job,
        waits: &[vk::Semaphore],
        error: Status,
        fence: vk::Fence,
    ) -> Status {
        if error == Status::ERROR_DEVICE_LOST {
            return self.stop(error);
        }
        // SAFETY: no copy has consumed this job. Only outstanding waits
        // (application binaries or the zero-wait bridge) are supplied.
        let release = unsafe { job.release(waits, fence) };
        self.stop(if release == Status::SUCCESS {
            error
        } else {
            release
        })
    }

    fn present(&mut self, state: &State, call: present::Managed<'_>) -> Status {
        let previous = self.resolve(true);
        if !matches!(previous, Status::SUCCESS | Status::SUBOPTIMAL_KHR) {
            return self.reject(call, previous);
        }
        if !call.chain.is_null() || !self.owner.queues.contains(&call.queue) {
            return UNSUPPORTED;
        }
        let job = match self.pool.present(call.image) {
            Ok(job) => job,
            Err(error) => return error,
        };
        let (queue, handle, waits) = (call.queue, call.swapchain, call.waits);
        call.hand_off();
        let (request, suboptimal) = match self.copy_job(state.acquire, handle, job, waits) {
            Ok(data) => data,
            Err(error) => return error,
        };
        let status = if let Some(worker) = &mut self.worker {
            if let Err(error) = worker.submit(request) {
                return self.stop(error);
            }
            self.handoffs += 1;
            Status::SUCCESS
        } else {
            // SAFETY: the caller still owns its queue and all handles.
            self.record(request.run(|info| unsafe { (state.lower.present)(queue, info) }))
        };
        if status == Status::SUCCESS && (suboptimal || previous == Status::SUBOPTIMAL_KHR) {
            Status::SUBOPTIMAL_KHR
        } else {
            status
        }
    }

    fn copy_lane(&self) -> Lane {
        if self.resources.transfer.is_some() {
            Lane::Compute
        } else {
            Lane::Private
        }
    }

    fn copy_job(
        &mut self,
        acquire: vk::PFN_vkAcquireNextImageKHR,
        handle: vk::SwapchainKHR,
        job: Job,
        waits: &[vk::Semaphore],
    ) -> Result<(Request, bool)> {
        let (copy, suboptimal) = match self.prepare(
            acquire,
            handle,
            self.resources.sources[job.index() as usize],
            false,
        ) {
            Ok(ready) => ready,
            Err(error) => return Err(self.release_failed(job, waits, error, vk::Fence::null())),
        };
        let (index, copied) = (copy.index, copy.copied);
        // SAFETY: prepare proved completion and recorded the copy.
        let result = unsafe { job.copy(self.copy_lane(), waits, copy) };
        if result != Status::SUCCESS {
            return Err(self.stop(result));
        }
        self.copied(handle, index, copied, suboptimal)
    }

    fn copied(
        &mut self,
        handle: vk::SwapchainKHR,
        index: u32,
        copied: vk::Semaphore,
        suboptimal: bool,
    ) -> Result<(Request, bool)> {
        self.copies += 1;
        self.unconsumed = false;
        if self.interrupt == Some(Interrupt::Copied) && self.copies == 4 {
            return Err(self.stop(Status::ERROR_OUT_OF_DATE_KHR));
        }
        let request = Request {
            handle,
            index,
            copied,
            interrupt: if self.copies == 4 {
                self.interrupt
            } else {
                None
            },
            fence: self.resources.targets[index as usize].presented,
            metadata: Default::default(),
        };
        Ok((request, suboptimal))
    }

    fn record(&mut self, reply: Reply) -> Status {
        if reply.enqueued() {
            let (_, index) = self.outstanding.take().expect("one acquired lower image");
            self.resources.targets[index as usize].pending = true;
        } else if let Reply::Rejected { drain, .. } = &reply {
            if *drain == Status::SUCCESS {
                let (_, index) = self.outstanding.expect("rejected lower image");
                self.drain_fence = Some(self.resources.targets[index as usize].presented);
            } else {
                let _ = writeln!(
                    std::io::stderr(),
                    "framegen-vulkan: rejected wait drain failed {drain:?}"
                );
            }
        }
        match reply.status() {
            status @ (Status::SUCCESS | Status::SUBOPTIMAL_KHR) => status,
            error => self.stop(error),
        }
    }

    fn resolve(&mut self, block: bool) -> Status {
        if let Some(error) = self.failure {
            return error;
        }
        let Some(worker) = &mut self.worker else {
            return Status::SUCCESS;
        };
        match worker.receive(block) {
            Ok(Some(reply)) => self.record(reply),
            Ok(None) if worker.pending() => Status::NOT_READY,
            Ok(None) => Status::SUCCESS,
            Err(error) => self.stop(error),
        }
    }

    fn flush(&mut self, device: bool) {
        if self.pending() {
            if device {
                self.device_drains += 1;
            } else {
                self.queue_drains += 1;
            }
            let _ = self.complete(u64::MAX);
        }
    }

    fn join(&mut self) -> Result<()> {
        let _ = self.resolve(true);
        let unknown = self.pending();
        drop(self.worker.take());
        if unknown {
            return Err(FAILED);
        }
        Ok(())
    }

    fn stop(&mut self, error: Status) -> Status {
        let error = match error {
            Status::TIMEOUT | Status::NOT_READY => Status::ERROR_OUT_OF_DATE_KHR,
            other => other,
        };
        self.owner.health.observe(error);
        self.failure = Some(error);
        self.pool.report(error);
        error
    }

    pub(super) fn retire(mut self, state: &State, handle: vk::SwapchainKHR) -> Result<()> {
        self.join()?;
        if self.handoffs > 0 {
            let _ = writeln!(
                std::io::stderr(),
                "framegen-vulkan: worker joined handoffs={} queue_drains={} device_drains={}",
                self.handoffs,
                self.queue_drains,
                self.device_drains
            );
        }
        if self.resources.transfer.is_some() {
            let hits: u64 = self.resources.slots.iter().map(|s| s.cache.hits).sum();
            let _ = writeln!(
                std::io::stderr(),
                "framegen-vulkan: cached compute transfers={hits} total={}",
                self.copies
            );
        }
        let owner = self.owner.clone();
        let d = &owner.device;
        // SAFETY: the mapping is unpublished and the worker joined. Drain
        // submissions and prove every lower wait separately.
        unsafe {
            let idle = self.owner.private.private_idle(d.fp_v1_0().queue_wait_idle);
            owner.health.observe(idle);
            if idle != Status::ERROR_DEVICE_LOST {
                idle.result()?;
                if let Some(generator) = &self.resources.generator {
                    generator.drain_sources(d)?;
                }
                for bridge in &self.resources.bridges {
                    if bridge.pending {
                        d.wait_for_fences(&[bridge.submitted], true, TIMEOUT)?;
                    }
                }
                for target in &self.resources.targets {
                    if target.pending {
                        d.wait_for_fences(&[target.presented], true, TIMEOUT)?;
                        self.completed += 1;
                    }
                }
                if let Some(fence) = self.drain_fence {
                    d.wait_for_fences(&[fence], true, TIMEOUT)?;
                    let _ = writeln!(std::io::stderr(), "framegen-vulkan: rejected wait drained");
                }
                if let Some((slot, index)) = self.outstanding {
                    // The acquire signal may have no queue consumer. Device
                    // idle alone does not prove its WSI operation completed.
                    let r = &self.resources.slots[slot];
                    let fenced = self.resources.transfer.is_none();
                    if !fenced && self.unconsumed {
                        self.drain_acquired(r)?;
                    }
                    if fenced || self.unconsumed {
                        d.wait_for_fences(&[r.ready], true, TIMEOUT)?;
                    }
                    if let Some(output) = &self.resources.direct {
                        output.release(index);
                    } else {
                        let release = state.release_khr.or(state.release_ext).ok_or(UNSUPPORTED)?;
                        let info = vk::ReleaseSwapchainImagesInfoEXT::default()
                            .swapchain(handle)
                            .image_indices(slice::from_ref(&index));
                        release(d.handle(), &info).result()?;
                    }
                    let _ = writeln!(
                        std::io::stderr(),
                        "framegen-vulkan: private lower image released"
                    );
                }
                let reused = self.drained;
                while self.drained < self.copies {
                    if let Err(error) = self.drain_oldest() {
                        // Private work has completed. Keep
                        // the failed verification visible through teardown.
                        let _ = writeln!(
                            std::io::stderr(),
                            "framegen-vulkan: lower verification failed {error:?}"
                        );
                        break;
                    }
                }
                let _ = writeln!(
                    std::io::stderr(),
                    "framegen-vulkan: copy slots={SLOTS} reused={reused} tail={}",
                    self.drained - reused
                );
                if self.resources.slots[0].readback.is_some() {
                    let pixels = u64::from(self.extent.width) * u64::from(self.extent.height);
                    let _ = writeln!(
                        std::io::stderr(),
                        "framegen-vulkan: lower verified={} pixels={}",
                        self.drained,
                        self.drained * pixels
                    );
                }
                let (host, queued) = self.pool.acquire_counts();
                let _ = writeln!(
                    std::io::stderr(),
                    "framegen-vulkan: virtual acquire host={host} queued={queued} tail={}",
                    self.owner.private.submitted().is_some()
                );
                let mut value = 0;
                for lane in [Lane::Private, Lane::Compute] {
                    if let Some((timeline, submitted)) = self.pool.submitted(lane) {
                        if d.get_semaphore_counter_value(timeline)? != submitted {
                            return Err(FAILED);
                        }
                        if lane == self.copy_lane() {
                            value = submitted;
                        }
                    }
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

impl Direct {
    fn pending(&self) -> bool {
        self.worker.as_ref().is_some_and(Worker::pending)
    }
    fn complete(&mut self, timeout: u64) -> Status {
        let status = self.resolve(timeout != 0);
        if status == Status::SUBOPTIMAL_KHR {
            // An idle drain or a timed-out acquisition must not discard the
            // notification. The image ring consumes it only on success.
            self.pool.report(status);
            Status::SUCCESS
        } else {
            status
        }
    }
}

pub(super) enum Route {
    Single(Box<Direct>),
    Scheduled(Scheduled),
}

impl Route {
    fn token(&self) -> Option<&release::Token> {
        match self {
            Self::Single(_) => None,
            Self::Scheduled(schedule) => schedule.token(),
        }
    }

    pub(super) fn present(&mut self, state: &State, call: present::Managed<'_>) -> Status {
        match self {
            Self::Single(direct) => direct.present(state, call),
            Self::Scheduled(schedule) => schedule.present(call),
        }
    }

    pub(super) fn flush(&mut self, device: bool) {
        match self {
            Self::Single(direct) => direct.flush(device),
            Self::Scheduled(schedule) => schedule.flush(),
        }
    }

    pub(super) fn join(&mut self) -> Result<()> {
        match self {
            Self::Single(direct) => direct.join(),
            Self::Scheduled(schedule) => schedule.join(),
        }
    }

    pub(super) fn supersede(&mut self) -> Result<()> {
        self.join()?;
        let direct = match self {
            Self::Single(direct) => direct.as_mut(),
            Self::Scheduled(schedule) => schedule.joined()?,
        };
        if direct.failure.is_none() {
            let _ = direct.stop(Status::ERROR_OUT_OF_DATE_KHR);
        }
        if let Some(output) = &direct.resources.direct {
            output.stop();
        }
        Ok(())
    }

    fn into_direct(self) -> Result<Direct> {
        match self {
            Self::Single(direct) => Ok(*direct),
            Self::Scheduled(schedule) => schedule.finish(),
        }
    }

    pub(super) fn retire(self, state: &State, handle: vk::SwapchainKHR) -> Result<()> {
        self.into_direct()?.retire(state, handle)
    }
}

impl Deferred for Route {
    fn retained(&self) -> bool {
        false
    }
    fn pending(&self) -> bool {
        match self {
            Self::Single(direct) => direct.pending(),
            Self::Scheduled(schedule) => schedule.pending(),
        }
    }
    fn overlap(&self) -> bool {
        false
    }
    fn complete(&mut self, timeout: u64, _: bool) -> Status {
        match self {
            Self::Single(direct) => direct.complete(timeout),
            Self::Scheduled(schedule) => schedule.resolve(timeout != 0),
        }
    }
    fn poll_spare(&mut self, poll: impl FnOnce() -> Status) -> Status {
        poll()
    }
    fn wait_overlap(&mut self, _: u64, mut poll: impl FnMut() -> Status) -> Status {
        poll()
    }
}
impl wsi::Application for Route {
    fn retired(&self) -> bool {
        false
    }
    fn release_in_ns(&mut self) -> Option<u64> {
        let now = release::now();
        let at = self.token()?.acquire_release(now)?;
        Some(at.saturating_sub(now))
    }
    fn released(&mut self, held: u64, expired: bool) {
        if let Some(token) = self.token().filter(|_| !expired) {
            token.acquire_returned(held > 0);
        }
    }
    fn observe_internal_acquire(&mut self) {}
}
