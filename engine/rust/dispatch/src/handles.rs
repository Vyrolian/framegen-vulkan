// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! Owns the Vulkan objects of one lifetime. Each object is recorded as soon
//! as it exists, so a setup that fails halfway and a type that gains a member
//! cannot forget one.
//!
//! Nothing here frees on drop. Only the owner can know that the GPU is done,
//! and after a failed wait it has to leak instead.
use ash::vk;
use std::io::Write;

type Result<T> = std::result::Result<T, vk::Result>;

enum Object {
    Buffer(vk::Buffer),
    Commands(vk::CommandPool),
    Descriptors(vk::DescriptorPool),
    Fence(vk::Fence),
    Image(vk::Image),
    Memory(vk::DeviceMemory),
    Pipeline(vk::Pipeline),
    PipelineLayout(vk::PipelineLayout),
    Queries(vk::QueryPool),
    Semaphore(vk::Semaphore),
    SetLayout(vk::DescriptorSetLayout),
}

/// Every call must name the same live device.
#[derive(Default)]
#[must_use = "free after the last use on the GPU"]
pub struct Handles(Vec<Object>);

/// The first allowed type with these flags.
pub fn memory_type(
    memory: &vk::PhysicalDeviceMemoryProperties,
    allowed: u32,
    flags: vk::MemoryPropertyFlags,
) -> Option<u32> {
    memory_types(memory, allowed, flags).next()
}

pub fn memory_types(
    memory: &vk::PhysicalDeviceMemoryProperties,
    allowed: u32,
    flags: vk::MemoryPropertyFlags,
) -> impl Iterator<Item = u32> + '_ {
    (0..memory.memory_type_count).filter(move |&i| {
        allowed & (1 << i) != 0
            && memory.memory_types[i as usize]
                .property_flags
                .contains(flags)
    })
}

impl Handles {
    fn keep<T: Copy>(&mut self, created: Result<T>, object: impl Fn(T) -> Object) -> Result<T> {
        let handle = created?;
        self.0.push(object(handle));
        Ok(handle)
    }

    /// # Safety
    /// As for vkCreateFence.
    pub unsafe fn fence(&mut self, device: &ash::Device) -> Result<vk::Fence> {
        let info = vk::FenceCreateInfo::default();
        // SAFETY: guaranteed by the caller.
        self.keep(unsafe { device.create_fence(&info, None) }, Object::Fence)
    }

    /// # Safety
    /// As for vkCreateSemaphore.
    pub unsafe fn semaphore(&mut self, device: &ash::Device) -> Result<vk::Semaphore> {
        let info = vk::SemaphoreCreateInfo::default();
        // SAFETY: guaranteed by the caller.
        let created = unsafe { device.create_semaphore(&info, None) };
        self.keep(created, Object::Semaphore)
    }

    /// # Safety
    /// As for vkCreateSemaphore. The device enabled timelines.
    pub unsafe fn timeline(&mut self, device: &ash::Device) -> Result<vk::Semaphore> {
        let mut kind =
            vk::SemaphoreTypeCreateInfo::default().semaphore_type(vk::SemaphoreType::TIMELINE);
        let info = vk::SemaphoreCreateInfo::default().push_next(&mut kind);
        // SAFETY: guaranteed by the caller.
        let created = unsafe { device.create_semaphore(&info, None) };
        self.keep(created, Object::Semaphore)
    }

    /// # Safety
    /// As for vkCreateCommandPool.
    pub unsafe fn commands(
        &mut self,
        device: &ash::Device,
        info: &vk::CommandPoolCreateInfo<'_>,
    ) -> Result<vk::CommandPool> {
        // SAFETY: guaranteed by the caller.
        let created = unsafe { device.create_command_pool(info, None) };
        self.keep(created, Object::Commands)
    }

    /// # Safety
    /// As for vkCreateQueryPool.
    pub unsafe fn queries(
        &mut self,
        device: &ash::Device,
        info: &vk::QueryPoolCreateInfo<'_>,
    ) -> Result<vk::QueryPool> {
        // SAFETY: guaranteed by the caller.
        let created = unsafe { device.create_query_pool(info, None) };
        self.keep(created, Object::Queries)
    }

    /// # Safety
    /// As for vkCreateDescriptorPool.
    pub unsafe fn descriptors(
        &mut self,
        device: &ash::Device,
        info: &vk::DescriptorPoolCreateInfo<'_>,
    ) -> Result<vk::DescriptorPool> {
        // SAFETY: guaranteed by the caller.
        let created = unsafe { device.create_descriptor_pool(info, None) };
        self.keep(created, Object::Descriptors)
    }

    /// # Safety
    /// As for vkCreateDescriptorSetLayout.
    pub unsafe fn set_layout(
        &mut self,
        device: &ash::Device,
        info: &vk::DescriptorSetLayoutCreateInfo<'_>,
    ) -> Result<vk::DescriptorSetLayout> {
        // SAFETY: guaranteed by the caller.
        let created = unsafe { device.create_descriptor_set_layout(info, None) };
        self.keep(created, Object::SetLayout)
    }

    /// # Safety
    /// As for vkCreatePipelineLayout.
    pub unsafe fn pipeline_layout(
        &mut self,
        device: &ash::Device,
        info: &vk::PipelineLayoutCreateInfo<'_>,
    ) -> Result<vk::PipelineLayout> {
        // SAFETY: guaranteed by the caller.
        let created = unsafe { device.create_pipeline_layout(info, None) };
        self.keep(created, Object::PipelineLayout)
    }

    /// A compute pipeline from the entry point `main`. `constant` is its
    /// specialization constant 0.
    ///
    /// # Safety
    /// The code is valid SPIR-V for this device and fits the layout.
    pub unsafe fn compute(
        &mut self,
        device: &ash::Device,
        layout: vk::PipelineLayout,
        code: &[u32],
        constant: u32,
    ) -> Result<vk::Pipeline> {
        let info = vk::ShaderModuleCreateInfo::default().code(code);
        let entries = [vk::SpecializationMapEntry::default().size(size_of::<u32>())];
        let data = constant.to_ne_bytes();
        let constants = vk::SpecializationInfo::default()
            .map_entries(&entries)
            .data(&data);
        // SAFETY: guaranteed by the caller. The pipeline keeps no reference
        // to the module.
        let created = unsafe {
            let module = device.create_shader_module(&info, None)?;
            let stage = vk::PipelineShaderStageCreateInfo::default()
                .stage(vk::ShaderStageFlags::COMPUTE)
                .module(module)
                .specialization_info(&constants)
                .name(c"main");
            let info = vk::ComputePipelineCreateInfo::default()
                .stage(stage)
                .layout(layout);
            let created = device.create_compute_pipelines(vk::PipelineCache::null(), &[info], None);
            device.destroy_shader_module(module, None);
            created
        };
        let pipeline = created.map(|made| made[0]).map_err(|(_, error)| error);
        self.keep(pipeline, Object::Pipeline)
    }

    /// A buffer without memory.
    ///
    /// # Safety
    /// As for vkCreateBuffer.
    pub unsafe fn buffer(
        &mut self,
        device: &ash::Device,
        info: &vk::BufferCreateInfo<'_>,
    ) -> Result<vk::Buffer> {
        // SAFETY: guaranteed by the caller.
        let created = unsafe { device.create_buffer(info, None) };
        self.keep(created, Object::Buffer)
    }

    /// # Safety
    /// As for vkAllocateMemory.
    pub unsafe fn memory(
        &mut self,
        device: &ash::Device,
        info: &vk::MemoryAllocateInfo<'_>,
    ) -> Result<vk::DeviceMemory> {
        // SAFETY: guaranteed by the caller.
        let allocated = unsafe { device.allocate_memory(info, None) };
        self.keep(allocated, Object::Memory)
    }

    /// An image with its own memory on the GPU.
    ///
    /// # Safety
    /// As for vkCreateImage. The memory properties belong to this device.
    pub unsafe fn image(
        &mut self,
        device: &ash::Device,
        memory: &vk::PhysicalDeviceMemoryProperties,
        info: &vk::ImageCreateInfo<'_>,
    ) -> Result<vk::Image> {
        // SAFETY: guaranteed by the caller.
        let image = self.keep(unsafe { device.create_image(info, None) }, Object::Image)?;
        // SAFETY: the image was just created on this device.
        let needs = unsafe { device.get_image_memory_requirements(image) };
        let local = vk::MemoryPropertyFlags::DEVICE_LOCAL;
        let index = memory_type(memory, needs.memory_type_bits, local)
            .ok_or(vk::Result::ERROR_FEATURE_NOT_PRESENT)?;
        let info = vk::MemoryAllocateInfo::default()
            .allocation_size(needs.size)
            .memory_type_index(index);
        // SAFETY: a size and type that the driver allows for this image.
        let allocation = unsafe { self.memory(device, &info)? };
        // SAFETY: both are new, and the allocation is only for this image.
        unsafe { device.bind_image_memory(image, allocation, 0)? };
        Ok(image)
    }

    /// # Safety
    /// The GPU has finished with every object, or the device is lost. The
    /// device is still live.
    pub unsafe fn free(mut self, device: &ash::Device) {
        // In order of creation: an image or buffer goes before its memory.
        for object in std::mem::take(&mut self.0) {
            // SAFETY: guaranteed by the caller. Each object is freed once.
            unsafe {
                match object {
                    Object::Buffer(buffer) => device.destroy_buffer(buffer, None),
                    Object::Commands(pool) => device.destroy_command_pool(pool, None),
                    Object::Descriptors(pool) => device.destroy_descriptor_pool(pool, None),
                    Object::Fence(fence) => device.destroy_fence(fence, None),
                    Object::Image(image) => device.destroy_image(image, None),
                    Object::Memory(memory) => device.free_memory(memory, None),
                    Object::Pipeline(pipeline) => device.destroy_pipeline(pipeline, None),
                    Object::PipelineLayout(layout) => {
                        device.destroy_pipeline_layout(layout, None);
                    }
                    Object::Queries(pool) => device.destroy_query_pool(pool, None),
                    Object::Semaphore(semaphore) => device.destroy_semaphore(semaphore, None),
                    Object::SetLayout(layout) => {
                        device.destroy_descriptor_set_layout(layout, None);
                    }
                }
            }
        }
    }
}

impl Drop for Handles {
    fn drop(&mut self) {
        if !self.0.is_empty() {
            let _ = writeln!(
                std::io::stderr(),
                "framegen-vulkan: leaked {} Vulkan objects that the GPU may still use",
                self.0.len()
            );
        }
    }
}
