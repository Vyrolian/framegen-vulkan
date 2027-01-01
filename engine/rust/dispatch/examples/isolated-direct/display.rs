// SPDX-License-Identifier: GPL-3.0-only
use super::{Gpu, Result, FORMAT, RANGE};
use ash::{
    khr,
    vk::{self, AccessFlags as Access, ImageLayout as Layout, PipelineStageFlags as Stage},
};
use fgvk_dispatch::handles::memory_type;

pub struct Screen {
    pub wsi: khr::swapchain::Device,
    pub handle: vk::SwapchainKHR,
    pub images: Vec<vk::Image>,
    pub ready: Vec<vk::Semaphore>,
    pub extent: vk::Extent2D,
}

impl Screen {
    pub fn open(
        instance: &ash::Instance,
        physical: vk::PhysicalDevice,
        surface: &khr::surface::Instance,
        window: vk::SurfaceKHR,
        gpu: &mut Gpu,
        extent: vk::Extent2D,
        verify: bool,
    ) -> Result<Self> {
        let wsi = khr::swapchain::Device::new(instance, &gpu.d);
        // SAFETY: the display device and the live surface have the same instance.
        unsafe {
            let caps = surface.get_physical_device_surface_capabilities(physical, window)?;
            let formats = surface.get_physical_device_surface_formats(physical, window)?;
            let modes = surface.get_physical_device_surface_present_modes(physical, window)?;
            let space = vk::ColorSpaceKHR::SRGB_NONLINEAR;
            let mut usage = vk::ImageUsageFlags::STORAGE | vk::ImageUsageFlags::TRANSFER_DST;
            if verify {
                usage |= vk::ImageUsageFlags::TRANSFER_SRC;
            }
            if !formats
                .iter()
                .any(|f| f.format == FORMAT && f.color_space == space)
                || !caps.supported_usage_flags.contains(usage)
                || !caps
                    .supported_composite_alpha
                    .contains(vk::CompositeAlphaFlagsKHR::OPAQUE)
                || !modes.contains(&vk::PresentModeKHR::MAILBOX)
                || !caps
                    .supported_transforms
                    .contains(vk::SurfaceTransformFlagsKHR::IDENTITY)
            {
                return Err("display does not support native RGBA8 storage + MAILBOX".into());
            }
            let count = 7.max(caps.min_image_count + 1);
            if caps.max_image_count > 0 && count > caps.max_image_count {
                return Err("insufficient display images".into());
            }
            let info = vk::SwapchainCreateInfoKHR::default()
                .surface(window)
                .min_image_count(count)
                .image_format(FORMAT)
                .image_color_space(space)
                .image_extent(extent)
                .image_array_layers(1)
                .image_usage(usage)
                .image_sharing_mode(vk::SharingMode::EXCLUSIVE)
                .pre_transform(vk::SurfaceTransformFlagsKHR::IDENTITY)
                .composite_alpha(vk::CompositeAlphaFlagsKHR::OPAQUE)
                .present_mode(vk::PresentModeKHR::MAILBOX)
                .clipped(true);
            let handle = wsi.create_swapchain(&info, None)?;
            let images = wsi.get_swapchain_images(handle)?;
            let ready = images
                .iter()
                .map(|_| gpu.handles.semaphore(&gpu.d))
                .collect::<std::result::Result<_, _>>()?;
            Ok(Self {
                wsi,
                handle,
                images,
                ready,
                extent,
            })
        }
    }

    pub fn acquire(&self, acquire: vk::Semaphore) -> Result<usize> {
        // SAFETY: the binary is no longer used by its previous submission.
        let (index, _) = unsafe {
            self.wsi
                .acquire_next_image(self.handle, 2_000_000_000, acquire, vk::Fence::null())?
        };
        Ok(index as usize)
    }

    pub fn present(&self, queue: vk::Queue, index: usize) -> Result<()> {
        let swapchains = [self.handle];
        let images = [index as u32];
        let waits = [self.ready[index]];
        let info = vk::PresentInfoKHR::default()
            .swapchains(&swapchains)
            .image_indices(&images)
            .wait_semaphores(&waits);
        // SAFETY: exactly one wait per signalled image. Reacquisition of the
        // same image protects reuse of its presentation semaphore.
        unsafe {
            self.wsi.queue_present(queue, &info)?;
        }
        Ok(())
    }

    pub fn copy(&self, gpu: &Gpu, cmd: vk::CommandBuffer, src: vk::Image, index: usize) {
        let dst = self.images[index];
        transition(
            gpu,
            cmd,
            dst,
            Layout::UNDEFINED,
            Layout::TRANSFER_DST_OPTIMAL,
        );
        let sub = vk::ImageSubresourceLayers::default()
            .aspect_mask(vk::ImageAspectFlags::COLOR)
            .layer_count(1);
        let region = vk::ImageCopy::default()
            .src_subresource(sub)
            .dst_subresource(sub)
            .extent(self.extent.into());
        // SAFETY: matching single-plane RGBA8 images. The submit waits for
        // the acquisition. Source stays in GENERAL while shared with Sleet.
        unsafe {
            gpu.d.cmd_copy_image(
                cmd,
                src,
                Layout::GENERAL,
                dst,
                Layout::TRANSFER_DST_OPTIMAL,
                &[region],
            );
        }
        transition(
            gpu,
            cmd,
            dst,
            Layout::TRANSFER_DST_OPTIMAL,
            Layout::PRESENT_SRC_KHR,
        );
    }
}

fn transition(gpu: &Gpu, cmd: vk::CommandBuffer, image: vk::Image, old: Layout, new: Layout) {
    let rw = Access::MEMORY_WRITE | Access::MEMORY_READ;
    let barrier = vk::ImageMemoryBarrier::default()
        .image(image)
        .subresource_range(RANGE)
        .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
        .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
        .old_layout(old)
        .new_layout(new)
        .src_access_mask(if old == Layout::UNDEFINED {
            Access::empty()
        } else {
            rw
        })
        .dst_access_mask(if new == Layout::PRESENT_SRC_KHR {
            Access::empty()
        } else {
            rw
        });
    // SAFETY: the display device owns these images for the entire recording.
    unsafe {
        gpu.d.cmd_pipeline_barrier(
            cmd,
            Stage::ALL_COMMANDS,
            Stage::ALL_COMMANDS,
            vk::DependencyFlags::empty(),
            &[],
            &[],
            &[barrier],
        );
    }
}

/// Only used by the pixel comparison, never by the timed test.
pub struct Readback {
    buffer: vk::Buffer,
    memory: vk::DeviceMemory,
    bytes: usize,
}
impl Readback {
    pub fn new(gpu: &mut Gpu, extent: vk::Extent2D) -> Result<Self> {
        let bytes = extent.width as usize * extent.height as usize * 4;
        // SAFETY: local handles and one host-coherent allocation for this buffer.
        unsafe {
            let buffer = gpu.handles.buffer(
                &gpu.d,
                &vk::BufferCreateInfo::default()
                    .size(bytes as u64)
                    .usage(vk::BufferUsageFlags::TRANSFER_DST),
            )?;
            let req = gpu.d.get_buffer_memory_requirements(buffer);
            let ty = memory_type(
                &gpu.memory,
                req.memory_type_bits,
                vk::MemoryPropertyFlags::HOST_COHERENT | vk::MemoryPropertyFlags::HOST_VISIBLE,
            )
            .ok_or("no readback memory")?;
            let memory = gpu.handles.memory(
                &gpu.d,
                &vk::MemoryAllocateInfo::default()
                    .allocation_size(req.size)
                    .memory_type_index(ty),
            )?;
            gpu.d.bind_buffer_memory(buffer, memory, 0)?;
            Ok(Self {
                buffer,
                memory,
                bytes,
            })
        }
    }
    pub fn record(&self, gpu: &Gpu, cmd: vk::CommandBuffer, screen: &Screen, index: usize) {
        let image = screen.images[index];
        transition(
            gpu,
            cmd,
            image,
            Layout::PRESENT_SRC_KHR,
            Layout::TRANSFER_SRC_OPTIMAL,
        );
        let region = vk::BufferImageCopy::default()
            .image_subresource(
                vk::ImageSubresourceLayers::default()
                    .aspect_mask(vk::ImageAspectFlags::COLOR)
                    .layer_count(1),
            )
            .image_extent(screen.extent.into());
        // SAFETY: the full image fits this buffer. No CPU read until the fence.
        unsafe {
            gpu.d.cmd_copy_image_to_buffer(
                cmd,
                image,
                Layout::TRANSFER_SRC_OPTIMAL,
                self.buffer,
                &[region],
            );
            let host = vk::MemoryBarrier::default()
                .src_access_mask(Access::TRANSFER_WRITE)
                .dst_access_mask(Access::HOST_READ);
            gpu.d.cmd_pipeline_barrier(
                cmd,
                Stage::TRANSFER,
                Stage::HOST,
                vk::DependencyFlags::empty(),
                &[host],
                &[],
                &[],
            );
        }
        transition(
            gpu,
            cmd,
            image,
            Layout::TRANSFER_SRC_OPTIMAL,
            Layout::PRESENT_SRC_KHR,
        );
    }
    pub fn pixels(&self, gpu: &Gpu) -> Result<Vec<u8>> {
        // SAFETY: caller waited for this frame. The slice dies before unmapping.
        unsafe {
            let ptr = gpu.d.map_memory(
                self.memory,
                0,
                self.bytes as u64,
                vk::MemoryMapFlags::empty(),
            )?;
            let data = std::slice::from_raw_parts(ptr.cast::<u8>(), self.bytes).to_owned();
            gpu.d.unmap_memory(self.memory);
            Ok(data)
        }
    }
}
