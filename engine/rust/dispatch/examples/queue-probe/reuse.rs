// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! Run the image transport against offscreen images and check every byte.
use ash::vk::{
    self, AccessFlags as Access, ImageLayout as Layout, PipelineStageFlags as Stage,
    Result as Status,
};
use fgvk_dispatch::{
    copy::{self, Destination},
    images::Lane,
    layout::Layouts,
    private::{Private, Timeline},
    transport::{Commands, CopyTarget, Pool},
};
use std::{slice, sync::Arc};

const SIZE: u32 = 64;
const EXTENT: vk::Extent3D = vk::Extent3D {
    width: SIZE,
    height: SIZE,
    depth: 1,
};
const BYTES: usize = (SIZE * SIZE * 4) as usize;
const LANES: [Lane; 3] = [Lane::Private, Lane::Compute, Lane::Call];
type Result<T> = std::result::Result<T, Status>;

// Retain even partially constructed resources until the device has drained.
struct Scratch<'a> {
    device: &'a ash::Device,
    properties: vk::PhysicalDeviceMemoryProperties,
    families: [u32; 2],
    pools: Vec<vk::CommandPool>,
    images: Vec<vk::Image>,
    buffers: Vec<vk::Buffer>,
    transfer: Option<copy::TransferBuffer>,
    allocations: Vec<vk::DeviceMemory>,
    semaphores: Vec<vk::Semaphore>,
    fences: Vec<vk::Fence>,
    results: Vec<(vk::DeviceMemory, [u8; 4])>,
}

impl Scratch<'_> {
    fn allocate(
        &mut self,
        req: vk::MemoryRequirements,
        flags: vk::MemoryPropertyFlags,
    ) -> Result<vk::DeviceMemory> {
        let index = (0..self.properties.memory_type_count)
            .find(|&i| {
                req.memory_type_bits & (1 << i) != 0
                    && self.properties.memory_types[i as usize]
                        .property_flags
                        .contains(flags)
            })
            .ok_or(Status::ERROR_FEATURE_NOT_PRESENT)?;
        let info = vk::MemoryAllocateInfo::default()
            .allocation_size(req.size)
            .memory_type_index(index);
        // SAFETY: the memory type matches the resource's requirements.
        let memory = unsafe { self.device.allocate_memory(&info, None)? };
        self.allocations.push(memory);
        Ok(memory)
    }

    fn image(&mut self) -> Result<vk::Image> {
        let info = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .extent(EXTENT)
            .format(vk::Format::R8G8B8A8_UNORM)
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::OPTIMAL)
            .usage(vk::ImageUsageFlags::TRANSFER_SRC | vk::ImageUsageFlags::TRANSFER_DST)
            .sharing_mode(vk::SharingMode::CONCURRENT)
            .queue_family_indices(&self.families);
        // SAFETY: both distinct families were created on this device.
        unsafe {
            let image = self.device.create_image(&info, None)?;
            self.images.push(image);
            let memory = self.allocate(
                self.device.get_image_memory_requirements(image),
                vk::MemoryPropertyFlags::DEVICE_LOCAL,
            )?;
            self.device.bind_image_memory(image, memory, 0)?;
            Ok(image)
        }
    }

    fn readback(&mut self, expected: [u8; 4]) -> Result<vk::Buffer> {
        let info = vk::BufferCreateInfo::default()
            .size(BYTES as u64)
            .usage(vk::BufferUsageFlags::TRANSFER_DST);
        // SAFETY: this buffer is used by only one copy queue, once.
        unsafe {
            let buffer = self.device.create_buffer(&info, None)?;
            self.buffers.push(buffer);
            let memory = self.allocate(
                self.device.get_buffer_memory_requirements(buffer),
                vk::MemoryPropertyFlags::HOST_COHERENT | vk::MemoryPropertyFlags::HOST_VISIBLE,
            )?;
            self.device.bind_buffer_memory(buffer, memory, 0)?;
            self.results.push((memory, expected));
            Ok(buffer)
        }
    }

    fn semaphore(&mut self) -> Result<vk::Semaphore> {
        // SAFETY: ordinary binary semaphore, retained until after device idle.
        let handle = unsafe {
            self.device
                .create_semaphore(&vk::SemaphoreCreateInfo::default(), None)?
        };
        self.semaphores.push(handle);
        Ok(handle)
    }

    fn command(&mut self, compute: bool) -> Result<vk::CommandBuffer> {
        let family = self.families[usize::from(compute)];
        let pool_info = vk::CommandPoolCreateInfo::default().queue_family_index(family);
        // SAFETY: fresh pool for this single command on a requested family.
        unsafe {
            let pool = self.device.create_command_pool(&pool_info, None)?;
            self.pools.push(pool);
            let info = vk::CommandBufferAllocateInfo::default()
                .command_pool(pool)
                .command_buffer_count(1);
            let command = self.device.allocate_command_buffers(&info)?[0];
            self.device.begin_command_buffer(
                command,
                &vk::CommandBufferBeginInfo::default()
                    .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
            )?;
            Ok(command)
        }
    }

    fn paint(
        &mut self,
        layouts: &Layouts,
        source: vk::Image,
        color: [u8; 4],
        initial: bool,
    ) -> Result<vk::CommandBuffer> {
        let command = self.command(false)?;
        let range = vk::ImageSubresourceRange::default()
            .aspect_mask(vk::ImageAspectFlags::COLOR)
            .level_count(1)
            .layer_count(1);
        let before = vk::ImageMemoryBarrier::default()
            .image(source)
            .subresource_range(range)
            .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .old_layout(if initial {
                Layout::UNDEFINED
            } else {
                Layout::PRESENT_SRC_KHR
            })
            .new_layout(Layout::TRANSFER_DST_OPTIMAL)
            .dst_access_mask(Access::TRANSFER_WRITE);
        let after = before
            .old_layout(Layout::TRANSFER_DST_OPTIMAL)
            .new_layout(Layout::PRESENT_SRC_KHR)
            .src_access_mask(Access::TRANSFER_WRITE)
            .dst_access_mask(Access::empty());
        let clear = vk::ClearColorValue {
            float32: color.map(|v| f32::from(v) / 255.0),
        };
        // SAFETY: acquire orders the previous copy before this clear.
        unsafe {
            layouts.barriers(&[before], |translated| {
                self.device.cmd_pipeline_barrier(
                    command,
                    Stage::TRANSFER,
                    Stage::TRANSFER,
                    vk::DependencyFlags::empty(),
                    &[],
                    &[],
                    translated,
                )
            })?;
            self.device.cmd_clear_color_image(
                command,
                source,
                Layout::TRANSFER_DST_OPTIMAL,
                &clear,
                &[range],
            );
            layouts.barriers(&[after], |translated| {
                self.device.cmd_pipeline_barrier(
                    command,
                    Stage::TRANSFER,
                    Stage::BOTTOM_OF_PIPE,
                    vk::DependencyFlags::empty(),
                    &[],
                    &[],
                    translated,
                )
            })?;
            self.device.end_command_buffer(command)?;
        }
        Ok(command)
    }

    fn record(&mut self, source: vk::Image, expected: [u8; 4], lane: Lane) -> Result<CopyTarget> {
        let image = self.image()?;
        let buffer = self.readback(expected)?;
        let command = self.command(lane == Lane::Compute)?;
        let region = vk::BufferImageCopy::default()
            .image_extent(EXTENT)
            .image_subresource(
                vk::ImageSubresourceLayers::default()
                    .aspect_mask(vk::ImageAspectFlags::COLOR)
                    .layer_count(1),
            );
        let barrier = vk::MemoryBarrier::default()
            .src_access_mask(Access::TRANSFER_WRITE)
            .dst_access_mask(Access::HOST_READ);
        // SAFETY: fresh target and output buffer, and one complete source
        // image. The lower image is retained in transfer-source layout.
        unsafe {
            // Both compute turns use the same scratch with different colors.
            // Keep the graphics turns as direct image-copy controls.
            let extent = vk::Extent2D {
                width: SIZE,
                height: SIZE,
            };
            let method = if lane == Lane::Compute {
                if self.transfer.is_none() {
                    self.transfer = Some(copy::TransferBuffer::create(
                        self.device,
                        &self.properties,
                        vk::Format::R8G8B8A8_UNORM,
                        extent,
                    )?);
                }
                copy::Method::Buffered(self.transfer.as_ref().unwrap())
            } else {
                copy::Method::Image
            };
            copy::transfer(
                self.device,
                command,
                source,
                image,
                extent,
                Destination::Readback,
                method,
            );
            self.device.cmd_copy_image_to_buffer(
                command,
                image,
                Layout::TRANSFER_SRC_OPTIMAL,
                buffer,
                &[region],
            );
            self.device.cmd_pipeline_barrier(
                command,
                Stage::TRANSFER,
                Stage::HOST,
                vk::DependencyFlags::empty(),
                &[barrier],
                &[],
                &[],
            );
            self.device.end_command_buffer(command)?;
            let fence = self
                .device
                .create_fence(&vk::FenceCreateInfo::default(), None)?;
            self.fences.push(fence);
            Ok(CopyTarget {
                index: (self.results.len() - 1) as u32,
                command,
                fence,
                acquired: self.semaphore()?,
                copied: self.semaphore()?,
            })
        }
    }

    fn exercise(&mut self, pool: &Arc<Pool>, application: vk::Queue) -> Result<()> {
        let source = self.image()?;
        let layouts = Arc::new(Layouts::default());
        let _tracking = layouts.track(&[source])?;
        let mut held = None;
        for (turn, lane) in LANES.into_iter().cycle().take(6).enumerate() {
            let v = turn as u8 + 1;
            let color = [v & 1, (v >> 1) & 1, (v >> 2) & 1, 1].map(|bit| bit * 255);
            let ready = self.semaphore()?;
            let rendered = self.semaphore()?;
            let paint = self.paint(&layouts, source, color, turn == 0)?;
            let target = self.record(source, color, lane)?;
            // SAFETY: all waits have one producer and one consumer. Every
            // binary semaphore and command buffer is unique to this turn.
            unsafe {
                let acquired = pool.acquire(0, ready, vk::Fence::null(), false)?;
                if acquired.index != 0 {
                    return Err(Status::ERROR_UNKNOWN);
                }
                if turn == 0 {
                    let parked = self.semaphore()?;
                    let index = pool.acquire(0, parked, vk::Fence::null(), false)?.index;
                    held = Some((index, parked));
                }
                let signals = [rendered, target.acquired];
                let request = vk::SubmitInfo::default()
                    .wait_semaphores(slice::from_ref(&ready))
                    .wait_dst_stage_mask(&[Stage::ALL_COMMANDS])
                    .command_buffers(slice::from_ref(&paint))
                    .signal_semaphores(&signals);
                self.device
                    .queue_submit(application, &[request], vk::Fence::null())?;
                pool.present(acquired.index)?
                    .copy(lane, &[rendered], target)
                    .result()?;
            }
        }
        let (index, parked) = held.unwrap();
        // SAFETY: the second index was acquired once and never used.
        unsafe {
            pool.present(index)?
                .release(&[parked], vk::Fence::null())
                .result()
        }
    }

    fn verify(&self, pool: &Pool) -> Result<()> {
        // SAFETY: only called after device idle and a transfer-to-host barrier.
        unsafe {
            for &fence in &self.fences {
                if !self.device.get_fence_status(fence)? {
                    return Err(Status::NOT_READY);
                }
            }
            for lane in LANES {
                let (handle, value) = pool.submitted(lane).ok_or(Status::ERROR_UNKNOWN)?;
                let expected = if lane == Lane::Private { 3 } else { 2 };
                if value != expected || self.device.get_semaphore_counter_value(handle)? != expected
                {
                    return Err(Status::ERROR_UNKNOWN);
                }
            }
            for (i, &(memory, color)) in self.results.iter().enumerate() {
                let mapped =
                    self.device
                        .map_memory(memory, 0, BYTES as u64, vk::MemoryMapFlags::empty())?;
                let bytes = slice::from_raw_parts(mapped.cast::<u8>(), BYTES);
                let mismatch = bytes
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .position(|pixel| *pixel != color);
                self.device.unmap_memory(memory);
                if let Some(pixel) = mismatch {
                    eprintln!("framegen-vulkan: copy {i} mismatch at pixel {pixel}");
                    return Err(Status::ERROR_UNKNOWN);
                }
            }
        }
        println!(
            "framegen-vulkan: reuse copies={} pixels={} releases=3,2,2",
            self.results.len(),
            self.results.len() * BYTES / 4
        );
        Ok(())
    }

    unsafe fn retire(self) {
        // SAFETY: no submitted work remains, including on partial construction.
        unsafe {
            for pool in self.pools {
                self.device.destroy_command_pool(pool, None);
            }
            if let Some(transfer) = self.transfer {
                transfer.retire(self.device);
            }
            for handle in self.fences {
                self.device.destroy_fence(handle, None);
            }
            for handle in self.semaphores {
                self.device.destroy_semaphore(handle, None);
            }
            for image in self.images {
                self.device.destroy_image(image, None);
            }
            for buffer in self.buffers {
                self.device.destroy_buffer(buffer, None);
            }
            for memory in self.allocations {
                self.device.free_memory(memory, None);
            }
        }
    }
}

pub(super) unsafe fn run(
    device: &ash::Device,
    properties: vk::PhysicalDeviceMemoryProperties,
    graphics: u32,
    compute: u32,
    application: vk::Queue,
    present: vk::Queue,
    worker: vk::Queue,
) -> Status {
    let f = device.fp_v1_0();
    let timeline = || Timeline {
        create: f.create_semaphore,
        destroy: f.destroy_semaphore,
    };
    let commands = Commands {
        timeline: timeline(),
        submit: f.queue_submit,
        counter: Some(device.fp_v1_2().get_semaphore_counter_value),
        import: None,
    };
    // SAFETY: the probe exclusively owns this timeline-capable device.
    unsafe {
        let owner = Arc::new(Private::create(
            device.handle(),
            present,
            Some(worker),
            Some(timeline()),
            false,
        ));
        let pool = match Pool::create(2, owner.clone(), Some(application), commands) {
            Ok(pool) => pool,
            Err(error) => {
                Arc::into_inner(owner).unwrap().retire();
                return error;
            }
        };
        let mut scratch = Scratch {
            device,
            properties,
            families: [graphics, compute],
            pools: vec![],
            images: vec![],
            buffers: vec![],
            transfer: None,
            allocations: vec![],
            semaphores: vec![],
            fences: vec![],
            results: vec![],
        };
        let submitted = scratch.exercise(&pool, application);
        let idle = owner.device_idle(f.device_wait_idle);
        if !matches!(idle, Status::SUCCESS | Status::ERROR_DEVICE_LOST) {
            eprintln!("framegen-vulkan: device completion unavailable, exiting");
            std::process::exit(1);
        }
        let result = submitted
            .and(idle.result())
            .and_then(|_| scratch.verify(&pool));
        scratch.retire();
        Arc::into_inner(pool).unwrap().retire();
        Arc::into_inner(owner).unwrap().retire();
        result.err().unwrap_or(Status::SUCCESS)
    }
}
