// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Everything a graph allocates on the borrowed device, released together.
use crate::{
    graph::{pick, Batch, Constants, Description, Graph, Origin, Pass},
    spirv::{Contract, SAMPLED, SAMPLERS, STORAGE, UNIFORMS},
    Error, Result,
};
use ash::vk;
use std::{collections::HashMap, hash::Hash, sync::Arc};

/// One compute stage before it becomes a pipeline.
pub struct Shader {
    pub code: Arc<[u32]>,
    /// Writes the outputs that `code` leaves out, with the same bindings.
    pub second: Option<Arc<[u32]>>,
    pub contract: Contract,
}

#[derive(Default)]
struct Pipeline {
    set_layout: vk::DescriptorSetLayout,
    layout: vk::PipelineLayout,
    main: vk::Pipeline,
    second: Option<vk::Pipeline>,
}

/// A suballocated memory block. Images never return space before the end.
struct Block {
    memory: vk::DeviceMemory,
    kind: u32,
    size: u64,
    used: u64,
}

const SMALLEST_BLOCK: u64 = 4 << 20;
const LARGEST_GROWTH: u64 = 32 << 20;

/// Leave room for similar images without reserving much more than needed.
fn block_size(image: u64) -> u64 {
    if image > LARGEST_GROWTH {
        image
    } else {
        (image * 4).clamp(SMALLEST_BLOCK, LARGEST_GROWTH)
    }
}

fn place(block: &Block, need: &vk::MemoryRequirements) -> Option<u64> {
    let offset = block.used.checked_next_multiple_of(need.alignment)?;
    (offset.checked_add(need.size)? <= block.size).then_some(offset)
}

/// What a recorded pass needs, with its bindings already resolved.
struct Bound {
    program: usize,
    set: vk::DescriptorSet,
    dynamic: bool,
    constants: Constants,
    barriers: Vec<vk::ImageMemoryBarrier<'static>>,
    groups: vk::Extent2D,
}

pub struct Resources {
    device: ash::Device,
    images: Vec<(vk::Image, Description)>,
    views: Vec<vk::ImageView>,
    blocks: Vec<Block>,
    pipelines: Vec<Pipeline>,
    samplers: [vk::Sampler; 3],
    descriptors: vk::DescriptorPool,
    passes: Vec<Bound>,
    uniforms: vk::Buffer,
    uniform_memory: vk::DeviceMemory,
}

pub const RANGE: vk::ImageSubresourceRange = vk::ImageSubresourceRange {
    aspect_mask: vk::ImageAspectFlags::COLOR,
    base_mip_level: 0,
    level_count: 1,
    base_array_layer: 0,
    layer_count: 1,
};

pub fn barrier(
    image: vk::Image,
    layouts: [vk::ImageLayout; 2],
    access: [vk::AccessFlags; 2],
) -> vk::ImageMemoryBarrier<'static> {
    vk::ImageMemoryBarrier::default()
        .image(image)
        .old_layout(layouts[0])
        .new_layout(layouts[1])
        .src_access_mask(access[0])
        .dst_access_mask(access[1])
        .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
        .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
        .subresource_range(RANGE)
}

const COMPUTE: vk::PipelineStageFlags = vk::PipelineStageFlags::COMPUTE_SHADER;

fn memory_type(
    memory: &vk::PhysicalDeviceMemoryProperties,
    allowed: u32,
    flags: vk::MemoryPropertyFlags,
) -> Result<u32> {
    (0..memory.memory_type_count)
        .find(|&i| {
            allowed & (1 << i) != 0
                && memory.memory_types[i as usize]
                    .property_flags
                    .contains(flags)
        })
        .ok_or_else(|| Error::new("no suitable memory type"))
}

impl Resources {
    pub fn new(device: &ash::Device) -> Self {
        Self {
            device: device.clone(),
            images: Vec::new(),
            views: Vec::new(),
            blocks: Vec::new(),
            pipelines: Vec::new(),
            samplers: Default::default(),
            descriptors: vk::DescriptorPool::null(),
            passes: Vec::new(),
            uniforms: vk::Buffer::null(),
            uniform_memory: vk::DeviceMemory::null(),
        }
    }

    /// Persistently mapped constants. Submission makes host writes visible.
    ///
    /// # Safety
    /// The device must be live. The pointer is valid until self drops.
    pub unsafe fn uniforms(
        &mut self,
        memory: &vk::PhysicalDeviceMemoryProperties,
        size: u64,
    ) -> Result<*mut u8> {
        let d = &self.device;
        // SAFETY: each handle is stored before the next fallible step.
        unsafe {
            let info = vk::BufferCreateInfo::default()
                .size(size)
                .usage(vk::BufferUsageFlags::UNIFORM_BUFFER);
            self.uniforms = d.create_buffer(&info, None)?;
            let need = d.get_buffer_memory_requirements(self.uniforms);
            let flags =
                vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT;
            let info = vk::MemoryAllocateInfo::default()
                .allocation_size(need.size)
                .memory_type_index(memory_type(memory, need.memory_type_bits, flags)?);
            self.uniform_memory = d.allocate_memory(&info, None)?;
            d.bind_buffer_memory(self.uniforms, self.uniform_memory, 0)?;
            let flags = vk::MemoryMapFlags::empty();
            Ok(d.map_memory(self.uniform_memory, 0, vk::WHOLE_SIZE, flags)?
                .cast())
        }
    }

    /// Create the graph's images, pipelines and descriptor sets. `borrowed`
    /// holds the caller's images, in graph order.
    ///
    /// # Safety
    /// The device and the borrowed images must be live and match the graph.
    /// `uniforms` must have run, and `constants` must fit in every range.
    pub unsafe fn build<P: Copy + Eq + Hash>(
        &mut self,
        memory: &vk::PhysicalDeviceMemoryProperties,
        graph: &Graph<P>,
        borrowed: &[vk::Image],
        constants: u64,
        mut shader: impl FnMut(P) -> Result<Shader>,
    ) -> Result<()> {
        // SAFETY: forwarded from the caller for all steps.
        unsafe {
            self.samplers()?;
            for (index, &description) in graph.images.iter().enumerate() {
                let image = match description.origin {
                    Origin::Borrowed => *borrowed
                        .get(index)
                        .ok_or_else(|| Error::new("the exchange lacks an image"))?,
                    _ => self.image(memory, &description)?,
                };
                self.images.push((image, description));
                let info = vk::ImageViewCreateInfo::default()
                    .image(image)
                    .view_type(vk::ImageViewType::TYPE_2D)
                    .format(description.format)
                    .subresource_range(RANGE);
                self.views.push(self.device.create_image_view(&info, None)?);
            }
            let mut programs = HashMap::new();
            for pass in &graph.passes {
                if let std::collections::hash_map::Entry::Vacant(e) = programs.entry(pass.program) {
                    let shader = shader(pass.program)?;
                    e.insert(self.pipelines.len());
                    self.pipeline(&shader)?;
                }
            }
            self.bind(&graph.passes, &programs, constants)
        }
    }

    unsafe fn samplers(&mut self) -> Result<()> {
        use vk::{BorderColor as Border, SamplerAddressMode as Mode};
        for (slot, (mode, border)) in self.samplers.iter_mut().zip([
            (Mode::CLAMP_TO_BORDER, Border::FLOAT_TRANSPARENT_BLACK),
            (Mode::CLAMP_TO_BORDER, Border::FLOAT_OPAQUE_WHITE),
            (Mode::CLAMP_TO_EDGE, Border::FLOAT_TRANSPARENT_BLACK),
        ]) {
            let info = vk::SamplerCreateInfo::default()
                .mag_filter(vk::Filter::LINEAR)
                .min_filter(vk::Filter::LINEAR)
                .mipmap_mode(vk::SamplerMipmapMode::LINEAR)
                .address_mode_u(mode)
                .address_mode_v(mode)
                .address_mode_w(mode)
                .max_lod(vk::LOD_CLAMP_NONE)
                .border_color(border);
            // SAFETY: the device is live by the caller's contract.
            *slot = unsafe { self.device.create_sampler(&info, None)? };
        }
        Ok(())
    }

    unsafe fn image(
        &mut self,
        memory: &vk::PhysicalDeviceMemoryProperties,
        description: &Description,
    ) -> Result<vk::Image> {
        let d = &self.device;
        let usage = if description.origin == Origin::Black {
            vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_DST
        } else {
            vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::STORAGE
        };
        let info = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(description.format)
            .extent(description.extent.into())
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .usage(usage);
        // SAFETY: the image is destroyed here unless its binding succeeds,
        // after which self owns it.
        unsafe {
            let image = d.create_image(&info, None)?;
            let need = d.get_image_memory_requirements(image);
            let bound = Self::reserve(d, &mut self.blocks, memory, &need)
                .and_then(|(memory, offset)| Ok(d.bind_image_memory(image, memory, offset)?));
            if let Err(error) = bound {
                d.destroy_image(image, None);
                return Err(error);
            }
            Ok(image)
        }
    }

    unsafe fn reserve(
        d: &ash::Device,
        blocks: &mut Vec<Block>,
        memory: &vk::PhysicalDeviceMemoryProperties,
        need: &vk::MemoryRequirements,
    ) -> Result<(vk::DeviceMemory, u64)> {
        let flags = vk::MemoryPropertyFlags::DEVICE_LOCAL;
        let kind = memory_type(memory, need.memory_type_bits, flags)?;
        let found = blocks
            .iter_mut()
            .filter(|block| block.kind == kind)
            .find_map(|block| place(block, need).map(|offset| (block, offset)));
        if let Some((block, offset)) = found {
            block.used = offset + need.size;
            return Ok((block.memory, offset));
        }
        let size = block_size(need.size);
        let info = vk::MemoryAllocateInfo::default()
            .allocation_size(size)
            .memory_type_index(kind);
        // SAFETY: the device is live and the block is stored at once.
        let memory = unsafe { d.allocate_memory(&info, None)? };
        blocks.push(Block {
            memory,
            kind,
            size,
            used: need.size,
        });
        Ok((memory, 0))
    }

    unsafe fn pipeline(&mut self, shader: &Shader) -> Result<()> {
        use vk::DescriptorType as Type;
        let d = self.device.clone();
        let c = shader.contract;
        let bindings: Vec<_> = [
            (UNIFORMS, c.uniforms, Type::UNIFORM_BUFFER_DYNAMIC),
            (SAMPLERS, c.samplers, Type::SAMPLER),
            (SAMPLED, c.sampled, Type::SAMPLED_IMAGE),
            (STORAGE, c.storage, Type::STORAGE_IMAGE),
        ]
        .into_iter()
        .flat_map(|(base, count, kind)| {
            (0..count).map(move |i| {
                vk::DescriptorSetLayoutBinding::default()
                    .binding(base + i)
                    .descriptor_type(kind)
                    .descriptor_count(1)
                    .stage_flags(vk::ShaderStageFlags::COMPUTE)
            })
        })
        .collect();
        self.pipelines.push(Pipeline::default());
        let slot = self.pipelines.last_mut().expect("just added");
        let info = vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings);
        // SAFETY: every handle is stored in self before the next call.
        unsafe {
            slot.set_layout = d.create_descriptor_set_layout(&info, None)?;
            let layouts = [slot.set_layout];
            let info = vk::PipelineLayoutCreateInfo::default().set_layouts(&layouts);
            slot.layout = d.create_pipeline_layout(&info, None)?;
            slot.main = Self::compile(&d, &shader.code, slot.layout)?;
            if let Some(code) = &shader.second {
                slot.second = Some(Self::compile(&d, code, slot.layout)?);
            }
        }
        Ok(())
    }

    unsafe fn compile(
        d: &ash::Device,
        code: &[u32],
        layout: vk::PipelineLayout,
    ) -> Result<vk::Pipeline> {
        // SAFETY: the module is needed only until the pipeline exists.
        unsafe {
            let info = vk::ShaderModuleCreateInfo::default().code(code);
            let module = d.create_shader_module(&info, None)?;
            let stage = vk::PipelineShaderStageCreateInfo::default()
                .stage(vk::ShaderStageFlags::COMPUTE)
                .module(module)
                .name(c"main");
            let info = vk::ComputePipelineCreateInfo::default()
                .stage(stage)
                .layout(layout);
            let result = d.create_compute_pipelines(vk::PipelineCache::null(), &[info], None);
            d.destroy_shader_module(module, None);
            Ok(result.map_err(|(_, error)| error)?[0])
        }
    }

    unsafe fn bind<P: Eq + Hash>(
        &mut self,
        passes: &[Pass<P>],
        programs: &HashMap<P, usize>,
        constants: u64,
    ) -> Result<()> {
        use vk::{AccessFlags as Access, DescriptorType as Type};
        let d = &self.device;
        let count = |f: fn(&Pass<P>) -> usize| passes.iter().map(f).sum::<usize>() as u32;
        let sizes: Vec<_> = [
            (
                Type::UNIFORM_BUFFER_DYNAMIC,
                count(|p| usize::from(p.constants != Constants::None)),
            ),
            (Type::SAMPLER, count(|p| p.samplers.len())),
            (Type::SAMPLED_IMAGE, count(|p| p.sampled.len())),
            (Type::STORAGE_IMAGE, count(|p| p.storage.len())),
        ]
        .into_iter()
        .filter(|&(_, count)| count != 0)
        .map(|(ty, descriptor_count)| vk::DescriptorPoolSize {
            ty,
            descriptor_count,
        })
        .collect();
        let info = vk::DescriptorPoolCreateInfo::default()
            .max_sets(passes.len() as u32)
            .pool_sizes(&sizes);
        let layouts: Vec<_> = passes
            .iter()
            .map(|pass| self.pipelines[programs[&pass.program]].set_layout)
            .collect();
        // SAFETY: the pool holds exactly these sets and self owns it.
        let sets = unsafe {
            self.descriptors = d.create_descriptor_pool(&info, None)?;
            let info = vk::DescriptorSetAllocateInfo::default()
                .descriptor_pool(self.descriptors)
                .set_layouts(&layouts);
            d.allocate_descriptor_sets(&info)?
        };
        let buffer = [vk::DescriptorBufferInfo {
            buffer: self.uniforms,
            offset: 0,
            range: constants,
        }];
        for (pass, set) in passes.iter().zip(sets) {
            let view = |&image: &usize| vk::DescriptorImageInfo {
                image_view: self.views[image],
                image_layout: vk::ImageLayout::GENERAL,
                ..Default::default()
            };
            let samplers = pass.samplers.iter().map(|&s| vk::DescriptorImageInfo {
                sampler: self.samplers[s as usize],
                ..Default::default()
            });
            let groups: [(u32, Type, Vec<_>); 3] = [
                (SAMPLERS, Type::SAMPLER, samplers.collect()),
                (
                    SAMPLED,
                    Type::SAMPLED_IMAGE,
                    pass.sampled.iter().map(view).collect(),
                ),
                (
                    STORAGE,
                    Type::STORAGE_IMAGE,
                    pass.storage.iter().map(view).collect(),
                ),
            ];
            let mut writes = Vec::new();
            for (base, kind, infos) in &groups {
                writes.extend((*base..).zip(infos.chunks(1)).map(|(binding, info)| {
                    vk::WriteDescriptorSet::default()
                        .dst_set(set)
                        .dst_binding(binding)
                        .descriptor_type(*kind)
                        .image_info(info)
                }));
            }
            let dynamic = pass.constants != Constants::None;
            if dynamic {
                writes.push(
                    vk::WriteDescriptorSet::default()
                        .dst_set(set)
                        .dst_binding(UNIFORMS)
                        .descriptor_type(Type::UNIFORM_BUFFER_DYNAMIC)
                        .buffer_info(&buffer),
                );
            }
            // SAFETY: the set is unused and every referenced object is live.
            unsafe { d.update_descriptor_sets(&writes, &[]) };
            let general = [vk::ImageLayout::GENERAL; 2];
            let access = |images: &[usize], from, to| -> Vec<_> {
                images
                    .iter()
                    .map(|&i| barrier(self.images[i].0, general, [from, to]))
                    .collect()
            };
            let mut barriers = access(&pass.sampled, Access::SHADER_WRITE, Access::SHADER_READ);
            barriers.extend(access(
                &pass.storage,
                Access::SHADER_READ,
                Access::SHADER_WRITE,
            ));
            self.passes.push(Bound {
                program: programs[&pass.program],
                set,
                dynamic,
                constants: pass.constants,
                barriers,
                groups: pass.groups,
            });
        }
        Ok(())
    }

    /// Give every scratch image a layout and clear the black one.
    ///
    /// # Safety
    /// `command` must be recording, and no earlier work may use the images.
    pub unsafe fn initialize(&self, command: vk::CommandBuffer) {
        use vk::{AccessFlags as Access, ImageLayout as Layout, PipelineStageFlags as Stage};
        let owned = |origin| {
            self.images
                .iter()
                .filter(move |(_, d)| d.origin == origin)
                .map(|&(image, _)| image)
        };
        let clear = Layout::TRANSFER_DST_OPTIMAL;
        let mut first: Vec<_> = owned(Origin::Scratch)
            .map(|image| {
                barrier(
                    image,
                    [Layout::UNDEFINED, Layout::GENERAL],
                    [Access::empty(), Access::SHADER_READ | Access::SHADER_WRITE],
                )
            })
            .collect();
        first.extend(owned(Origin::Black).map(|image| {
            barrier(
                image,
                [Layout::UNDEFINED, clear],
                [Access::empty(), Access::TRANSFER_WRITE],
            )
        }));
        let last: Vec<_> = owned(Origin::Black)
            .map(|image| {
                barrier(
                    image,
                    [clear, Layout::GENERAL],
                    [Access::TRANSFER_WRITE, Access::SHADER_READ],
                )
            })
            .collect();
        let d = &self.device;
        let none = vk::DependencyFlags::empty();
        // SAFETY: recording is the caller's contract. All images are owned.
        unsafe {
            let stages = COMPUTE | Stage::TRANSFER;
            d.cmd_pipeline_barrier(command, stages, stages, none, &[], &[], &first);
            for image in owned(Origin::Black) {
                let zero = vk::ClearColorValue::default();
                d.cmd_clear_color_image(command, image, clear, &zero, &[RANGE]);
            }
            if !last.is_empty() {
                d.cmd_pipeline_barrier(command, Stage::TRANSFER, COMPUTE, none, &[], &[], &last);
            }
        }
    }

    /// # Safety
    /// `command` must be recording. `output` is the uniform offset for the
    /// output being generated, and offset zero holds the fixed values.
    pub unsafe fn record(
        &self,
        command: vk::CommandBuffer,
        batches: &[Batch],
        phase: usize,
        output: u32,
    ) {
        let d = &self.device;
        let none = vk::DependencyFlags::empty();
        for batch in batches {
            let passes: Vec<_> = batch
                .iter()
                .map(|step| &self.passes[pick(step, phase)])
                .collect();
            let barriers: Vec<_> = passes.iter().flat_map(|p| p.barriers.clone()).collect();
            // SAFETY: recording is the caller's contract. Sets, pipelines and
            // images all live as long as self.
            unsafe {
                d.cmd_pipeline_barrier(command, COMPUTE, COMPUTE, none, &[], &[], &barriers);
                for pass in passes {
                    let pipeline = &self.pipelines[pass.program];
                    let offset = if pass.constants == Constants::Output {
                        output
                    } else {
                        0
                    };
                    let bind = vk::PipelineBindPoint::COMPUTE;
                    d.cmd_bind_descriptor_sets(
                        command,
                        bind,
                        pipeline.layout,
                        0,
                        &[pass.set],
                        &[offset][..usize::from(pass.dynamic)],
                    );
                    // The second half writes other images behind the same
                    // barrier, so nothing separates the two dispatches.
                    for handle in [pipeline.main].into_iter().chain(pipeline.second) {
                        d.cmd_bind_pipeline(command, bind, handle);
                        d.cmd_dispatch(command, pass.groups.width, pass.groups.height, 1);
                    }
                }
            }
        }
    }
}

impl Drop for Resources {
    fn drop(&mut self) {
        let d = &self.device;
        // SAFETY: the owner proves that no submitted work still uses these.
        // Destroying a null handle does nothing.
        unsafe {
            d.destroy_descriptor_pool(self.descriptors, None);
            for pipeline in &self.pipelines {
                for handle in [pipeline.main].into_iter().chain(pipeline.second) {
                    d.destroy_pipeline(handle, None);
                }
                d.destroy_pipeline_layout(pipeline.layout, None);
                d.destroy_descriptor_set_layout(pipeline.set_layout, None);
            }
            for sampler in self.samplers {
                d.destroy_sampler(sampler, None);
            }
            for &view in &self.views {
                d.destroy_image_view(view, None);
            }
            for &(image, description) in &self.images {
                if description.origin != Origin::Borrowed {
                    d.destroy_image(image, None);
                }
            }
            for block in &self.blocks {
                d.free_memory(block.memory, None);
            }
            d.destroy_buffer(self.uniforms, None);
            d.free_memory(self.uniform_memory, None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_fit_similar_images_and_respect_alignment() {
        assert_eq!(block_size(1), SMALLEST_BLOCK);
        assert_eq!(block_size(3 << 20), 12 << 20);
        assert_eq!(block_size(20 << 20), LARGEST_GROWTH);
        assert_eq!(block_size(40 << 20), 40 << 20);
        let mut block = Block {
            memory: vk::DeviceMemory::null(),
            kind: 0,
            size: 4096,
            used: 100,
        };
        let mut need = vk::MemoryRequirements {
            size: 1024,
            alignment: 1024,
            memory_type_bits: 1,
        };
        assert_eq!(place(&block, &need), Some(1024));
        need.size = 3072;
        assert_eq!(place(&block, &need), Some(1024));
        need.size = 3073;
        assert_eq!(place(&block, &need), None);
        block.used = u64::MAX;
        assert_eq!(place(&block, &need), None);
    }
}
