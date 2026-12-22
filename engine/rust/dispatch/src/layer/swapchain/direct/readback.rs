// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Inspect lower image pixels immediately before presentation. Each buffer
//! belongs to the same fenced slot as the copy command.
use super::{Factory, Result, FAILED, UNSUPPORTED};
use ash::vk::{self, AccessFlags as Access, ImageLayout as Layout, PipelineStageFlags as Stage};
use std::{io::Write, slice};

#[derive(Default)]
pub(super) struct Readback {
    buffer: vk::Buffer,
    memory: vk::DeviceMemory,
    extent: vk::Extent3D,
    bytes: usize,
    bgra: bool,
    live: bool,
    generation: Option<(usize, bool)>,
}

impl Readback {
    pub(super) fn allocate(
        &mut self,
        factory: &Factory,
        app: &vk::SwapchainCreateInfoKHR<'_>,
    ) -> Result<()> {
        let d = &factory.device;
        let vk::Extent2D { width, height } = app.image_extent;
        self.extent = vk::Extent3D {
            width,
            height,
            depth: 1,
        };
        self.live = factory.backend.as_ref().is_some_and(|s| s.live());
        self.generation = factory
            .backend
            .as_ref()
            .zip(factory.group_size)
            .map(|(s, n)| (n, s.continuous));
        self.bgra = app.image_format == vk::Format::B8G8R8A8_UNORM;
        self.bytes = (width as usize)
            .checked_mul(height as usize)
            .and_then(|n| n.checked_mul(4))
            .filter(|&n| n > 0 && n <= isize::MAX as usize)
            .ok_or(UNSUPPORTED)?;
        let desc = vk::BufferCreateInfo::default()
            .size(self.bytes as u64)
            .usage(vk::BufferUsageFlags::TRANSFER_DST);
        // SAFETY: the caller retains partial allocations for cleanup.
        unsafe {
            self.buffer = d.create_buffer(&desc, None)?;
            let req = d.get_buffer_memory_requirements(self.buffer);
            let flags =
                vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT;
            let index = (0..factory.memory.memory_type_count)
                .filter(|&i| {
                    req.memory_type_bits & (1 << i) != 0
                        && factory.memory.memory_types[i as usize]
                            .property_flags
                            .contains(flags)
                })
                // Full-frame verification reads every byte on the CPU.
                .max_by_key(|&i| {
                    factory.memory.memory_types[i as usize]
                        .property_flags
                        .contains(vk::MemoryPropertyFlags::HOST_CACHED)
                })
                .ok_or(UNSUPPORTED)?;
            let alloc = vk::MemoryAllocateInfo::default()
                .allocation_size(req.size)
                .memory_type_index(index);
            self.memory = d.allocate_memory(&alloc, None)?;
            d.bind_buffer_memory(self.buffer, self.memory, 0)
        }
    }

    pub(super) unsafe fn record(&self, d: &ash::Device, cmd: vk::CommandBuffer, image: vk::Image) {
        let region = vk::BufferImageCopy::default()
            .image_extent(self.extent)
            .image_subresource(
                vk::ImageSubresourceLayers::default()
                    .aspect_mask(vk::ImageAspectFlags::COLOR)
                    .layer_count(1),
            );
        let host = vk::MemoryBarrier::default()
            .src_access_mask(Access::TRANSFER_WRITE)
            .dst_access_mask(Access::HOST_READ);
        let present = vk::ImageMemoryBarrier::default()
            .image(image)
            .subresource_range(
                vk::ImageSubresourceRange::default()
                    .aspect_mask(vk::ImageAspectFlags::COLOR)
                    .level_count(1)
                    .layer_count(1),
            )
            .old_layout(Layout::TRANSFER_SRC_OPTIMAL)
            .new_layout(Layout::PRESENT_SRC_KHR)
            .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .src_access_mask(Access::TRANSFER_READ | Access::TRANSFER_WRITE);
        // SAFETY: the matching-format copy just made the lower image readable.
        // Its presentation wait depends on this entire command.
        unsafe {
            d.cmd_copy_image_to_buffer(
                cmd,
                image,
                Layout::TRANSFER_SRC_OPTIMAL,
                self.buffer,
                &[region],
            );
            d.cmd_pipeline_barrier(
                cmd,
                Stage::TRANSFER,
                Stage::HOST | Stage::BOTTOM_OF_PIPE,
                vk::DependencyFlags::empty(),
                &[host],
                &[],
                &[present],
            );
        }
    }

    pub(super) unsafe fn verify(
        &self,
        d: &ash::Device,
        frame: u64,
        rejected: bool,
        generated: bool,
    ) -> Result<()> {
        let (frame, tolerance) = if self.live {
            (5, u8::from(generated))
        } else if let Some((size, true)) = self.generation {
            (5, u8::from(!frame.is_multiple_of(size as u64)))
        } else if let Some((size, false)) = self.generation {
            // Map the fallback real copy and all later outputs past the
            // missing generated slots in the first pair.
            let frame = if rejected && frame > 0 {
                frame + size as u64 - 1
            } else {
                frame
            };
            let span = size as u64 + 1;
            let position = frame % span;
            (frame / span, u8::from(position > 0 && position < span - 1))
        } else {
            (frame, 0)
        };
        if frame >= 24 {
            return Err(FAILED);
        }
        let frame = frame as u8;
        let mut color = [255 * (frame & 1), 255 * ((frame >> 1) & 1), frame * 10, 255];
        if self.bgra {
            color.swap(0, 2)
        }
        // SAFETY: the owning slot has finished its transfer and host barrier.
        // No other user accesses this coherent allocation until unmap.
        let mismatch = unsafe {
            let mapped = d.map_memory(
                self.memory,
                0,
                self.bytes as u64,
                vk::MemoryMapFlags::empty(),
            )?;
            let pixels = slice::from_raw_parts(mapped.cast::<[u8; 4]>(), self.bytes / 4);
            let mismatch = pixels.iter().position(|pixel| {
                pixel
                    .iter()
                    .zip(color)
                    .any(|(&a, b)| a.abs_diff(b) > tolerance)
            });
            d.unmap_memory(self.memory);
            mismatch
        };
        if let Some(index) = mismatch {
            let _ = writeln!(
                std::io::stderr(),
                "framegen-vulkan: lower mismatch frame={frame} pixel={index}"
            );
            return Err(FAILED);
        }
        Ok(())
    }

    pub(super) unsafe fn free(self, d: &ash::Device) {
        // SAFETY: creation failed before use or terminal completion was proven.
        unsafe {
            d.destroy_buffer(self.buffer, None);
            d.free_memory(self.memory, None);
        }
    }
}
