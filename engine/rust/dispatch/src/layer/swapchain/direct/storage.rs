// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! The images, copy slots and generator of one managed swapchain.
use super::{
    copy, dmabuf, generation, gpu, readback, support, transfers, vk, Arc, AtomicBool, Factory,
    Handle, Pool, Result, State, Status, FAILED, SLOTS, UNSUPPORTED,
};
use crate::handles::Handles;
use std::ptr;

// Only application-visible images can also be accessed by an upload queue.
// The private output images retain the narrower sharing list for their route.
fn source_families(route: Option<&[u32]>, application: &[u32]) -> Result<Option<Vec<u32>>> {
    let Some(route) = route else {
        return Ok(None);
    };
    let mut families = Vec::new();
    families
        .try_reserve_exact(route.len() + application.len())
        .map_err(|_| Status::ERROR_OUT_OF_HOST_MEMORY)?;
    families.extend_from_slice(route);
    for &family in application {
        if !families.contains(&family) {
            families.push(family);
        }
    }
    Ok(Some(families))
}

#[test]
fn game_can_upload_on_a_family_outside_the_worker_route() {
    let game = [0, 1, 0, 1];
    let families = source_families(Some(&[0, 2, 4]), &game).unwrap();
    assert_eq!(families.unwrap(), [0, 2, 4, 1]);
    assert_eq!(source_families(None, &game).unwrap(), None);
}

/// One plain picture that all of these queue families use.
pub(super) fn image(
    format: vk::Format,
    extent: vk::Extent2D,
    families: Option<&[u32]>,
) -> vk::ImageCreateInfo<'_> {
    let info = vk::ImageCreateInfo::default()
        .image_type(vk::ImageType::TYPE_2D)
        .format(format)
        .extent(extent.into())
        .mip_levels(1)
        .array_layers(1)
        .samples(vk::SampleCountFlags::TYPE_1);
    match families {
        Some(families) => info
            .sharing_mode(vk::SharingMode::CONCURRENT)
            .queue_family_indices(families),
        None => info,
    }
}

#[derive(Default)]
pub(super) struct Destination {
    pub(super) image: vk::Image,
    pub(super) copied: vk::Semaphore,
    pub(super) finish: Option<Transition>,
    pub(super) presented: vk::Fence,
    pub(super) pending: bool,
}

/// Mesa can need compute work to prepare an image for display. Keep the
/// presentation barrier on the presenting queue for dedicated transfers.
pub(super) struct Transition {
    pub(super) command: vk::CommandBuffer,
    pub(super) ready: vk::Semaphore,
}

impl Transition {
    fn record(
        handles: &mut Handles,
        factory: &Factory,
        pool: vk::CommandPool,
        image: vk::Image,
    ) -> Result<Self> {
        let device = &factory.device;
        // SAFETY: the pool belongs to the presenting family. The lower image
        // and both semaphores are reused only after its presentation retires.
        unsafe {
            let command = device.allocate_command_buffers(
                &vk::CommandBufferAllocateInfo::default()
                    .command_pool(pool)
                    .command_buffer_count(1),
            )?[0];
            (factory.set_data)(device.handle(), command.as_raw() as *mut _).result()?;
            device.begin_command_buffer(command, &vk::CommandBufferBeginInfo::default())?;
            device.cmd_pipeline_barrier(
                command,
                vk::PipelineStageFlags::ALL_COMMANDS,
                vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &[copy::presentation_transition(image)],
            );
            device.end_command_buffer(command)?;
            Ok(Self {
                command,
                ready: handles.semaphore(device)?,
            })
        }
    }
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
    pub(super) first: Option<Arc<super::first::First>>,
    pub(super) slots: [CopySlot; SLOTS],
    pub(super) gpu: Option<gpu::Queries>,
    pub(super) transfer: Option<copy::Transfer>,
    transfer_format: vk::Format,
    pub(super) epoch: u64,
    pub(super) stopping: Arc<AtomicBool>,
    pub(super) draining: Arc<AtomicBool>,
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
    /// Zero-based ordinal of the output, including outputs without a copy.
    pub(super) ordinal: u64,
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
                &vk::CommandPoolCreateInfo::default().queue_family_index(factory.families.copy()),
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

impl Factory {
    /// Only the private output worker uses the shared scratch buffer.
    pub(super) fn buffered_copy(&self) -> bool {
        self.split().is_some()
            && self
                .backend
                .as_ref()
                .and_then(generation::Setup::buffer_copy)
                .unwrap_or_else(|| {
                    !self.families.separate_copy() && self.support.proprietary_nvidia()
                })
    }
}

impl Storage {
    pub(super) fn allocate(
        &mut self,
        factory: &Factory,
        state: &State,
        handle: vk::SwapchainKHR,
        app: &vk::SwapchainCreateInfoKHR<'_>,
        pool: &mut Arc<Pool>,
    ) -> Result<()> {
        let device = &factory.device;
        if factory.split().is_some() {
            self.transfer = Some(self.transfer(factory, app)?);
        }
        for slot in &mut self.slots {
            slot.allocate(&mut self.handles, factory, app)?;
        }
        // Every allocation is recorded at once, including those of a partial
        // setup. On error the factory calls free before rollback.
        let finish_pool =
            if factory.families.separate_copy() && !factory.support.proprietary_nvidia() {
                debug_assert!(self.slots.iter().all(|slot| slot.readback.is_none()));
                log!(
                    "framegen-vulkan: display transition on compute={} after copy={}",
                    factory.compute,
                    factory.families.copy()
                );
                // SAFETY: the swapchain includes this private compute queue family.
                Some(unsafe {
                    self.handles.commands(
                        device,
                        &vk::CommandPoolCreateInfo::default().queue_family_index(factory.compute),
                    )?
                })
            } else {
                None
            };
        for image in self.lower_images(factory, state, handle, app)? {
            // SAFETY: a live device. The handles keep both objects.
            let (copied, presented) =
                unsafe { (self.handles.semaphore(device)?, self.handles.fence(device)?) };
            let finish = finish_pool
                .map(|pool| Transition::record(&mut self.handles, factory, pool, image))
                .transpose()?;
            self.targets.push(Destination {
                image,
                finish,
                copied,
                presented,
                pending: false,
            });
        }
        if let Some(display) = &factory.display {
            let families = source_families(factory.split(), &factory.application_families)?
                .ok_or(UNSUPPORTED)?;
            let images =
                display.images(factory, app, &families, pool.count(), &mut self.handles)?;
            self.sources = images.sources.iter().map(|s| s.output.image).collect();
            Arc::get_mut(pool)
                .expect("pool is private before publication")
                .crossing = Some(images);
        } else {
            self.source_images(factory, app, pool.count())?;
        }
        if let Some(setup) = &factory.backend {
            self.overlap = setup.measure.then(generation::Overlap::default);
            let color =
                generation::color::Color::classify(app, state.origins.wine_wayland(app.surface))?;
            self.first = super::first::First::create(factory, state, handle, self)?;
            self.generator = Some(generation::Exchange::create(
                factory,
                setup,
                app,
                color,
                self.first.clone().filter(|_| factory.uses.draws),
            )?);
        }
        Ok(())
    }

    fn transfer(
        &mut self,
        factory: &Factory,
        app: &vk::SwapchainCreateInfoKHR<'_>,
    ) -> Result<copy::Transfer> {
        self.transfer_format = app.image_format;
        if !factory.buffered_copy() {
            return Ok(copy::Transfer::Image);
        }
        // SAFETY: both output kinds use this swapchain's format, extent
        // and one private copy queue. Storage owns rollback and retirement.
        let buffer = unsafe {
            copy::TransferBuffer::create(
                &mut self.handles,
                &factory.device,
                &factory.memory,
                app.image_format,
                app.image_extent,
            )?
        };
        Ok(copy::Transfer::Buffer(buffer))
    }

    /// Only mixed output uses a transfer buffer. Report it when the first
    /// packet hands the swapchain to the worker, once per used swapchain.
    pub(super) fn report_transfer(&self, extent: vk::Extent2D) {
        if let Some(transfer) = &self.transfer {
            log!(
                "framegen-vulkan: compute output transfer format={:?} width={} height={} bytes={}",
                self.transfer_format,
                extent.width,
                extent.height,
                transfer.size()
            );
        }
    }

    /// The images that reach the display.
    fn lower_images(
        &mut self,
        factory: &Factory,
        state: &State,
        handle: vk::SwapchainKHR,
        app: &vk::SwapchainCreateInfoKHR<'_>,
    ) -> Result<Vec<vk::Image>> {
        let device = &factory.device;
        let mut count = 0;
        // SAFETY: the driver just created this swapchain. The array holds the
        // count that it is given.
        let lower = unsafe {
            let enumerate = factory
                .display
                .as_ref()
                .map_or(state.enumerate, |d| d.wsi.get_swapchain_images_khr);
            enumerate(device.handle(), handle, &mut count, ptr::null_mut()).result()?;
            if count < app.min_image_count || count > 64 {
                return Err(UNSUPPORTED);
            }
            let mut lower = vec![vk::Image::null(); count as usize];
            enumerate(device.handle(), handle, &mut count, lower.as_mut_ptr()).result()?;
            lower
        };
        if lower.len() != count as usize || lower.contains(&vk::Image::null()) {
            return Err(FAILED);
        }
        let Some(claim) = &factory.claim else {
            return Ok(lower);
        };
        // The driver's images only back its handle. Present these.
        let setup = dmabuf::Setup {
            device,
            get_proc: factory.get_proc,
            memory: &factory.memory,
            format: app.image_format,
            extent: app.image_extent,
            count: lower.len(),
            modifiers: &claim.modifiers,
        };
        // SAFETY: a transport exists only if the device enabled its extensions.
        // The device outlives this swapchain.
        let output = unsafe { dmabuf::Output::create(&claim.transport, &setup)? };
        let images = output.images().collect();
        state.outputs.insert(handle, output.clone());
        self.direct = Some(output);
        Ok(images)
    }

    /// The images that the application draws into.
    fn source_images(
        &mut self,
        factory: &Factory,
        app: &vk::SwapchainCreateInfoKHR<'_>,
        count: u32,
    ) -> Result<()> {
        let device = &factory.device;
        // The application may view the images in every format of its list.
        // SAFETY: the creation chain lives until the swapchain is published.
        let formats = unsafe { support::view_formats(app) };
        let flags = support::image_flags(app);
        let mut list = vk::ImageFormatListCreateInfo::default().view_formats(formats);
        let families = source_families(factory.split(), &factory.application_families)?;
        let desc = image(app.image_format, app.image_extent, families.as_deref())
            .flags(flags)
            .usage(app.image_usage | vk::ImageUsageFlags::TRANSFER_SRC);
        let desc = if flags.is_empty() {
            desc
        } else {
            desc.push_next(&mut list)
        };
        if factory.independent {
            self.bridges
                .try_reserve_exact(count as usize)
                .map_err(|_| Status::ERROR_OUT_OF_HOST_MEMORY)?;
        }
        for _ in 0..count {
            // SAFETY: a live device, and a description that the factory
            // checked against it. The handles keep all objects.
            unsafe {
                let image = self.handles.image(device, &factory.memory, &desc)?;
                self.sources.push(image);
                if factory.independent {
                    self.bridges.push(Bridge {
                        ready: self.handles.semaphore(device)?,
                        submitted: self.handles.fence(device)?,
                        pending: false,
                    });
                }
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
