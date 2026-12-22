// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! The images, copy slots and generator of one managed swapchain.
use super::{
    copy, dmabuf, generation, gpu, readback, transfers, vk, Arc, AtomicBool, Factory, Handle, Pool,
    Result, State, Status, Write, FAILED, SLOTS, UNSUPPORTED,
};
use crate::handles::Handles;
use std::ptr;

#[derive(Default)]
pub(super) struct Destination {
    pub(super) image: vk::Image,
    pub(super) copied: vk::Semaphore,
    pub(super) presented: vk::Fence,
    pub(super) pending: bool,
}

#[derive(Default)]
pub(super) struct Bridge {
    pub(super) ready: vk::Semaphore,
    pub(super) submitted: vk::Fence,
    pub(super) pending: bool,
}

#[derive(Default)]
pub(super) struct Storage {
    /// Every object below that is not in the generator.
    pub(super) handles: Handles,
    pub(super) sources: Vec<vk::Image>,
    pub(super) targets: Vec<Destination>,
    pub(super) slots: [CopySlot; SLOTS],
    pub(super) gpu: Option<gpu::Queries>,
    pub(super) transfer: Option<copy::TransferBuffer>,
    pub(super) epoch: u64,
    pub(super) stopping: Arc<AtomicBool>,
    pub(super) overlap: Option<generation::Overlap>,
    pub(super) bridges: Vec<Bridge>,
    pub(super) generator: Option<generation::Exchange>,
    pub(super) direct: Option<Arc<dmabuf::Output>>,
}

#[derive(Default)]
pub(super) struct CopySlot {
    pub(super) commands: vk::CommandPool,
    pub(super) cache: transfers::Cache,
    pub(super) command: vk::CommandBuffer,
    pub(super) acquired: vk::Semaphore,
    pub(super) copy: vk::Fence,
    pub(super) ready: vk::Fence,
    pub(super) readback: Option<readback::Readback>,
    pub(super) generated: bool,
}

impl CopySlot {
    pub(super) fn allocate(
        &mut self,
        handles: &mut Handles,
        factory: &Factory,
        app: &vk::SwapchainCreateInfoKHR<'_>,
    ) -> Result<()> {
        let device = &factory.device;
        if !factory.independent && app.image_usage.contains(vk::ImageUsageFlags::TRANSFER_SRC) {
            self.readback
                .get_or_insert_default()
                .allocate(handles, factory, app)?;
        }
        // SAFETY: a live device and its own pool.
        unsafe {
            self.commands = handles.commands(
                device,
                &vk::CommandPoolCreateInfo::default().queue_family_index(factory.family),
            )?;
            self.command = device.allocate_command_buffers(
                &vk::CommandBufferAllocateInfo::default()
                    .command_pool(self.commands)
                    .command_buffer_count(1),
            )?[0];
            (factory.set_data)(device.handle(), self.command.as_raw() as *mut _).result()?;
            self.acquired = handles.semaphore(device)?;
            self.ready = handles.fence(device)?;
            self.copy = handles.fence(device)?;
        }
        Ok(())
    }
}

impl Storage {
    pub(super) fn allocate(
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
                    &mut self.handles,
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
            slot.allocate(&mut self.handles, factory, app)?;
        }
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
                target.copied = self.handles.semaphore(device)?;
                target.presented = self.handles.fence(device)?;
            }
            if factory.independent {
                self.bridges
                    .try_reserve_exact(factory.source_count(app) as usize)
                    .map_err(|_| Status::ERROR_OUT_OF_HOST_MEMORY)?;
            }
            for _ in 0..factory.source_count(app) {
                let image = self.handles.image(device, &factory.memory, &desc)?;
                self.sources.push(image);
                if factory.independent {
                    self.bridges.push(Bridge {
                        ready: self.handles.semaphore(device)?,
                        submitted: self.handles.fence(device)?,
                        ..Default::default()
                    });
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

    pub(super) unsafe fn free(self, device: &ash::Device, pool: Arc<Pool>) {
        // SAFETY: the caller has established completion or no use. Null handles
        // from partial setup are legal destroy arguments.
        unsafe {
            if let Some(generator) = self.generator {
                if let Some(stats) = self.overlap {
                    stats.report();
                }
                generator.free(device);
            }
            self.handles.free(device);
            Arc::into_inner(pool)
                .expect("exclusive retired pool")
                .retire();
        }
    }
}
