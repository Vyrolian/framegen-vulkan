// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Everything a graph allocates on the borrowed device, released together.
use crate::{
    cache::Cache,
    graph::{pick, Batch, Constants, Description, Graph, Origin, Pass},
    spirv::{Contract, BUFFERS, SAMPLED, SAMPLERS, STORAGE, UNIFORMS},
    Error, Result,
};
use ash::vk;
use std::{
    collections::{HashMap, HashSet},
    hash::Hash,
    panic::resume_unwind,
    path::Path,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
    thread,
};

/// One compute stage before it becomes a pipeline.
pub struct Shader {
    pub code: Arc<[u32]>,
    /// Writes the outputs that `code` leaves out, with the same bindings.
    pub second: Option<Arc<[u32]>>,
    pub contract: Contract,
    /// Ask for this subgroup size. The device must have subgroupSizeControl
    /// and support the size for compute.
    pub lanes: Option<u32>,
    /// Specialization constants from number 1 on.
    pub constants: Option<[u32; 3]>,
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

/// Vulkan never asks for a larger offset alignment of uniform or storage
/// buffers.
pub const STRIDE: u64 = 256;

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
    constants: Constants,
    barriers: Vec<vk::ImageMemoryBarrier<'static>>,
    groups: vk::Extent2D,
    /// Where the uniform buffer holds the group count instead.
    indirect: Option<u64>,
    /// Writes such group counts.
    commands: bool,
}

pub struct Resources {
    device: ash::Device,
    images: Vec<(vk::Image, Description)>,
    views: Vec<vk::ImageView>,
    /// Second views for the passes that read fractions, by image.
    fractions: HashMap<usize, vk::ImageView>,
    blocks: Vec<Block>,
    pipelines: Vec<Pipeline>,
    samplers: [vk::Sampler; 4],
    descriptors: vk::DescriptorPool,
    passes: Vec<Bound>,
    uniforms: vk::Buffer,
    uniform_memory: vk::DeviceMemory,
    /// Offset and size of each of the graph's tables in the uniform buffer.
    tables: Vec<(u32, u64)>,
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
const COMMAND: usize = size_of::<vk::DispatchIndirectCommand>();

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
            fractions: HashMap::new(),
            blocks: Vec::new(),
            pipelines: Vec::new(),
            samplers: Default::default(),
            descriptors: vk::DescriptorPool::null(),
            passes: Vec::new(),
            uniforms: vk::Buffer::null(),
            uniform_memory: vk::DeviceMemory::null(),
            tables: Vec::new(),
        }
    }

    /// Persistently mapped constants. Submission makes host writes visible.
    /// The first `size` bytes are the caller's, and the tables follow.
    ///
    /// # Safety
    /// The device must be live. The pointer is valid until self drops.
    pub unsafe fn uniforms(
        &mut self,
        memory: &vk::PhysicalDeviceMemoryProperties,
        size: usize,
        tables: &[Vec<u32>],
    ) -> Result<*mut u8> {
        let mut size = size as u64;
        for table in tables {
            let offset = size.next_multiple_of(STRIDE);
            let bytes = size_of_val(&table[..]) as u64;
            self.tables.push((offset as u32, bytes));
            size = offset + bytes;
        }
        let d = &self.device;
        // SAFETY: each handle is stored before the next fallible step.
        unsafe {
            let info = vk::BufferCreateInfo::default().size(size).usage(
                vk::BufferUsageFlags::UNIFORM_BUFFER
                    | vk::BufferUsageFlags::STORAGE_BUFFER
                    | vk::BufferUsageFlags::INDIRECT_BUFFER,
            );
            self.uniforms = d.create_buffer(&info, None)?;
            let need = d.get_buffer_memory_requirements(self.uniforms);
            let flags =
                vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT;
            let allocate = |flags| -> Result<vk::DeviceMemory> {
                let info = vk::MemoryAllocateInfo::default()
                    .allocation_size(need.size)
                    .memory_type_index(memory_type(memory, need.memory_type_bits, flags)?);
                Ok(d.allocate_memory(&info, None)?)
            };
            // Shaders read weights all the time. From the host's memory each
            // read that misses a cache would cross the bus.
            self.uniform_memory = allocate(flags | vk::MemoryPropertyFlags::DEVICE_LOCAL)
                .or_else(|_| allocate(flags))?;
            d.bind_buffer_memory(self.uniforms, self.uniform_memory, 0)?;
            let flags = vk::MemoryMapFlags::empty();
            let mapped = d
                .map_memory(self.uniform_memory, 0, vk::WHOLE_SIZE, flags)?
                .cast::<u8>();
            for (table, &(offset, _)) in tables.iter().zip(&self.tables) {
                let to = mapped.add(offset as usize).cast();
                table.as_ptr().copy_to_nonoverlapping(to, table.len());
            }
            Ok(mapped)
        }
    }

    /// Create the graph's images, pipelines and descriptor sets. `borrowed`
    /// holds the caller's images in graph order, ordinary and direct.
    ///
    /// # Safety
    /// The device and the borrowed images must be live and match the graph.
    /// `uniforms` must have run, and `constants` must fit in every range.
    pub unsafe fn build<P: Copy + Eq + Hash>(
        &mut self,
        memory: &vk::PhysicalDeviceMemoryProperties,
        graph: &Graph<P>,
        borrowed: (&[vk::Image], &[vk::Image]),
        constants: u64,
        cache: Option<&Path>,
        mut shader: impl FnMut(P) -> Result<Shader>,
    ) -> Result<()> {
        // SAFETY: forwarded from the caller for all steps.
        unsafe {
            self.samplers()?;
            let (images, direct) = borrowed;
            let read = graph.passes.iter().filter(|pass| pass.fractions);
            let fractions: HashSet<_> = read
                .flat_map(|pass| &pass.sampled)
                .copied()
                .filter(|&image| graph.images[image].format == vk::Format::R8_UINT)
                .collect();
            for (index, &description) in graph.images.iter().enumerate() {
                let image = match description.origin {
                    Origin::Borrowed if index >= images.len() => *direct
                        .get(index - images.len())
                        .ok_or_else(|| Error::new("the exchange lacks a direct image"))?,
                    Origin::Borrowed => images[index],
                    _ => self.image(memory, &description, fractions.contains(&index))?,
                };
                self.images.push((image, description));
                let info = vk::ImageViewCreateInfo::default()
                    .image(image)
                    .view_type(vk::ImageViewType::TYPE_2D)
                    .format(description.format)
                    .subresource_range(RANGE);
                let mut usage =
                    vk::ImageViewUsageCreateInfo::default().usage(vk::ImageUsageFlags::STORAGE);
                let info = if description.origin == Origin::Borrowed && index >= images.len() {
                    info.push_next(&mut usage)
                } else {
                    info
                };
                self.views.push(self.device.create_image_view(&info, None)?);
                if fractions.contains(&index) {
                    let mut sampled =
                        vk::ImageViewUsageCreateInfo::default().usage(vk::ImageUsageFlags::SAMPLED);
                    let info = info.format(vk::Format::R8_UNORM).push_next(&mut sampled);
                    let view = self.device.create_image_view(&info, None)?;
                    self.fractions.insert(index, view);
                }
            }
            let mut programs = HashMap::new();
            let mut shaders = Vec::new();
            for pass in &graph.passes {
                if let std::collections::hash_map::Entry::Vacant(e) = programs.entry(pass.program) {
                    e.insert(shaders.len());
                    shaders.push(shader(pass.program)?);
                }
            }
            let cache = cache.and_then(|path| Cache::open(&self.device, path));
            let handle = cache
                .as_ref()
                .map_or(vk::PipelineCache::null(), |c| c.handle);
            self.pipelines(&shaders, handle)?;
            if let Some(cache) = cache {
                cache.save();
            }
            self.bind(&graph.passes, &programs, constants)
        }
    }

    unsafe fn samplers(&mut self) -> Result<()> {
        use vk::{BorderColor as Border, Filter, SamplerAddressMode as Mode};
        for (slot, (mode, border, filter)) in self.samplers.iter_mut().zip([
            (
                Mode::CLAMP_TO_BORDER,
                Border::FLOAT_TRANSPARENT_BLACK,
                Filter::LINEAR,
            ),
            (
                Mode::CLAMP_TO_BORDER,
                Border::FLOAT_OPAQUE_WHITE,
                Filter::LINEAR,
            ),
            (
                Mode::CLAMP_TO_EDGE,
                Border::FLOAT_TRANSPARENT_BLACK,
                Filter::LINEAR,
            ),
            (
                Mode::CLAMP_TO_EDGE,
                Border::FLOAT_TRANSPARENT_BLACK,
                Filter::NEAREST,
            ),
        ]) {
            let info = vk::SamplerCreateInfo::default()
                .mag_filter(filter)
                .min_filter(filter)
                .mipmap_mode(if filter == Filter::NEAREST {
                    vk::SamplerMipmapMode::NEAREST
                } else {
                    vk::SamplerMipmapMode::LINEAR
                })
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
        fractions: bool,
    ) -> Result<vk::Image> {
        let d = &self.device;
        use vk::ImageUsageFlags as Usage;
        let usage = Usage::SAMPLED
            | match description.origin {
                Origin::Borrowed | Origin::Scratch => Usage::STORAGE,
                Origin::Black => Usage::TRANSFER_DST,
                Origin::Cleared(_) => Usage::STORAGE | Usage::TRANSFER_DST,
            };
        let formats = [vk::Format::R8_UINT, vk::Format::R8_UNORM];
        let mut formats = vk::ImageFormatListCreateInfo::default().view_formats(&formats);
        let mut info = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(description.format)
            .extent(description.extent.into())
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .usage(usage);
        if fractions {
            info = info
                .flags(vk::ImageCreateFlags::MUTABLE_FORMAT)
                .push_next(&mut formats);
        }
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

    /// Create one pipeline for each shader, in the same order.
    unsafe fn pipelines(&mut self, shaders: &[Shader], cache: vk::PipelineCache) -> Result<()> {
        use vk::DescriptorType as Type;
        let d = self.device.clone();
        for shader in shaders {
            let c = shader.contract;
            let bindings: Vec<_> = [
                (UNIFORMS, c.uniforms, Type::UNIFORM_BUFFER_DYNAMIC),
                (SAMPLERS, c.samplers, Type::SAMPLER),
                (SAMPLED, c.sampled, Type::SAMPLED_IMAGE),
                (STORAGE, c.storage, Type::STORAGE_IMAGE),
                (BUFFERS, c.buffers, Type::STORAGE_BUFFER_DYNAMIC),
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
            }
        }
        // The largest shaders take seconds to compile the first time. Start
        // with them, so that no long build is left for the end.
        let mut order: Vec<_> = (0..shaders.len()).collect();
        order.sort_by_key(|&i| std::cmp::Reverse(shaders[i].code.len()));
        let next = AtomicUsize::new(0);
        let slots: Vec<_> = self.pipelines.iter_mut().map(Mutex::new).collect();
        let work = || -> Result<()> {
            while let Some(&i) = order.get(next.fetch_add(1, Ordering::Relaxed)) {
                let Shader {
                    lanes, constants, ..
                } = shaders[i];
                let mut slot = slots[i].lock().expect("one thread takes each pipeline");
                // SAFETY: the layout is live. Creating pipelines needs no
                // external synchronization, and self owns each result.
                unsafe {
                    slot.main =
                        Self::compile(&d, cache, &shaders[i].code, slot.layout, lanes, constants)?;
                    if let Some(code) = &shaders[i].second {
                        slot.second = Some(Self::compile(
                            &d,
                            cache,
                            code,
                            slot.layout,
                            lanes,
                            constants,
                        )?);
                    }
                }
            }
            Ok(())
        };
        thread::scope(|scope| {
            let cores = thread::available_parallelism().map_or(1, usize::from);
            let helpers: Vec<_> = (0..(cores / 4).clamp(1, 3))
                .filter_map(|_| thread::Builder::new().spawn_scoped(scope, work).ok())
                .collect();
            let own = work();
            helpers.into_iter().fold(own, |result, helper| {
                let other = helper.join().unwrap_or_else(|panic| resume_unwind(panic));
                result.and(other)
            })
        })
    }

    unsafe fn compile(
        d: &ash::Device,
        cache: vk::PipelineCache,
        code: &[u32],
        layout: vk::PipelineLayout,
        lanes: Option<u32>,
        constants: Option<[u32; 3]>,
    ) -> Result<vk::Pipeline> {
        let data: Vec<_> = constants
            .unwrap_or_default()
            .into_iter()
            .flat_map(u32::to_ne_bytes)
            .collect();
        let entries = [1, 2, 3].map(|id| {
            vk::SpecializationMapEntry::default()
                .constant_id(id)
                .offset(4 * (id - 1))
                .size(size_of::<u32>())
        });
        let specialized = vk::SpecializationInfo::default()
            .map_entries(&entries)
            .data(&data);
        // SAFETY: the module is needed only until the pipeline exists.
        unsafe {
            let info = vk::ShaderModuleCreateInfo::default().code(code);
            let module = d.create_shader_module(&info, None)?;
            let mut subgroup = vk::PipelineShaderStageRequiredSubgroupSizeCreateInfo::default()
                .required_subgroup_size(lanes.unwrap_or(0));
            let mut stage = vk::PipelineShaderStageCreateInfo::default()
                .stage(vk::ShaderStageFlags::COMPUTE)
                .module(module)
                .name(c"main");
            if lanes.is_some() {
                stage = stage.push_next(&mut subgroup);
            }
            if constants.is_some() {
                stage = stage.specialization_info(&specialized);
            }
            let info = vk::ComputePipelineCreateInfo::default()
                .stage(stage)
                .layout(layout);
            let result = d.create_compute_pipelines(cache, &[info], None);
            d.destroy_shader_module(module, None);
            Ok(result.map_err(|(_, error)| error)?[0])
        }
    }

    /// One descriptor set for each pass.
    ///
    /// # Safety
    /// The pipelines are live.
    unsafe fn sets<P: Eq + Hash>(
        &mut self,
        passes: &[Pass<P>],
        programs: &HashMap<P, usize>,
    ) -> Result<Vec<vk::DescriptorSet>> {
        use vk::DescriptorType as Type;
        let count = |f: fn(&Pass<P>) -> usize| passes.iter().map(f).sum::<usize>() as u32;
        let sizes: Vec<_> = [
            (Type::UNIFORM_BUFFER_DYNAMIC, count(|p| p.constants.count())),
            (Type::SAMPLER, count(|p| p.samplers.len())),
            (Type::SAMPLED_IMAGE, count(|p| p.sampled.len())),
            (Type::STORAGE_IMAGE, count(|p| p.storage.len())),
            (
                Type::STORAGE_BUFFER_DYNAMIC,
                count(|p| p.constants.buffers()),
            ),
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
        unsafe {
            self.descriptors = self.device.create_descriptor_pool(&info, None)?;
            let info = vk::DescriptorSetAllocateInfo::default()
                .descriptor_pool(self.descriptors)
                .set_layouts(&layouts);
            Ok(self.device.allocate_descriptor_sets(&info)?)
        }
    }

    /// Put everything that a pass uses into its set. `constants` is the size
    /// of a fixed block.
    ///
    /// # Safety
    /// The set is unused, and every object that the pass names is live.
    unsafe fn describe<P>(&self, pass: &Pass<P>, set: vk::DescriptorSet, constants: u64) {
        use vk::DescriptorType as Type;
        let view = |image: usize, second: bool| {
            let second = self.fractions.get(&image).filter(|_| second);
            vk::DescriptorImageInfo {
                image_view: second.copied().unwrap_or(self.views[image]),
                image_layout: vk::ImageLayout::GENERAL,
                ..Default::default()
            }
        };
        let samplers = pass.samplers.iter().map(|&s| vk::DescriptorImageInfo {
            sampler: self.samplers[s as usize],
            ..Default::default()
        });
        let sampled = pass.sampled.iter().map(|&i| view(i, pass.fractions));
        let storage = pass.storage.iter().map(|&i| view(i, false));
        let images: [(u32, Type, Vec<_>); 3] = [
            (SAMPLERS, Type::SAMPLER, samplers.collect()),
            (SAMPLED, Type::SAMPLED_IMAGE, sampled.collect()),
            (STORAGE, Type::STORAGE_IMAGE, storage.collect()),
        ];
        let buffer = |range| vk::DescriptorBufferInfo {
            buffer: self.uniforms,
            offset: 0,
            range,
        };
        let buffers: Vec<_> = match pass.constants {
            Constants::None => Vec::new(),
            Constants::Fixed | Constants::Output => vec![buffer(constants)],
            Constants::Tables(first, count) => {
                let tables = &self.tables[first..][..count];
                tables.iter().map(|&(_, size)| buffer(size)).collect()
            }
            Constants::Buffer(table) => vec![buffer(self.tables[table].1)],
        };
        let (base, kind) = match pass.constants {
            Constants::Buffer(_) => (BUFFERS, Type::STORAGE_BUFFER_DYNAMIC),
            _ => (UNIFORMS, Type::UNIFORM_BUFFER_DYNAMIC),
        };
        let write = |(binding, kind)| {
            vk::WriteDescriptorSet::default()
                .dst_set(set)
                .dst_binding(binding)
                .descriptor_type(kind)
        };
        let mut writes = Vec::new();
        for (base, kind, infos) in &images {
            let infos = (*base..).zip(infos.chunks(1));
            writes.extend(infos.map(|(binding, info)| write((binding, *kind)).image_info(info)));
        }
        let infos = (base..).zip(buffers.chunks(1));
        writes.extend(infos.map(|(binding, info)| write((binding, kind)).buffer_info(info)));
        // SAFETY: promised by the caller.
        unsafe { self.device.update_descriptor_sets(&writes, &[]) };
    }

    /// What has to be finished before a pass may start.
    fn barriers<P>(&self, pass: &Pass<P>) -> Vec<vk::ImageMemoryBarrier<'static>> {
        use vk::AccessFlags as Access;
        let access = |images: &[usize], from, to| -> Vec<_> {
            let general = [vk::ImageLayout::GENERAL; 2];
            images
                .iter()
                .map(|&i| barrier(self.images[i].0, general, [from, to]))
                .collect()
        };
        let mut barriers = access(&pass.sampled, Access::SHADER_WRITE, Access::SHADER_READ);
        let [from, to] = if pass.rewrites {
            [Access::SHADER_READ | Access::SHADER_WRITE; 2]
        } else {
            [Access::SHADER_READ, Access::SHADER_WRITE]
        };
        barriers.extend(access(&pass.storage, from, to));
        barriers
    }

    unsafe fn bind<P: Eq + Hash>(
        &mut self,
        passes: &[Pass<P>],
        programs: &HashMap<P, usize>,
        constants: u64,
    ) -> Result<()> {
        // SAFETY: self owns the pipelines.
        let sets = unsafe { self.sets(passes, programs)? };
        let written = |table| {
            passes
                .iter()
                .any(|p| p.indirect.is_some_and(|i| i.0 == table))
        };
        for (pass, set) in passes.iter().zip(sets) {
            // SAFETY: the set is new and self owns every object.
            unsafe { self.describe(pass, set, constants) };
            self.passes.push(Bound {
                program: programs[&pass.program],
                set,
                constants: pass.constants,
                barriers: self.barriers(pass),
                groups: pass.groups,
                indirect: pass.indirect.map(|(table, command)| {
                    u64::from(self.tables[table].0) + (command * COMMAND) as u64
                }),
                commands: matches!(pass.constants, Constants::Buffer(table) if written(table)),
            });
        }
        Ok(())
    }

    /// Give every owned image a layout and clear the ones that need it.
    ///
    /// # Safety
    /// `command` must be recording, and no earlier work may use the images.
    pub unsafe fn initialize(&self, command: vk::CommandBuffer) {
        use vk::{AccessFlags as Access, ImageLayout as Layout, PipelineStageFlags as Stage};
        let clear = Layout::TRANSFER_DST_OPTIMAL;
        let with = |origin: fn(&Origin) -> bool| {
            let images = self.images.iter();
            images.filter(move |(_, d)| origin(&d.origin))
        };
        let cleared = || {
            with(|o| matches!(o, Origin::Black | Origin::Cleared(_))).map(|&(image, d)| {
                let value = match d.origin {
                    Origin::Cleared(value) => value,
                    _ => 0,
                };
                (image, value)
            })
        };
        let mut first: Vec<_> = with(|o| *o == Origin::Scratch)
            .map(|&(image, _)| {
                barrier(
                    image,
                    [Layout::UNDEFINED, Layout::GENERAL],
                    [Access::empty(), Access::SHADER_READ | Access::SHADER_WRITE],
                )
            })
            .collect();
        first.extend(cleared().map(|(image, _)| {
            barrier(
                image,
                [Layout::UNDEFINED, clear],
                [Access::empty(), Access::TRANSFER_WRITE],
            )
        }));
        let last: Vec<_> = cleared()
            .map(|(image, _)| {
                barrier(
                    image,
                    [clear, Layout::GENERAL],
                    [
                        Access::TRANSFER_WRITE,
                        Access::SHADER_READ | Access::SHADER_WRITE,
                    ],
                )
            })
            .collect();
        let d = &self.device;
        let none = vk::DependencyFlags::empty();
        // SAFETY: recording is the caller's contract. All images are owned.
        unsafe {
            let stages = COMPUTE | Stage::TRANSFER;
            d.cmd_pipeline_barrier(command, stages, stages, none, &[], &[], &first);
            for (image, value) in cleared() {
                let value = vk::ClearColorValue {
                    uint32: [value, 0, 0, 0],
                };
                d.cmd_clear_color_image(command, image, clear, &value, &[RANGE]);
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
                // The last pair may still read the commands that this one writes.
                let [mut from, mut to] = [COMPUTE; 2];
                let mut memory = Vec::new();
                if passes.iter().any(|p| p.commands) {
                    from |= vk::PipelineStageFlags::DRAW_INDIRECT;
                }
                if passes.iter().any(|p| p.indirect.is_some()) {
                    to |= vk::PipelineStageFlags::DRAW_INDIRECT;
                    memory.push(
                        vk::MemoryBarrier::default()
                            .src_access_mask(vk::AccessFlags::SHADER_WRITE)
                            .dst_access_mask(vk::AccessFlags::INDIRECT_COMMAND_READ),
                    );
                }
                d.cmd_pipeline_barrier(command, from, to, none, &memory, &[], &barriers);
                for pass in passes {
                    let pipeline = &self.pipelines[pass.program];
                    let offsets: Vec<_> = match pass.constants {
                        Constants::None => Vec::new(),
                        Constants::Fixed => vec![0],
                        Constants::Output => vec![output],
                        Constants::Tables(first, count) => {
                            let tables = &self.tables[first..][..count];
                            tables.iter().map(|&(offset, _)| offset).collect()
                        }
                        Constants::Buffer(table) => vec![self.tables[table].0],
                    };
                    let bind = vk::PipelineBindPoint::COMPUTE;
                    d.cmd_bind_descriptor_sets(
                        command,
                        bind,
                        pipeline.layout,
                        0,
                        &[pass.set],
                        &offsets,
                    );
                    // The second half writes other images behind the same
                    // barrier, so nothing separates the two dispatches.
                    for handle in [pipeline.main].into_iter().chain(pipeline.second) {
                        d.cmd_bind_pipeline(command, bind, handle);
                        if let Some(offset) = pass.indirect {
                            d.cmd_dispatch_indirect(command, self.uniforms, offset);
                        } else {
                            d.cmd_dispatch(command, pass.groups.width, pass.groups.height, 1);
                        }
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
            for &view in self.views.iter().chain(self.fractions.values()) {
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
