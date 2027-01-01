// SPDX-License-Identifier: GPL-3.0-only
use super::Result;
use ash::{khr, vk};
use fgvk_dispatch::handles::Handles;

pub struct Gpu {
    pub d: ash::Device,
    pub family: u32,
    pub queue: vk::Queue,
    pub memory: vk::PhysicalDeviceMemoryProperties,
    pub mem_fd: khr::external_memory_fd::Device,
    pub sem_fd: khr::external_semaphore_fd::Device,
    pub handles: Handles,
    pool: vk::CommandPool,
    owns_device: bool,
}

impl Gpu {
    pub fn open(
        instance: &ash::Instance,
        physical: vk::PhysicalDevice,
        family: u32,
        display: bool,
        half: bool,
        graphics: Option<u32>,
    ) -> Result<Self> {
        let q: Vec<_> = std::iter::once(family)
            .chain(graphics)
            .map(|family| {
                vk::DeviceQueueCreateInfo::default()
                    .queue_family_index(family)
                    .queue_priorities(&[1.0])
            })
            .collect();
        let mut names = vec![
            khr::external_memory_fd::NAME.as_ptr(),
            khr::external_semaphore_fd::NAME.as_ptr(),
        ];
        if display {
            names.push(khr::swapchain::NAME.as_ptr());
        }
        let mut features =
            vk::PhysicalDeviceFeatures::default().shader_storage_image_extended_formats(display);
        let mut timeline =
            vk::PhysicalDeviceTimelineSemaphoreFeatures::default().timeline_semaphore(true);
        let mut subgroup =
            vk::PhysicalDeviceSubgroupSizeControlFeatures::default().subgroup_size_control(true);
        let mut f16 = vk::PhysicalDeviceShaderFloat16Int8Features::default().shader_float16(true);
        let mut model = vk::PhysicalDeviceVulkanMemoryModelFeatures::default()
            .vulkan_memory_model(true)
            .vulkan_memory_model_device_scope(true);
        let mut matrix =
            vk::PhysicalDeviceCooperativeMatrixFeaturesKHR::default().cooperative_matrix(true);
        let mut info = vk::DeviceCreateInfo::default().queue_create_infos(&q);
        if display {
            features.shader_storage_image_write_without_format = vk::TRUE;
            info = info.push_next(&mut timeline).push_next(&mut subgroup);
            if half {
                names.push(khr::cooperative_matrix::NAME.as_ptr());
                info = info
                    .push_next(&mut f16)
                    .push_next(&mut model)
                    .push_next(&mut matrix);
            }
        }
        let info = info
            .enabled_extension_names(&names)
            .enabled_features(&features);
        // SAFETY: lifetime of every extension name, queue and feature covers
        // creation. Both logical devices use the same physical handle.
        let d = unsafe { instance.create_device(physical, &info, None)? };
        Self::queue_view(instance, physical, d, family, true)
    }

    pub fn graphics(
        &self,
        instance: &ash::Instance,
        physical: vk::PhysicalDevice,
        family: u32,
    ) -> Result<Self> {
        Self::queue_view(instance, physical, self.d.clone(), family, false)
    }

    fn queue_view(
        instance: &ash::Instance,
        physical: vk::PhysicalDevice,
        d: ash::Device,
        family: u32,
        owns_device: bool,
    ) -> Result<Self> {
        // SAFETY: the specified family was requested at device creation.
        unsafe {
            let mut handles = Handles::default();
            let pool = handles.commands(
                &d,
                &vk::CommandPoolCreateInfo::default()
                    .queue_family_index(family)
                    .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER),
            )?;
            Ok(Self {
                family,
                pool,
                handles,
                owns_device,
                queue: d.get_device_queue(family, 0),
                memory: instance.get_physical_device_memory_properties(physical),
                mem_fd: khr::external_memory_fd::Device::new(instance, &d),
                sem_fd: khr::external_semaphore_fd::Device::new(instance, &d),
                d,
            })
        }
    }

    pub fn command(&self) -> Result<vk::CommandBuffer> {
        let desc = vk::CommandBufferAllocateInfo::default()
            .command_pool(self.pool)
            .command_buffer_count(1);
        // SAFETY: a private pool on the named queue family.
        Ok(unsafe { self.d.allocate_command_buffers(&desc)?[0] })
    }

    pub fn start(&self, c: vk::CommandBuffer) -> Result<()> {
        // SAFETY: callers reuse a command only after its fence.
        unsafe {
            self.d
                .begin_command_buffer(c, &vk::CommandBufferBeginInfo::default())?;
        }
        Ok(())
    }

    pub fn submit(
        &self,
        c: vk::CommandBuffer,
        wait: &[vk::Semaphore],
        signals: &[vk::Semaphore],
        values: &[u64],
        fence: vk::Fence,
    ) -> Result<()> {
        let masks = [vk::PipelineStageFlags::ALL_COMMANDS; 3];
        let commands = [c];
        let zero = [0; 3];
        let mut timeline = vk::TimelineSemaphoreSubmitInfo::default()
            .wait_semaphore_values(&zero[..wait.len()])
            .signal_semaphore_values(values);
        let mut submit = vk::SubmitInfo::default()
            .command_buffers(&commands)
            .wait_semaphores(wait)
            .wait_dst_stage_mask(&masks[..wait.len()])
            .signal_semaphores(signals);
        if !values.is_empty() {
            assert_eq!(values.len(), signals.len());
            submit = submit.push_next(&mut timeline);
        }
        // SAFETY: the single producer owns the queue. Each semaphore belongs
        // to this device even where its payload is shared.
        unsafe {
            self.d.end_command_buffer(c)?;
            self.d.queue_submit(self.queue, &[submit], fence)?;
        }
        Ok(())
    }

    pub fn idle(&self) -> Result<()> {
        // SAFETY: all submissions have been issued by this thread.
        unsafe {
            self.d.device_wait_idle()?;
        }
        Ok(())
    }

    pub fn destroy(self) {
        // SAFETY: the driver calls this after draining and closing child objects.
        unsafe {
            self.handles.free(&self.d);
            if self.owns_device {
                self.d.destroy_device(None);
            }
        }
    }
}
