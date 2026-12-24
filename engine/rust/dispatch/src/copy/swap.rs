// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! Generated frames are RGBA with 8 bits or as half floats. A copy cannot turn
//! them into BGRA or 10-bit pixels and a compute queue cannot blit, so a shader
//! writes the rows that the buffer copy would have written.
use crate::handles::Handles;
use ash::vk;

mod shader;

type Result<T> = std::result::Result<T, vk::Result>;

/// Sets for the source images of one copy slot. More would exceed what the
/// generator can own at once.
const SETS: u32 = 16;
/// The shader's workgroup, in pixels each way.
const GROUP: u32 = 16;

/// The bit order of a swapchain that the generator cannot write itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Packing {
    Bgra8 = 0,
    /// Red in the highest bits.
    Rgb10 = 1,
    /// Blue in the highest bits.
    Bgr10 = 2,
}

impl Packing {
    pub fn of(format: vk::Format) -> Option<Self> {
        match format {
            vk::Format::B8G8R8A8_UNORM | vk::Format::B8G8R8A8_SRGB => Some(Self::Bgra8),
            vk::Format::A2R10G10B10_UNORM_PACK32 => Some(Self::Rgb10),
            vk::Format::A2B10G10R10_UNORM_PACK32 => Some(Self::Bgr10),
            _ => None,
        }
    }

    /// How the shader reads the generated image. An sRGB one is read as it is
    /// stored, without a conversion.
    fn view(self) -> vk::Format {
        match self {
            Self::Bgra8 => vk::Format::R8G8B8A8_UNORM,
            Self::Rgb10 | Self::Bgr10 => vk::Format::R16G16B16A16_SFLOAT,
        }
    }
}

pub struct Swap {
    view: vk::Format,
    set: vk::DescriptorSetLayout,
    layout: vk::PipelineLayout,
    pipeline: vk::Pipeline,
}

impl Swap {
    /// Everything lives as long as `handles`.
    ///
    /// # Safety
    /// The device is live and has a compute queue.
    pub unsafe fn create(
        handles: &mut Handles,
        device: &ash::Device,
        packing: Packing,
    ) -> Result<Self> {
        let binding = |index, kind| {
            vk::DescriptorSetLayoutBinding::default()
                .binding(index)
                .descriptor_type(kind)
                .descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::COMPUTE)
        };
        let bindings = [
            binding(0, vk::DescriptorType::SAMPLED_IMAGE),
            binding(1, vk::DescriptorType::STORAGE_BUFFER),
        ];
        let info = vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings);
        // SAFETY: complete descriptions on a live device. The layouts match
        // the embedded shader.
        unsafe {
            let set = handles.set_layout(device, &info)?;
            let sets = [set];
            let info = vk::PipelineLayoutCreateInfo::default().set_layouts(&sets);
            let layout = handles.pipeline_layout(device, &info)?;
            let pipeline = handles.compute(device, layout, &shader::CODE, packing as u32)?;
            Ok(Self {
                view: packing.view(),
                set,
                layout,
                pipeline,
            })
        }
    }

    /// Outside a render pass, with the source in GENERAL.
    pub(super) unsafe fn record(
        &self,
        device: &ash::Device,
        command: vk::CommandBuffer,
        set: vk::DescriptorSet,
        extent: vk::Extent2D,
    ) {
        // SAFETY: the caller owns the command buffer and the set names live
        // resources of the sizes that the dispatch covers.
        unsafe {
            let point = vk::PipelineBindPoint::COMPUTE;
            device.cmd_bind_pipeline(command, point, self.pipeline);
            device.cmd_bind_descriptor_sets(command, point, self.layout, 0, &[set], &[]);
            let groups = |pixels: u32| pixels.div_ceil(GROUP);
            device.cmd_dispatch(command, groups(extent.width), groups(extent.height), 1);
        }
    }
}

/// The source images that one slot's cached commands read.
#[derive(Default)]
pub struct Sources {
    pool: vk::DescriptorPool,
    sets: Vec<(vk::Image, vk::ImageView, vk::DescriptorSet)>,
}

impl Sources {
    /// # Safety
    /// The image is a live generated image with sampled usage, and the buffer
    /// has four bytes for each of its pixels.
    pub(super) unsafe fn get(
        &mut self,
        handles: &mut Handles,
        device: &ash::Device,
        swap: &Swap,
        image: vk::Image,
        buffer: vk::Buffer,
    ) -> Result<vk::DescriptorSet> {
        if let Some(&(.., set)) = self.sets.iter().find(|(known, ..)| *known == image) {
            return Ok(set);
        }
        // SAFETY: live objects of this device. A view enters the list before
        // the next step can fail.
        unsafe {
            if self.pool == vk::DescriptorPool::null() {
                let size = |ty| vk::DescriptorPoolSize {
                    ty,
                    descriptor_count: SETS,
                };
                let sizes = [
                    size(vk::DescriptorType::SAMPLED_IMAGE),
                    size(vk::DescriptorType::STORAGE_BUFFER),
                ];
                let info = vk::DescriptorPoolCreateInfo::default()
                    .max_sets(SETS)
                    .pool_sizes(&sizes);
                self.pool = handles.descriptors(device, &info)?;
            }
            let layouts = [swap.set];
            let info = vk::DescriptorSetAllocateInfo::default()
                .descriptor_pool(self.pool)
                .set_layouts(&layouts);
            let set = device.allocate_descriptor_sets(&info)?[0];
            let info = vk::ImageViewCreateInfo::default()
                .image(image)
                .view_type(vk::ImageViewType::TYPE_2D)
                .format(swap.view)
                .subresource_range(
                    vk::ImageSubresourceRange::default()
                        .aspect_mask(vk::ImageAspectFlags::COLOR)
                        .level_count(1)
                        .layer_count(1),
                );
            let view = device.create_image_view(&info, None)?;
            self.sets.push((image, view, set));
            let images = [vk::DescriptorImageInfo::default()
                .image_view(view)
                .image_layout(vk::ImageLayout::GENERAL)];
            let buffers = [vk::DescriptorBufferInfo::default()
                .buffer(buffer)
                .range(vk::WHOLE_SIZE)];
            let write = |binding, kind| {
                vk::WriteDescriptorSet::default()
                    .dst_set(set)
                    .dst_binding(binding)
                    .descriptor_type(kind)
            };
            device.update_descriptor_sets(
                &[
                    write(0, vk::DescriptorType::SAMPLED_IMAGE).image_info(&images),
                    write(1, vk::DescriptorType::STORAGE_BUFFER).buffer_info(&buffers),
                ],
                &[],
            );
            Ok(set)
        }
    }

    /// # Safety
    /// No pending command uses a set.
    pub unsafe fn clear(&mut self, device: &ash::Device) -> Result<()> {
        // SAFETY: guaranteed by the caller. Each view is destroyed once.
        unsafe {
            for (_, view, _) in self.sets.drain(..) {
                device.destroy_image_view(view, None);
            }
            if self.pool == vk::DescriptorPool::null() {
                return Ok(());
            }
            device.reset_descriptor_pool(self.pool, vk::DescriptorPoolResetFlags::empty())
        }
    }
}
