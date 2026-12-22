// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! One scratch allocation for all outputs on a swapchain's compute queue.
use super::{vk, Access, Layout, Stage};

fn bytes(format: vk::Format, extent: vk::Extent2D) -> Option<u64> {
    let pixel = match format {
        vk::Format::R8G8B8A8_UNORM
        | vk::Format::B8G8R8A8_UNORM
        | vk::Format::A2R10G10B10_UNORM_PACK32
        | vk::Format::A2B10G10R10_UNORM_PACK32 => 4,
        vk::Format::R16G16B16A16_SFLOAT => 8,
        _ => return None,
    };
    let pixels = u64::from(extent.width) * u64::from(extent.height);
    pixels.checked_mul(pixel).filter(|&n| n != 0)
}

#[must_use = "retire after the last transfer on the output queue"]
pub struct TransferBuffer {
    buffer: vk::Buffer,
    memory: vk::DeviceMemory,
    size: vk::DeviceSize,
}

impl TransferBuffer {
    /// # Safety
    /// The memory properties must belong to this live device.
    pub unsafe fn create(
        device: &ash::Device,
        properties: &vk::PhysicalDeviceMemoryProperties,
        format: vk::Format,
        extent: vk::Extent2D,
    ) -> Result<Self, vk::Result> {
        let size = bytes(format, extent).ok_or(vk::Result::ERROR_FORMAT_NOT_SUPPORTED)?;
        let info = vk::BufferCreateInfo::default()
            .size(size)
            .usage(vk::BufferUsageFlags::TRANSFER_SRC | vk::BufferUsageFlags::TRANSFER_DST)
            .sharing_mode(vk::SharingMode::EXCLUSIVE);
        // SAFETY: the buffer remains unpublished until its dedicated binding
        // succeeds. Clean up every partial allocation on failure.
        unsafe {
            let buffer = device.create_buffer(&info, None)?;
            let mut storage = Self {
                buffer,
                memory: vk::DeviceMemory::null(),
                size,
            };
            if let Err(error) = storage.bind(device, properties) {
                storage.retire(device);
                return Err(error);
            }
            Ok(storage)
        }
    }

    unsafe fn bind(
        &mut self,
        device: &ash::Device,
        properties: &vk::PhysicalDeviceMemoryProperties,
    ) -> Result<(), vk::Result> {
        // SAFETY: fresh buffer on the same device. The allocation uses the
        // driver's size including padding and a compatible local memory type.
        unsafe {
            let req = device.get_buffer_memory_requirements(self.buffer);
            let index = (0..properties.memory_type_count)
                .find(|&i| {
                    req.memory_type_bits & (1 << i) != 0
                        && properties.memory_types[i as usize]
                            .property_flags
                            .contains(vk::MemoryPropertyFlags::DEVICE_LOCAL)
                })
                .ok_or(vk::Result::ERROR_FEATURE_NOT_PRESENT)?;
            let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().buffer(self.buffer);
            let info = vk::MemoryAllocateInfo::default()
                .allocation_size(req.size)
                .memory_type_index(index)
                .push_next(&mut dedicated);
            self.memory = device.allocate_memory(&info, None)?;
            device.bind_buffer_memory(self.buffer, self.memory, 0)
        }
    }

    pub fn size(&self) -> vk::DeviceSize {
        self.size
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

    /// # Safety
    /// The owning device is live and all uses have completed or the device is lost.
    pub unsafe fn retire(self, device: &ash::Device) {
        // SAFETY: caller drained this queue. Freeing a null allocation on
        // construction failure is allowed.
        unsafe {
            device.destroy_buffer(self.buffer, None);
            device.free_memory(self.memory, None);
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
            vk::Format::B8G8R8A8_UNORM,
            vk::Format::A2R10G10B10_UNORM_PACK32,
            vk::Format::A2B10G10R10_UNORM_PACK32,
        ] {
            assert_eq!(bytes(format, qhd), Some(14_745_600));
        }
        let hdr = vk::Format::R16G16B16A16_SFLOAT;
        assert_eq!(bytes(hdr, qhd), Some(29_491_200));
        assert_eq!(bytes(vk::Format::UNDEFINED, qhd), None);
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
