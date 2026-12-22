// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Single-set attached exchange for the controlled headless client.
use super::{
    allocate_image, copy, loader, slot_for, Direct, Factory, Interrupt, Request, Result, FAILED,
    TIMEOUT, UNSUPPORTED,
};
use crate::backend::{Attach, Context, Provider};
use ash::vk::{self, Handle, ImageUsageFlags as Usage};
use fgvk_policy::Plan;
use std::{io::Write, mem, path::Path, ptr, sync::Arc};

const FORMAT: vk::Format = vk::Format::R8G8B8A8_UNORM;

pub(super) struct Setup {
    provider: Arc<Provider>,
    physical: vk::PhysicalDevice,
    instance: vk::Instance,
    families: vk::PFN_vkGetPhysicalDeviceQueueFamilyProperties,
    format: vk::PFN_vkGetPhysicalDeviceFormatProperties,
    instance_proc: vk::PFN_vkGetInstanceProcAddr,
    device_proc: vk::PFN_vkGetDeviceProcAddr,
    capacity: usize,
    pub(super) continuous: bool,
}

impl Setup {
    pub(super) unsafe fn new(
        instance: &loader::Instance,
        physical: vk::PhysicalDevice,
        lower: &loader::Device,
        size: Option<usize>,
    ) -> Result<Option<Self>> {
        if std::env::var("FGVK_RUST_PROBE_GENERATE").as_deref() != Ok("1") {
            return Ok(None);
        }
        let capacity = size.ok_or(UNSUPPORTED)? - 1;
        let path = option_env!("FGVK_RUST_TEST_ADAPTER").ok_or(UNSUPPORTED)?;
        // SAFETY: the probe build pins its own v1 library and the parent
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
                device_proc: lower.get_proc,
                capacity,
                continuous: std::env::var("FGVK_RUST_PROBE_FAULT").as_deref()
                    == Ok("generated-stream"),
            }))
        }
    }
}

#[derive(Default)]
pub(super) struct Generator {
    context: Option<Context>,
    images: Vec<vk::Image>,
    commands: vk::CommandPool,
    command: vk::CommandBuffer,
    timeline: vk::Semaphore,
    inputs: u64,
    generated: u64,
    continuous: bool,
    release: u64,
}

impl Generator {
    pub(super) fn allocate(
        &mut self,
        factory: &Factory,
        setup: &Setup,
        app: &vk::SwapchainCreateInfoKHR<'_>,
        allocations: &mut Vec<vk::DeviceMemory>,
    ) -> Result<()> {
        self.continuous = setup.continuous;
        let d = &factory.device;
        let extent = app.image_extent;
        // SAFETY: all queries and allocations use downstream dispatch. Storage
        // owns every allocation even if a later step fails.
        unsafe {
            let mut count = 0;
            (setup.families)(setup.physical, &mut count, ptr::null_mut());
            if factory.family >= count {
                return Err(UNSUPPORTED);
            }
            let mut props = vec![vk::QueueFamilyProperties::default(); count as usize];
            (setup.families)(setup.physical, &mut count, props.as_mut_ptr());
            if factory.family >= count
                || !props[factory.family as usize]
                    .queue_flags
                    .contains(vk::QueueFlags::COMPUTE)
            {
                return Err(UNSUPPORTED);
            }
            for format in [app.image_format, FORMAT] {
                let mut props = vk::FormatProperties::default();
                (setup.format)(setup.physical, format, &mut props);
                let flags = props.optimal_tiling_features;
                if !flags
                    .contains(vk::FormatFeatureFlags::BLIT_SRC | vk::FormatFeatureFlags::BLIT_DST)
                {
                    return Err(UNSUPPORTED);
                }
            }
            let desc = vk::ImageCreateInfo::default()
                .image_type(vk::ImageType::TYPE_2D)
                .format(FORMAT)
                .extent(vk::Extent3D {
                    width: extent.width,
                    height: extent.height,
                    depth: 1,
                })
                .mip_levels(1)
                .array_layers(1)
                .samples(vk::SampleCountFlags::TYPE_1);
            for i in 0..2 + setup.capacity {
                let transfer = if i < 2 {
                    Usage::TRANSFER_DST
                } else {
                    Usage::TRANSFER_SRC
                };
                allocate_image(
                    factory,
                    &desc.usage(Usage::SAMPLED | Usage::STORAGE | transfer),
                    &mut self.images,
                    allocations,
                )?;
            }
            self.commands = d.create_command_pool(
                &vk::CommandPoolCreateInfo::default().queue_family_index(factory.family),
                None,
            )?;
            self.command = d.allocate_command_buffers(
                &vk::CommandBufferAllocateInfo::default()
                    .command_pool(self.commands)
                    .command_buffer_count(1),
            )?[0];
            (factory.set_data)(d.handle(), self.command.as_raw() as *mut _).result()?;
            let mut kind =
                vk::SemaphoreTypeCreateInfo::default().semaphore_type(vk::SemaphoreType::TIMELINE);
            self.timeline = d.create_semaphore(
                &vk::SemaphoreCreateInfo::default().push_next(&mut kind),
                None,
            )?;
            let mut destinations = [vk::Image::null(); 12];
            destinations[..setup.capacity].copy_from_slice(&self.images[2..]);
            self.context = Some(setup.provider.attach(&Attach {
                size: Attach::SIZE,
                family: factory.family,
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
                capacity: setup.capacity as u32,
                sets: 1,
                flow: 1.0,
                performance: 0,
            })?);
        }
        Ok(())
    }

    pub(super) fn count(&self) -> usize {
        if self.inputs == 0 || (!self.continuous && self.inputs.is_multiple_of(2)) {
            0
        } else {
            self.images.len() - 2
        }
    }

    fn run(
        &mut self,
        owner: &Factory,
        extent: vk::Extent2D,
        source: vk::Image,
        reject: bool,
    ) -> Result<usize> {
        let d = &owner.device;
        let plan = Plan::fixed(self.count()).map_err(|_| FAILED)?;
        let mut count = plan.samples().len();
        let context = self.context.as_mut().ok_or(FAILED)?;
        let (index, signal) = context.source().ok_or(FAILED)?;
        let targets = if self.inputs == 0 {
            &self.images[..2]
        } else {
            &self.images[index..=index]
        };
        // SAFETY: the previous real-copy fence covers all preceding reads of
        // this set. The source's render wait has already completed on this queue.
        unsafe {
            d.reset_command_pool(self.commands, vk::CommandPoolResetFlags::empty())?;
            d.begin_command_buffer(self.command, &vk::CommandBufferBeginInfo::default())?;
            for &target in targets {
                copy::transfer(
                    d,
                    self.command,
                    source,
                    target,
                    extent,
                    copy::Destination::Exchange,
                    true,
                );
            }
            d.end_command_buffer(self.command)?;
            let semaphores = [self.timeline];
            let waits = [self.release];
            let signals = [signal];
            let commands = [self.command];
            let mut timeline = vk::TimelineSemaphoreSubmitInfo::default()
                .wait_semaphore_values(&waits)
                .signal_semaphore_values(&signals);
            let submit = vk::SubmitInfo::default()
                .push_next(&mut timeline)
                .wait_semaphores(&semaphores)
                .wait_dst_stage_mask(&[vk::PipelineStageFlags::ALL_COMMANDS])
                .command_buffers(&commands)
                .signal_semaphores(&semaphores);
            owner
                .private
                .untailed(false, d.fp_v1_0().queue_submit, &submit, vk::Fence::null())
                .result()?;
            // Set 1 is outside this single-set context. Only this specific
            // pre-submit rejection proves no provider work was accepted.
            let set = u32::from(reject && self.inputs == 1);
            let scheduled = owner
                .private
                .schedule(|queue| context.schedule(queue, plan, set));
            self.release = match scheduled {
                Err(vk::Result::ERROR_INITIALIZATION_FAILED) if set == 1 => {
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
                Ok(_) if set != 0 => return Err(FAILED),
                other => other?,
            };
            self.inputs += 1;
            self.generated += count as u64;
            let releases = [self.release];
            d.wait_semaphores(
                &vk::SemaphoreWaitInfo::default()
                    .semaphores(&semaphores)
                    .values(&releases),
                TIMEOUT,
            )?;
            if d.get_semaphore_counter_value(self.timeline)? != self.release {
                return Err(FAILED);
            }
        }
        Ok(count)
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
            d.destroy_command_pool(self.commands, None);
            d.destroy_semaphore(self.timeline, None);
            for image in self.images {
                d.destroy_image(image, None);
            }
        }
    }
}

impl Direct {
    pub(super) fn generate(&mut self, index: u32) -> Result<usize> {
        let generator = self.resources.generator.as_mut().ok_or(FAILED)?;
        if self.copies > 0 {
            let previous = &self.resources.slots[slot_for(self.copies - 1)];
            // SAFETY: this is the most recent real copy on the private queue.
            unsafe {
                self.owner
                    .device
                    .wait_for_fences(&[previous.copy], true, TIMEOUT)?
            };
        }
        generator.run(
            &self.owner,
            self.extent,
            self.resources.sources[index as usize],
            self.interrupt == Some(Interrupt::RejectedBatch),
        )
    }

    pub(super) fn copy_generated(
        &mut self,
        acquire: vk::PFN_vkAcquireNextImageKHR,
        handle: vk::SwapchainKHR,
        slot: usize,
    ) -> Result<(Request, bool)> {
        let generator = self.resources.generator.as_ref().ok_or(FAILED)?;
        let waits = [generator.release, 0];
        let released = generator.timeline;
        let (copy, suboptimal) = self.prepare(acquire, handle, generator.images[slot + 2], true)?;
        let semaphores = [released, copy.acquired];
        let commands = [copy.command];
        let signals = [copy.copied];
        let mut timeline = vk::TimelineSemaphoreSubmitInfo::default()
            .wait_semaphore_values(&waits)
            .signal_semaphore_values(&[0]);
        let submit = vk::SubmitInfo::default()
            .push_next(&mut timeline)
            .wait_semaphores(&semaphores)
            .wait_dst_stage_mask(&[vk::PipelineStageFlags::ALL_COMMANDS; 2])
            .command_buffers(&commands)
            .signal_semaphores(&signals);
        // SAFETY: wait independently for generation and lower acquisition.
        // Only the subsequent real copy can consume the pending source job.
        unsafe {
            self.owner
                .private
                .untailed(
                    false,
                    self.owner.device.fp_v1_0().queue_submit,
                    &submit,
                    copy.fence,
                )
                .result()?;
        }
        self.copied(handle, copy.index, copy.copied, suboptimal)
    }
}
