// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! The device, copies and barriers that the backend probes share.
use ash::vk::{
    self, AccessFlags as Access, ImageLayout as Layout, ImageUsageFlags as Usage,
    MemoryPropertyFlags as Memory, PipelineStageFlags as Stage,
};
use fgvk_backend::flow::{Lanes, Support, LANES};

/// Not every probe uses all of it.
#[allow(dead_code)]
pub struct Gpu {
    pub entry: ash::Entry,
    pub instance: ash::Instance,
    pub physical: vk::PhysicalDevice,
    pub device: ash::Device,
    pub memory: vk::PhysicalDeviceMemoryProperties,
    pub family: u32,
    pub queue: vk::Queue,
    pub pool: vk::CommandPool,
    pub extent: vk::Extent2D,
    /// What Sleet gets here. NO_MATRICES leaves the matrices out.
    pub sleet: Support,
}

impl Gpu {
    /// The first device with one compute queue, and what the models need.
    pub fn open(extent: vk::Extent2D, fp16: bool, sleet: bool) -> Self {
        let entry = ash::Entry::linked();
        // SAFETY: new objects, used by a single-threaded diagnostic only.
        unsafe {
            let app = vk::ApplicationInfo::default().api_version(vk::API_VERSION_1_3);
            let info = vk::InstanceCreateInfo::default().application_info(&app);
            let instance = entry.create_instance(&info, None).unwrap();
            let physical = instance.enumerate_physical_devices().unwrap()[0];
            let family = instance
                .get_physical_device_queue_family_properties(physical)
                .iter()
                .position(|f| f.queue_flags.contains(vk::QueueFlags::COMPUTE))
                .unwrap() as u32;
            let queues = [vk::DeviceQueueCreateInfo::default()
                .queue_family_index(family)
                .queue_priorities(&[1.0])];
            let features =
                vk::PhysicalDeviceFeatures::default().shader_storage_image_extended_formats(true);
            let mut timeline =
                vk::PhysicalDeviceTimelineSemaphoreFeatures::default().timeline_semaphore(true);
            let mut half =
                vk::PhysicalDeviceShaderFloat16Int8Features::default().shader_float16(true);
            let mut memory = vk::PhysicalDeviceVulkanMemoryModelFeatures::default()
                .vulkan_memory_model(true)
                .vulkan_memory_model_device_scope(true);
            let mut matrix =
                vk::PhysicalDeviceCooperativeMatrixFeaturesKHR::default().cooperative_matrix(true);
            let mut range = vk::PhysicalDeviceSubgroupSizeControlProperties::default();
            let mut properties = vk::PhysicalDeviceProperties2::default().push_next(&mut range);
            instance.get_physical_device_properties2(physical, &mut properties);
            let native = [range.min_subgroup_size, range.max_subgroup_size] == [LANES; 2];
            let name = ash::khr::cooperative_matrix::NAME;
            let known = instance
                .enumerate_device_extension_properties(physical)
                .unwrap()
                .iter()
                .any(|e| e.extension_name_as_c_str() == Ok(name));
            let support = Support {
                lanes: if native {
                    Lanes::Native
                } else {
                    Lanes::Required
                },
                matrices: known && std::env::var_os("NO_MATRICES").is_none(),
                wide: std::env::var_os("NO_WIDE").is_none(),
            };
            let mut control = vk::PhysicalDeviceSubgroupSizeControlFeatures::default()
                .subgroup_size_control(true);
            let names = [name.as_ptr()];
            let mut info = vk::DeviceCreateInfo::default()
                .enabled_features(&features)
                .queue_create_infos(&queues)
                .push_next(&mut timeline);
            if fp16 {
                info = info.push_next(&mut half);
            }
            if sleet && !native {
                info = info.push_next(&mut control);
            }
            if fp16 && sleet && support.matrices {
                info = info
                    .push_next(&mut memory)
                    .push_next(&mut matrix)
                    .enabled_extension_names(&names);
            }
            let device = instance.create_device(physical, &info, None).unwrap();
            let info = vk::CommandPoolCreateInfo::default().queue_family_index(family);
            Self {
                memory: instance.get_physical_device_memory_properties(physical),
                family,
                queue: device.get_device_queue(family, 0),
                pool: device.create_command_pool(&info, None).unwrap(),
                extent,
                sleet: support,
                device,
                physical,
                instance,
                entry,
            }
        }
    }

    pub fn close(self) {
        // SAFETY: the caller destroyed everything else and all work is done.
        unsafe {
            self.device.destroy_command_pool(self.pool, None);
            self.device.destroy_device(None);
            self.instance.destroy_instance(None);
        }
    }

    pub fn allocate(&self, need: vk::MemoryRequirements, flags: Memory) -> vk::DeviceMemory {
        let kind = (0..self.memory.memory_type_count)
            .find(|&i| {
                need.memory_type_bits & (1 << i) != 0
                    && self.memory.memory_types[i as usize]
                        .property_flags
                        .contains(flags)
            })
            .unwrap();
        let info = vk::MemoryAllocateInfo::default()
            .allocation_size(need.size)
            .memory_type_index(kind);
        // SAFETY: the type comes from this resource's own requirements.
        unsafe { self.device.allocate_memory(&info, None).unwrap() }
    }

    pub fn buffer(&self, size: usize) -> (vk::Buffer, vk::DeviceMemory, *mut u8) {
        let info = vk::BufferCreateInfo::default()
            .size(size as u64)
            .usage(vk::BufferUsageFlags::TRANSFER_SRC | vk::BufferUsageFlags::TRANSFER_DST);
        // SAFETY: new resources on a live device.
        unsafe {
            let buffer = self.device.create_buffer(&info, None).unwrap();
            let need = self.device.get_buffer_memory_requirements(buffer);
            let flags = Memory::HOST_VISIBLE | Memory::HOST_COHERENT;
            let memory = self.allocate(need, flags);
            self.device.bind_buffer_memory(buffer, memory, 0).unwrap();
            let map = vk::MemoryMapFlags::empty();
            let pointer = self.device.map_memory(memory, 0, vk::WHOLE_SIZE, map);
            (buffer, memory, pointer.unwrap().cast())
        }
    }

    pub fn image(&self, format: vk::Format, usage: Usage) -> (vk::Image, vk::DeviceMemory) {
        let info = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(format)
            .extent(self.extent.into())
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .usage(usage | Usage::STORAGE | Usage::SAMPLED);
        // SAFETY: new resources on a live device.
        unsafe {
            let image = self.device.create_image(&info, None).unwrap();
            let need = self.device.get_image_memory_requirements(image);
            let memory = self.allocate(need, Memory::DEVICE_LOCAL);
            self.device.bind_image_memory(image, memory, 0).unwrap();
            (image, memory)
        }
    }

    /// Submit one copy, wait for `wait` first, then signal the next value.
    pub fn copy(
        &self,
        timeline: vk::Semaphore,
        wait: u64,
        signal: bool,
        record: impl FnOnce(vk::CommandBuffer),
    ) {
        let d = &self.device;
        let values = [wait, wait + 1];
        let semaphores = [timeline];
        let signals = &semaphores[..usize::from(signal)];
        let mut info = vk::TimelineSemaphoreSubmitInfo::default()
            .wait_semaphore_values(&values[..1])
            .signal_semaphore_values(&values[1..][..usize::from(signal)]);
        // SAFETY: a new command buffer. The single queue is used from here only.
        unsafe {
            let allocate = vk::CommandBufferAllocateInfo::default()
                .command_pool(self.pool)
                .command_buffer_count(1);
            let commands = d.allocate_command_buffers(&allocate).unwrap();
            d.begin_command_buffer(commands[0], &vk::CommandBufferBeginInfo::default())
                .unwrap();
            record(commands[0]);
            d.end_command_buffer(commands[0]).unwrap();
            let submit = vk::SubmitInfo::default()
                .push_next(&mut info)
                .wait_semaphores(&semaphores)
                .wait_dst_stage_mask(&[Stage::ALL_COMMANDS])
                .command_buffers(&commands)
                .signal_semaphores(signals);
            d.queue_submit(self.queue, &[submit], vk::Fence::null())
                .unwrap();
        }
    }

    pub fn transition(
        &self,
        c: vk::CommandBuffer,
        image: vk::Image,
        l: [Layout; 2],
        a: [Access; 2],
    ) {
        let barrier = vk::ImageMemoryBarrier::default()
            .image(image)
            .old_layout(l[0])
            .new_layout(l[1])
            .src_access_mask(a[0])
            .dst_access_mask(a[1])
            .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .subresource_range(vk::ImageSubresourceRange {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                level_count: 1,
                layer_count: 1,
                ..Default::default()
            });
        let stage = Stage::TRANSFER;
        let none = vk::DependencyFlags::empty();
        // SAFETY: recording into the caller's command buffer.
        unsafe {
            self.device
                .cmd_pipeline_barrier(c, stage, stage, none, &[], &[], &[barrier]);
        }
    }

    pub fn region(&self, offset: usize) -> vk::BufferImageCopy {
        vk::BufferImageCopy::default()
            .buffer_offset(offset as u64)
            .image_subresource(vk::ImageSubresourceLayers {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                layer_count: 1,
                ..Default::default()
            })
            .image_extent(self.extent.into())
    }
}
