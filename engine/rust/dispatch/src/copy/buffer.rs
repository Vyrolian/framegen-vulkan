// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! One scratch allocation for all outputs on a swapchain's compute queue.
use super::{vk, Access, Layout, Stage};
use crate::handles::{memory_type, Handles};

fn bytes(format: vk::Format, extent: vk::Extent2D) -> Option<u64> {
    let pixel = match format {
        vk::Format::R8G8B8A8_UNORM
        | vk::Format::R8G8B8A8_SRGB
        | vk::Format::B8G8R8A8_UNORM
        | vk::Format::B8G8R8A8_SRGB
        | vk::Format::A2R10G10B10_UNORM_PACK32
        | vk::Format::A2B10G10R10_UNORM_PACK32 => 4,
        vk::Format::R16G16B16A16_SFLOAT => 8,
        _ => return None,
    };
    let pixels = u64::from(extent.width) * u64::from(extent.height);
    pixels.checked_mul(pixel).filter(|&n| n != 0)
}

/// Whether a compute queue can fill images of this format.
pub fn buffered(format: vk::Format) -> bool {
    let one = vk::Extent2D {
        width: 1,
        height: 1,
    };
    bytes(format, one).is_some()
}

/// Whether the generator writes another bit order than images of this format
/// have. It must then convert its outputs before such a copy.
pub fn converts(format: vk::Format) -> bool {
    matches!(
        format,
        vk::Format::B8G8R8A8_UNORM
            | vk::Format::B8G8R8A8_SRGB
            | vk::Format::A2R10G10B10_UNORM_PACK32
            | vk::Format::A2B10G10R10_UNORM_PACK32
    )
}

/// How a compute queue moves an output to the display's image.
pub enum Transfer {
    /// In one step.
    Image,
    /// NVIDIA's compute queue shares the GPU with the game's rendering for an
    /// image copy, but not for the two halves of a buffer copy. RADV runs
    /// each half as a shader, and each can wait for the game.
    Buffer(TransferBuffer),
}

impl Transfer {
    /// The size of the memory in between.
    pub fn size(&self) -> vk::DeviceSize {
        match self {
            Self::Image => 0,
            Self::Buffer(buffer) => buffer.size,
        }
    }
}

pub struct TransferBuffer {
    buffer: vk::Buffer,
    size: vk::DeviceSize,
}

impl TransferBuffer {
    /// The buffer lives as long as `handles`.
    ///
    /// # Safety
    /// The memory properties must belong to this live device.
    pub unsafe fn create(
        handles: &mut Handles,
        device: &ash::Device,
        properties: &vk::PhysicalDeviceMemoryProperties,
        format: vk::Format,
        extent: vk::Extent2D,
    ) -> Result<Self, vk::Result> {
        let size = bytes(format, extent).ok_or(vk::Result::ERROR_FORMAT_NOT_SUPPORTED)?;
        let usage = vk::BufferUsageFlags::TRANSFER_SRC | vk::BufferUsageFlags::TRANSFER_DST;
        let info = vk::BufferCreateInfo::default()
            .size(size)
            .usage(usage)
            .sharing_mode(vk::SharingMode::EXCLUSIVE);
        // SAFETY: fresh buffer on the same device. The allocation uses the
        // driver's size including padding and a compatible local memory type.
        unsafe {
            let buffer = handles.buffer(device, &info)?;
            let req = device.get_buffer_memory_requirements(buffer);
            let local = vk::MemoryPropertyFlags::DEVICE_LOCAL;
            let index = memory_type(properties, req.memory_type_bits, local)
                .ok_or(vk::Result::ERROR_FEATURE_NOT_PRESENT)?;
            let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().buffer(buffer);
            let info = vk::MemoryAllocateInfo::default()
                .allocation_size(req.size)
                .memory_type_index(index)
                .push_next(&mut dedicated);
            let memory = handles.memory(device, &info)?;
            device.bind_buffer_memory(buffer, memory, 0)?;
            Ok(Self { buffer, size })
        }
    }

    pub(super) unsafe fn record(
        &self,
        device: &ash::Device,
        command: vk::CommandBuffer,
        source: vk::Image,
        target: vk::Image,
        region: vk::BufferImageCopy,
    ) {
        let barrier = |from, to| {
            vk::BufferMemoryBarrier::default()
                .src_access_mask(from)
                .dst_access_mask(to)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .buffer(self.buffer)
                .size(vk::WHOLE_SIZE)
        };
        // SAFETY: all reads and writes of this exclusive buffer are submitted
        // on one queue. The first dependency also covers a prior output slot.
        unsafe {
            device.cmd_pipeline_barrier(
                command,
                Stage::TRANSFER,
                Stage::TRANSFER,
                vk::DependencyFlags::empty(),
                &[],
                &[barrier(Access::TRANSFER_READ, Access::TRANSFER_WRITE)],
                &[],
            );
            device.cmd_copy_image_to_buffer(
                command,
                source,
                Layout::TRANSFER_SRC_OPTIMAL,
                self.buffer,
                &[region],
            );
            device.cmd_pipeline_barrier(
                command,
                Stage::TRANSFER,
                Stage::TRANSFER,
                vk::DependencyFlags::empty(),
                &[],
                &[barrier(Access::TRANSFER_WRITE, Access::TRANSFER_READ)],
                &[],
            );
            device.cmd_copy_buffer_to_image(
                command,
                self.buffer,
                target,
                Layout::TRANSFER_DST_OPTIMAL,
                &[region],
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn full_frame_bytes_are_checked_before_allocating() {
        let qhd = vk::Extent2D {
            width: 2560,
            height: 1440,
        };
        for format in [
            vk::Format::R8G8B8A8_UNORM,
            vk::Format::R8G8B8A8_SRGB,
            vk::Format::B8G8R8A8_UNORM,
            vk::Format::B8G8R8A8_SRGB,
            vk::Format::A2R10G10B10_UNORM_PACK32,
            vk::Format::A2B10G10R10_UNORM_PACK32,
        ] {
            assert_eq!(bytes(format, qhd), Some(14_745_600));
        }
        let hdr = vk::Format::R16G16B16A16_SFLOAT;
        assert_eq!(bytes(hdr, qhd), Some(29_491_200));
        assert_eq!(bytes(vk::Format::UNDEFINED, qhd), None);
        assert!(buffered(hdr) && !buffered(vk::Format::R5G6B5_UNORM_PACK16));
        assert_eq!(bytes(hdr, vk::Extent2D::default()), None);
        assert_eq!(
            bytes(
                hdr,
                vk::Extent2D {
                    width: u32::MAX,
                    height: u32::MAX
                }
            ),
            None
        );
    }
}

#[cfg(test)]
mod commands;
