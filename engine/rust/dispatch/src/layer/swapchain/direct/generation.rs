// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Provider history is shared. Each mixed render slot owns its own destinations.
use super::{
    allocate_image, copy, loader, slot_for, Direct, Factory, Interrupt, Request, Result, FAILED,
    TIMEOUT, UNSUPPORTED,
};
use crate::backend::{Attach, Context, Provider};
use ash::vk::{self, Handle, ImageUsageFlags as Usage};
use fgvk_policy::{
    profile::{Multiplier, Resources},
    Plan,
};
mod caller;
pub(super) use caller::Caller;
mod fault;
mod live;
pub(in crate::layer) use live::Profiles;
pub(super) use live::{Finished, Live};
pub(super) mod color;
use color::Color;
use std::{io::Write, mem, path::Path, ptr, sync::Arc};

use crate::backend::{Algorithm, Options};

#[derive(Clone)]
pub(super) struct Setup {
    provider: Arc<Provider>,
    physical: vk::PhysicalDevice,
    instance: vk::Instance,
    families: vk::PFN_vkGetPhysicalDeviceQueueFamilyProperties,
    format: vk::PFN_vkGetPhysicalDeviceFormatProperties,
    instance_proc: vk::PFN_vkGetInstanceProcAddr,
    device_proc: vk::PFN_vkGetDeviceProcAddr,
    pub(super) capacity: usize,
    profiles: Option<Profiles>,
    pub(super) continuous: bool,
    pub(super) measure: bool,
}

impl Setup {
    pub(super) fn live(&self) -> bool {
        self.profiles.is_some()
    }

    /// The selected profile asks for a target rate.
    pub(super) fn target(&self) -> bool {
        self.profiles.as_ref().is_some_and(Profiles::target)
    }

    pub(super) unsafe fn new(
        instance: &loader::Instance,
        physical: vk::PhysicalDevice,
        lower: &loader::Device,
        size: Option<usize>,
        independent: bool,
        profiles: Option<Profiles>,
    ) -> Result<Option<Self>> {
        if !independent && std::env::var("FGVK_RUST_PROBE_GENERATE").as_deref() != Ok("1") {
            return Ok(None);
        }
        let capacity = match (&profiles, size) {
            (Some(p), None) => p.startup.reserved(),
            (None, Some(n)) => n - 1,
            _ => return Err(UNSUPPORTED),
        };
        let path = crate::layer::ADAPTER
            .get()
            .copied()
            .or(option_env!("FGVK_RUST_TEST_ADAPTER"))
            .ok_or(UNSUPPORTED)?;
        // SAFETY: the probe build pins its own v2 library and the parent
        // remains live until all descendants retire.
        unsafe {
            let provider = Provider::load(Path::new(path)).map_err(|_| FAILED)?;
            let instance_proc = instance.get_proc;
            let instance = instance.handle;
            // Resolve only these two physical queries. Global loader commands
            // can be unavailable through the next layer's instance resolver.
            let families = instance_proc(
                instance,
                c"vkGetPhysicalDeviceQueueFamilyProperties".as_ptr(),
            )
            .ok_or(FAILED)?;
            let format = instance_proc(instance, c"vkGetPhysicalDeviceFormatProperties".as_ptr())
                .ok_or(FAILED)?;
            Ok(Some(Self {
                provider: Arc::new(provider),
                physical,
                instance,
                families: mem::transmute::<
                    unsafe extern "system" fn(),
                    vk::PFN_vkGetPhysicalDeviceQueueFamilyProperties,
                >(families),
                format: mem::transmute::<
                    unsafe extern "system" fn(),
                    vk::PFN_vkGetPhysicalDeviceFormatProperties,
                >(format),
                instance_proc,
                device_proc: if !independent
                    && matches!(
                        std::env::var("FGVK_RUST_PROBE_FAULT").as_deref(),
                        Ok("generated-backend" | "generated-partial")
                    ) {
                    fault::install(lower)?
                } else {
                    lower.get_proc
                },
                capacity,
                profiles,
                continuous: !independent
                    && matches!(
                        std::env::var("FGVK_RUST_PROBE_FAULT").as_deref(),
                        Ok("generated-stream" | "generated-overlap")
                    ),
                measure: !independent
                    && matches!(
                        std::env::var("FGVK_RUST_PROBE_FAULT").as_deref(),
                        Ok("generated-overlap" | "generated-overlap-dll")
                    ),
            }))
        }
    }
}

#[derive(Default)]
struct Source {
    command: vk::CommandBuffer,
    fence: vk::Fence,
    pending: bool,
}

#[derive(Default)]
pub(super) struct Overlap {
    queued: u64,
    completed: u64,
    timeouts: u64,
}

impl Overlap {
    pub(super) fn report(self) {
        let _ = writeln!(
            std::io::stderr(),
            "framegen-vulkan: copies queued before batch completion={}",
            self.queued
        );
        let _ = writeln!(
            std::io::stderr(),
            "framegen-vulkan: first copies completed before batch end={} timeouts={}",
            self.completed,
            self.timeouts
        );
    }
}

// The attached provider signals one timeline value per completed output.
// History and an abandoned input advance the cursor but expose no copies.
#[derive(Clone, Copy, Default)]
struct Outputs {
    source: u64,
    count: usize,
}

impl Outputs {
    // Host pacing observes the batch. Each GPU copy waits for its own slot.
    fn ready(self) -> Result<u64> {
        self.value(self.count.checked_sub(1).ok_or(FAILED)?)
    }

    fn value(self, slot: usize) -> Result<u64> {
        if slot >= self.count {
            return Err(FAILED);
        }
        self.source.checked_add(slot as u64 + 1).ok_or(FAILED)
    }
}

#[derive(Default)]
pub(super) struct Generator {
    context: Option<Context>,
    images: Vec<vk::Image>,
    allocations: Vec<vk::DeviceMemory>,
    commands: vk::CommandPool,
    sources: [Source; super::BATCHES],
    capacity: usize,
    /// Batches whose images can be waiting for their output times.
    sets: usize,
    outputs: Outputs,
    timeline: vk::Semaphore,
    inputs: u64,
    caller_sources: u64,
    generated: u64,
    continuous: bool,
    quarantined: bool,
    release: u64,
}

pub(super) struct Generated {
    pub timeline: vk::Semaphore,
    outputs: Outputs,
    images: [vk::Image; 4],
}

impl Generated {
    pub fn ready(&self) -> Result<u64> {
        self.outputs.ready()
    }

    /// The end of the batch. One without outputs still ends its history.
    pub fn finished(&self) -> u64 {
        self.outputs.source + self.outputs.count.max(1) as u64
    }
}

pub(super) enum Previous {
    Fence(Option<vk::Fence>),
    Ring {
        pending: bool,
        release: (vk::Semaphore, u64),
    },
}

impl Generator {
    pub(super) fn snapshot(&self, set: usize) -> Generated {
        let mut images = [vk::Image::null(); 4];
        let start = 2 + set * self.capacity;
        images[..self.capacity].copy_from_slice(&self.images[start..start + self.capacity]);
        Generated {
            timeline: self.timeline,
            outputs: self.outputs,
            images,
        }
    }

    fn create(
        factory: &Factory,
        setup: &Setup,
        color: Color,
        extent: vk::Extent2D,
        resources: Resources,
    ) -> Result<Self> {
        let mut result = Self::default();
        if let Err(error) = result.allocate(factory, setup, color, extent, resources) {
            // SAFETY: no source was submitted on this unpublished exchange.
            unsafe { result.free(&factory.device) };
            return Err(error);
        }
        Ok(result)
    }

    fn allocate(
        &mut self,
        factory: &Factory,
        setup: &Setup,
        color: Color,
        extent: vk::Extent2D,
        resources: Resources,
    ) -> Result<()> {
        self.continuous = setup.continuous;
        let d = &factory.device;
        let capacity = resources.capacity();
        // SAFETY: all queries and allocations use downstream dispatch. Storage
        // owns every allocation even if a later step fails.
        unsafe {
            let mut count = 0;
            (setup.families)(setup.physical, &mut count, ptr::null_mut());
            if factory.provider_family >= count {
                return Err(UNSUPPORTED);
            }
            let mut props = vec![vk::QueueFamilyProperties::default(); count as usize];
            (setup.families)(setup.physical, &mut count, props.as_mut_ptr());
            if factory.provider_family >= count
                || !props[factory.provider_family as usize]
                    .queue_flags
                    .contains(vk::QueueFlags::COMPUTE)
            {
                return Err(UNSUPPORTED);
            }
            let exchange = color.encoding.format();
            for format in [color.format, exchange] {
                let mut props = vk::FormatProperties::default();
                (setup.format)(setup.physical, format, &mut props);
                let flags = props.optimal_tiling_features;
                let mut required =
                    vk::FormatFeatureFlags::BLIT_SRC | vk::FormatFeatureFlags::BLIT_DST;
                if format == exchange {
                    required |= vk::FormatFeatureFlags::STORAGE_IMAGE
                        | vk::FormatFeatureFlags::SAMPLED_IMAGE;
                }
                if !flags.contains(required) {
                    return Err(UNSUPPORTED);
                }
            }
            for transfer in [Usage::TRANSFER_DST, Usage::TRANSFER_SRC] {
                factory.support.check_image(
                    exchange,
                    extent,
                    1,
                    Usage::SAMPLED | Usage::STORAGE | transfer,
                )?;
            }
            let families = [factory.family, factory.provider_family];
            let mut desc = vk::ImageCreateInfo::default()
                .image_type(vk::ImageType::TYPE_2D)
                .format(exchange)
                .extent(vk::Extent3D {
                    width: extent.width,
                    height: extent.height,
                    depth: 1,
                })
                .mip_levels(1)
                .array_layers(1)
                .samples(vk::SampleCountFlags::TYPE_1);
            if families[0] != families[1] {
                desc = desc
                    .sharing_mode(vk::SharingMode::CONCURRENT)
                    .queue_family_indices(&families);
            }
            // An uncapped source on an even grid holds an output for about
            // one source interval more. Elsewhere, a deeper queue only adds
            // delay after a hitch.
            let sets = match factory.sharing {
                Some(_) if resources.target > 0 && live::even_grid() => super::BATCHES,
                Some(_) => super::SLOTS,
                None => 1,
            };
            self.capacity = capacity;
            self.sets = sets;
            for i in 0..2 + capacity * sets {
                let transfer = if i < 2 {
                    Usage::TRANSFER_DST
                } else {
                    Usage::TRANSFER_SRC
                };
                allocate_image(
                    factory,
                    &desc.usage(Usage::SAMPLED | Usage::STORAGE | transfer),
                    &mut self.images,
                    &mut self.allocations,
                )?;
            }
            self.commands = d.create_command_pool(
                &vk::CommandPoolCreateInfo::default()
                    .queue_family_index(
                        factory
                            .sharing
                            .map_or(factory.family, |[graphics, _]| graphics),
                    )
                    .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER),
                None,
            )?;
            let commands = d.allocate_command_buffers(
                &vk::CommandBufferAllocateInfo::default()
                    .command_pool(self.commands)
                    .command_buffer_count(if sets == 1 { 2 } else { sets as u32 }),
            )?;
            for (source, command) in self.sources.iter_mut().zip(commands) {
                source.command = command;
                (factory.set_data)(d.handle(), command.as_raw() as *mut _).result()?;
                source.fence = d.create_fence(&vk::FenceCreateInfo::default(), None)?;
            }
            let mut kind =
                vk::SemaphoreTypeCreateInfo::default().semaphore_type(vk::SemaphoreType::TIMELINE);
            self.timeline = d.create_semaphore(
                &vk::SemaphoreCreateInfo::default().push_next(&mut kind),
                None,
            )?;
            let mut destinations = [vk::Image::null(); 4 * super::BATCHES];
            destinations[..capacity * sets].copy_from_slice(&self.images[2..]);
            let fp16 = setup.profiles.as_ref().is_some_and(Profiles::fp16);
            let options = Options {
                encoding: color.encoding,
                shader_float16: fp16,
                allow_fp16: fp16,
                algorithm: setup
                    .profiles
                    .as_ref()
                    .map_or(Ok(Algorithm::OpticalFlow), Profiles::algorithm)?,
            };
            self.context = Some(factory.private.schedule(|queue| {
                // Only the C++ adapter can submit part of a batch.
                #[cfg(feature = "layer-probe")]
                let bridge =
                    std::env::var("FGVK_RUST_PROBE_FAULT").as_deref() == Ok("generated-partial");
                #[cfg(not(feature = "layer-probe"))]
                let bridge = false;
                let attach = if bridge {
                    Provider::attach_bridge
                } else {
                    Provider::attach_with
                };
                attach(
                    &setup.provider,
                    &Attach {
                        size: Attach::SIZE,
                        family: factory.provider_family,
                        queue,
                        instance: setup.instance,
                        physical: setup.physical,
                        device: d.handle(),
                        instance_proc: setup.instance_proc,
                        device_proc: setup.device_proc,
                        set_data: Some(factory.set_data),
                        sources: [self.images[0], self.images[1]],
                        destinations,
                        timeline: self.timeline,
                        extent,
                        capacity: capacity as u32,
                        sets: sets as u32,
                        flow: 1.0 / resources.scale,
                        performance: u32::from(resources.lighter),
                    },
                    options,
                )
            })?);
            let _ = writeln!(
                std::io::stderr(),
                "framegen-vulkan: attached encoding={:?} fp16={} lossless={} generation_queue={} separate_queue={}",
                color.encoding,
                fp16,
                matches!(options.algorithm, Algorithm::Lossless(_)),
                if factory.sharing.is_some() { "caller" } else { "private" },
                factory.private.has_compute()
            );
        }
        Ok(())
    }

    pub(super) fn count(&self) -> usize {
        if self.inputs == 0 || (!self.continuous && self.inputs.is_multiple_of(2)) {
            0
        } else {
            self.capacity
        }
    }

    fn run(
        &mut self,
        owner: &Factory,
        extent: vk::Extent2D,
        source: vk::Image,
        plan: Plan,
        fault: Option<Interrupt>,
        caller: Option<&mut Caller<'_>>,
    ) -> Result<Option<usize>> {
        let d = &owner.device;
        let mut count = plan.samples().len();
        let context = self.context.as_mut().ok_or(FAILED)?;
        let (index, signal) = context.source().ok_or(FAILED)?;
        let targets = if self.inputs == 0 {
            &self.images[..2]
        } else {
            &self.images[index..=index]
        };
        let set = caller.as_ref().map_or(0, |c| c.set);
        let slot = &mut self.sources[caller.as_ref().map_or(index, |c| c.set)];
        let command = slot.command;
        if owner.sharing.is_some() != caller.is_some() {
            return Err(FAILED);
        }
        // SAFETY: the command pool matches the selected source family.
        // Both paths order the copy after application waits, provider release
        // and previous output reads, including across alternating callers.
        unsafe {
            if slot.pending {
                d.wait_for_fences(&[slot.fence], true, TIMEOUT)?;
                d.reset_fences(&[slot.fence])?;
                slot.pending = false;
            }
            d.begin_command_buffer(
                command,
                &vk::CommandBufferBeginInfo::default()
                    .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
            )?;
            copy::source(d, command, source, targets, extent);
            d.end_command_buffer(command)?;
            let queue = caller.as_ref().map(|c| c.queue);
            let status = if fault == Some(Interrupt::SourceAllocation) {
                vk::Result::ERROR_OUT_OF_DEVICE_MEMORY
            } else if let Some(caller) = caller {
                let status = caller.source(
                    d.fp_v1_0().queue_submit,
                    command,
                    slot.fence,
                    self.timeline,
                    self.release,
                    signal,
                );
                if status == vk::Result::SUCCESS {
                    self.caller_sources += 1;
                }
                status
            } else {
                let semaphores = [self.timeline];
                let waits = [self.release];
                let signals = [signal];
                let commands = [command];
                let mut timeline = vk::TimelineSemaphoreSubmitInfo::default()
                    .wait_semaphore_values(&waits)
                    .signal_semaphore_values(&signals);
                let submit = vk::SubmitInfo::default()
                    .push_next(&mut timeline)
                    .wait_semaphores(&semaphores)
                    .wait_dst_stage_mask(&[vk::PipelineStageFlags::ALL_COMMANDS])
                    .command_buffers(&commands)
                    .signal_semaphores(&semaphores);
                crate::transport::retry_allocation(|| {
                    owner.private.submit(
                        d.fp_v1_0().queue_submit,
                        &submit,
                        slot.fence,
                        crate::private::Tag::default(),
                    )
                })
            };
            if crate::transport::allocation_error(status) {
                // Neither submit was accepted. Keep the old source cursor.
                let _ = writeln!(std::io::stderr(), "framegen-vulkan: source allocation failed before submission, presenting real frames");
                return Ok(None);
            }
            status.result()?;
            slot.pending = true;
            // The rejection probe has a single set. Set 1 is valid in a live ring.
            let inject = fault == Some(Interrupt::RejectedBatch) && self.inputs == 1;
            let set = if inject { 1 } else { set as u32 };
            let mut submit = |queue| match fault {
                Some(Interrupt::ProviderSubmit(ordinal)) => {
                    fault::reject(ordinal, || context.schedule(queue, plan, set))
                }
                _ => context.schedule(queue, plan, set),
            };
            // Never cache this caller across present calls.
            let scheduled = match queue {
                Some(queue) => submit(queue),
                None => owner.private.schedule(submit),
            };
            self.release = match scheduled {
                Err(vk::Result::ERROR_INITIALIZATION_FAILED) if inject => {
                    let released = context.abandon()?;
                    if released != signal {
                        return Err(FAILED);
                    }
                    count = 0;
                    let _ = writeln!(
                        std::io::stderr(),
                        "framegen-vulkan: rejected batch abandoned source={signal}"
                    );
                    released
                }
                Err(error)
                    if error != vk::Result::ERROR_DEVICE_LOST
                        && owner.backend.as_ref().is_some_and(Setup::live) =>
                {
                    // The source was accepted. Only the provider knows if
                    // the prepass or any outputs were submitted afterwards.
                    match context.abandon() {
                        Ok(value) if value == signal => {
                            self.release = value;
                            self.inputs += 1;
                            let _ = writeln!(std::io::stderr(), "framegen-vulkan: provider rejected before submission, abandoned source={value}");
                        }
                        Ok(_) => return Err(FAILED),
                        Err(vk::Result::ERROR_DEVICE_LOST) => {
                            return Err(vk::Result::ERROR_DEVICE_LOST)
                        }
                        Err(_) => {
                            self.quarantined = true;
                            // A partial batch has no reliable completion
                            // fence. Drain it while the caller still owns
                            // this queue. Private queues drain on retirement.
                            if let Some(queue) = queue {
                                d.queue_wait_idle(queue)?;
                            }
                            let _ = writeln!(
                                std::io::stderr(),
                                "framegen-vulkan: provider quarantined until swapchain retirement"
                            );
                        }
                    }
                    return Ok(None);
                }
                Ok(_) if inject => return Err(FAILED),
                other => other?,
            };
            self.inputs += 1;
            self.generated += count as u64;
            self.outputs = Outputs {
                source: signal,
                count,
            };
            if count != 0 && self.outputs.ready()? != self.release {
                return Err(FAILED);
            }
        }
        Ok(Some(count))
    }

    pub(super) unsafe fn free(self, d: &ash::Device) {
        // SAFETY: only after device drain, loss or unpublished setup.
        unsafe {
            if let Some(context) = self.context {
                if let Err(error) = context.close() {
                    let _ = writeln!(
                        std::io::stderr(),
                        "framegen-vulkan: provider close failed {error:?}"
                    );
                }
                let _ = writeln!(
                    std::io::stderr(),
                    "framegen-vulkan: provider inputs={} generated={} release={}",
                    self.inputs,
                    self.generated,
                    self.release
                );
            }
            if self.caller_sources != 0 {
                let _ = writeln!(
                    std::io::stderr(),
                    "framegen-vulkan: caller source copies={}",
                    self.caller_sources
                );
            }
            for source in self.sources {
                d.destroy_fence(source.fence, None);
            }
            d.destroy_command_pool(self.commands, None);
            d.destroy_semaphore(self.timeline, None);
            for image in self.images {
                d.destroy_image(image, None);
            }
            for memory in self.allocations {
                d.free_memory(memory, None);
            }
        }
    }
}

pub(super) enum Exchange {
    Scripted(Box<Generator>),
    Live(Box<Live>),
}

impl Exchange {
    pub(super) fn create(
        factory: &Factory,
        setup: &Setup,
        app: &vk::SwapchainCreateInfoKHR<'_>,
        returned: u32,
        color: Color,
    ) -> Result<Self> {
        if let Some(profiles) = &setup.profiles {
            let live = Live::new(factory, setup, profiles, app, returned, color)?;
            return Ok(Self::Live(Box::new(live)));
        }
        let multiplier = match setup.capacity {
            1 => Multiplier::Two,
            2 => Multiplier::Three,
            3 => Multiplier::Four,
            4 => Multiplier::Five,
            _ => return Err(UNSUPPORTED),
        };
        Generator::create(
            factory,
            setup,
            color,
            app.image_extent,
            Resources {
                multiplier,
                scale: 1.,
                lighter: false,
                target: 0,
            },
        )
        .map(Box::new)
        .map(Self::Scripted)
    }

    pub(super) unsafe fn drain_sources(&self, device: &ash::Device) -> Result<()> {
        for slot in &self.active().sources {
            if slot.pending {
                // SAFETY: the worker is joined. The source may have been
                // accepted even when no real copy could be submitted.
                unsafe { device.wait_for_fences(&[slot.fence], true, TIMEOUT)? };
            }
        }
        Ok(())
    }

    fn active(&self) -> &Generator {
        match self {
            Self::Scripted(g) => g,
            Self::Live(live) => live.runtime.active(),
        }
    }

    pub(super) unsafe fn free(self, d: &ash::Device) {
        // SAFETY: every context is either unused or externally drained.
        unsafe {
            match self {
                Self::Scripted(g) => g.free(d),
                Self::Live(live) => live.free(d),
            }
        }
    }
}

impl Direct {
    pub(super) fn generate(
        &mut self,
        index: u32,
        caller: Option<&mut Caller<'_>>,
    ) -> Result<usize> {
        let generator = self.resources.generator.as_mut().ok_or(FAILED)?;
        let previous = self
            .copies
            .checked_sub(1)
            .map(|i| self.resources.slots[slot_for(i)].copy);
        let source = self.resources.sources[index as usize];
        match generator {
            Exchange::Scripted(g) => g
                .run(
                    &self.owner,
                    self.extent,
                    source,
                    Plan::fixed(g.count()).map_err(|_| FAILED)?,
                    self.interrupt,
                    None,
                )?
                .ok_or(vk::Result::ERROR_OUT_OF_DEVICE_MEMORY),
            Exchange::Live(live) => {
                let fault = if matches!(
                    self.interrupt,
                    Some(Interrupt::SourceAllocation | Interrupt::ProviderSubmit(_))
                ) && self.copies >= 9
                {
                    self.interrupt.take()
                } else {
                    None
                };
                live.run(
                    &self.owner,
                    self.extent,
                    source,
                    Previous::Fence(previous),
                    fault,
                    caller,
                )
            }
        }
    }

    pub(super) fn copy_generated(
        &mut self,
        acquire: vk::PFN_vkAcquireNextImageKHR,
        handle: vk::SwapchainKHR,
        slot: usize,
        batch: Option<&Generated>,
        ends: bool,
    ) -> Result<(Request, bool)> {
        let local;
        let batch = match batch {
            Some(batch) => batch,
            None => {
                local = self
                    .resources
                    .generator
                    .as_ref()
                    .ok_or(FAILED)?
                    .active()
                    .snapshot(0);
                &local
            }
        };
        let waits = [batch.outputs.value(slot)?, 0];
        let end = batch.outputs.ready()?;
        let released = batch.timeline;
        let (copy, suboptimal) = self.prepare(acquire, handle, batch.images[slot], true)?;
        let semaphores = [released, copy.acquired];
        let commands = [copy.command];
        let compute = self.copy_lane() == super::Lane::Compute;
        let send = |release: Option<(vk::Semaphore, u64)>| {
            let (handle, value) = release.unwrap_or_default();
            let (signals, values) = ([copy.copied, handle], [0, value]);
            let count = 1 + usize::from(release.is_some());
            let mut timeline = vk::TimelineSemaphoreSubmitInfo::default()
                .wait_semaphore_values(&waits)
                .signal_semaphore_values(&values[..count]);
            let submit = vk::SubmitInfo::default()
                .push_next(&mut timeline)
                .wait_semaphores(&semaphores)
                .wait_dst_stage_mask(&[vk::PipelineStageFlags::ALL_COMMANDS; 2])
                .command_buffers(&commands)
                .signal_semaphores(&signals[..count]);
            // SAFETY: wait independently for generation and lower acquisition.
            // Only a subsequent real copy can consume the pending source job.
            crate::transport::retry_allocation(|| unsafe {
                let lower = self.owner.device.fp_v1_0().queue_submit;
                if compute {
                    // The copy fence covers the generated read. Never
                    // advance the private graphics tail on compute.
                    return self
                        .owner
                        .private
                        .untailed(true, lower, &submit, copy.fence);
                }
                self.owner.private.submit(
                    lower,
                    &submit,
                    copy.fence,
                    crate::private::Tag {
                        kind: 3,
                        lower: Some(copy.index),
                        ..Default::default()
                    },
                )
            })
        };
        // A real copy releases every generated image read before it. Without
        // one the last generated copy has to, or the next batch in this set
        // would overwrite an image that is still being read.
        if ends && compute {
            self.pool.order(super::Lane::Compute, |handle, value| {
                send(Some((handle, value)))
            })
        } else {
            send(None)
        }
        .result()?;
        // SAFETY: the timeline and the copy fence are live.
        unsafe {
            // Only the explicit measurement waits here. Observe the first
            // fence before reading the last timeline value a second time.
            if let Some(stats) = &mut self.resources.overlap {
                let device = &self.owner.device;
                if device.get_semaphore_counter_value(released)? < end {
                    stats.queued += 1;
                    if slot == 0 {
                        match device.wait_for_fences(&[copy.fence], true, 50_000_000) {
                            Ok(()) => {
                                stats.completed +=
                                    u64::from(device.get_semaphore_counter_value(released)? < end)
                            }
                            Err(vk::Result::TIMEOUT) => stats.timeouts += 1,
                            Err(e) => return Err(e),
                        }
                    }
                }
            }
        }
        self.copied(handle, copy.index, copy.copied, suboptimal)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn submitted_sets_keep_their_images_and_exact_signal_after_the_next_schedule() {
        for capacity in 1..=4 {
            let mut generator = Generator {
                capacity,
                images: (1..=2 + 3 * capacity)
                    .map(|i| vk::Image::from_raw(i as u64))
                    .collect(),
                ..Default::default()
            };
            let mut packets = Vec::new();
            for set in 0..3 {
                generator.outputs = Outputs {
                    source: 10 * set as u64 + 1,
                    count: capacity,
                };
                packets.push(generator.snapshot(set));
            }
            for (set, packet) in packets.iter().enumerate() {
                for pass in 0..capacity {
                    assert_eq!(
                        packet.images[pass].as_raw(),
                        (3 + capacity * set + pass) as u64
                    );
                    assert_eq!(packet.outputs.value(pass), Ok((10 * set + 2 + pass) as u64));
                }
                assert_eq!(packet.ready(), Ok((10 * set + 1 + capacity) as u64));
            }
        }
    }

    #[test]
    fn host_observes_the_batch_and_gpu_waits_for_each_output() {
        for count in 0..=4 {
            let outputs = Outputs {
                source: 0x1_0000_0001,
                count,
            };
            for slot in 0..count {
                assert_eq!(outputs.value(slot), Ok(0x1_0000_0002 + slot as u64));
            }
            assert_eq!(outputs.value(count), Err(FAILED));
            assert_eq!(
                outputs.ready(),
                if count == 0 {
                    Err(FAILED)
                } else {
                    Ok(0x1_0000_0001 + count as u64)
                }
            );
        }
        assert_eq!(
            Outputs {
                source: u64::MAX,
                count: 1
            }
            .value(0),
            Err(FAILED)
        );
    }
}
