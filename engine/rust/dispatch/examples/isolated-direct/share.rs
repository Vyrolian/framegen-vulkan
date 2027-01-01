// SPDX-License-Identifier: GPL-3.0-only
//! Two views of one source allocation on the same physical GPU. FD ownership
//! transfers only on successful import. No swapchain allocation is exported.
use super::{Gpu, FORMAT, RANGE};
use ash::vk;
use fgvk_dispatch::handles::memory_type;
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd};

const MEMORY: vk::ExternalMemoryHandleTypeFlags = vk::ExternalMemoryHandleTypeFlags::OPAQUE_FD;
const SEM: vk::ExternalSemaphoreHandleTypeFlags = vk::ExternalSemaphoreHandleTypeFlags::OPAQUE_FD;
const EXTERNAL: u32 = vk::QUEUE_FAMILY_EXTERNAL;
const ALL: vk::PipelineStageFlags = vk::PipelineStageFlags::ALL_COMMANDS;
type Result<T> = std::result::Result<T, vk::Result>;

#[derive(Default)]
pub(super) struct Half {
    pub image: vk::Image,
    peer: u32,
    allocation: vk::DeviceMemory,
    pub ready: vk::Semaphore,
    pub returned: vk::Semaphore,
}

#[derive(Default)]
pub(super) struct Source {
    pub game: Half,
    pub output: Half,
}

impl Source {
    pub fn create(game: &Gpu, output: &Gpu, extent: vk::Extent2D) -> Result<Self> {
        let mut source = Self::default();
        if let Err(e) = source.bind(game, output, extent) {
            // SAFETY: no frame has been submitted.
            unsafe {
                source.destroy(game, output);
            }
            return Err(e);
        }
        Ok(source)
    }

    fn bind(&mut self, game: &Gpu, output: &Gpu, extent: vk::Extent2D) -> Result<()> {
        let mut external = vk::ExternalMemoryImageCreateInfo::default().handle_types(MEMORY);
        let mut desc = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(FORMAT)
            .extent(extent.into())
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::OPTIMAL)
            .usage(
                vk::ImageUsageFlags::TRANSFER_SRC
                    | vk::ImageUsageFlags::TRANSFER_DST
                    | vk::ImageUsageFlags::SAMPLED,
            )
            .sharing_mode(vk::SharingMode::EXCLUSIVE);
        let shared = game.d.handle() == output.d.handle();
        if !shared {
            desc = desc.push_next(&mut external);
        }
        // SAFETY: identical descriptions, same physical device and memory type.
        // Each handle is recorded before the next fallible call.
        unsafe {
            self.game.image = game.d.create_image(&desc, None)?;
            if shared {
                self.game.peer = output.family;
                self.output.peer = game.family;
                let req = game.d.get_image_memory_requirements(self.game.image);
                let index = memory_type(
                    &game.memory,
                    req.memory_type_bits,
                    vk::MemoryPropertyFlags::DEVICE_LOCAL,
                )
                .ok_or(vk::Result::ERROR_FEATURE_NOT_PRESENT)?;
                let allocation = vk::MemoryAllocateInfo::default()
                    .allocation_size(req.size)
                    .memory_type_index(index);
                self.game.allocation = game.d.allocate_memory(&allocation, None)?;
                game.d
                    .bind_image_memory(self.game.image, self.game.allocation, 0)?;
                self.game.ready = game
                    .d
                    .create_semaphore(&vk::SemaphoreCreateInfo::default(), None)?;
                self.game.returned = game
                    .d
                    .create_semaphore(&vk::SemaphoreCreateInfo::default(), None)?;
                self.output.image = self.game.image;
                self.output.ready = self.game.ready;
                self.output.returned = self.game.returned;
                return Ok(());
            }
            self.game.peer = EXTERNAL;
            self.output.peer = EXTERNAL;
            self.output.image = output.d.create_image(&desc, None)?;
            let a = game.d.get_image_memory_requirements(self.game.image);
            let b = output.d.get_image_memory_requirements(self.output.image);
            if a.size != b.size {
                return Err(vk::Result::ERROR_INVALID_EXTERNAL_HANDLE);
            }
            let index = memory_type(
                &game.memory,
                a.memory_type_bits & b.memory_type_bits,
                vk::MemoryPropertyFlags::DEVICE_LOCAL,
            )
            .ok_or(vk::Result::ERROR_FEATURE_NOT_PRESENT)?;
            let allocation = vk::MemoryAllocateInfo::default()
                .allocation_size(a.size)
                .memory_type_index(index);
            let mut dedicate = vk::MemoryDedicatedAllocateInfo::default().image(self.game.image);
            let mut export = vk::ExportMemoryAllocateInfo::default().handle_types(MEMORY);
            self.game.allocation = game.d.allocate_memory(
                &allocation.push_next(&mut dedicate).push_next(&mut export),
                None,
            )?;
            game.d
                .bind_image_memory(self.game.image, self.game.allocation, 0)?;
            let fd = OwnedFd::from_raw_fd(
                game.mem_fd.get_memory_fd(
                    &vk::MemoryGetFdInfoKHR::default()
                        .memory(self.game.allocation)
                        .handle_type(MEMORY),
                )?,
            );
            let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(self.output.image);
            let mut import = vk::ImportMemoryFdInfoKHR::default()
                .handle_type(MEMORY)
                .fd(fd.as_raw_fd());
            self.output.allocation = output.d.allocate_memory(
                &allocation.push_next(&mut dedicated).push_next(&mut import),
                None,
            )?;
            let _ = fd.into_raw_fd();
            output
                .d
                .bind_image_memory(self.output.image, self.output.allocation, 0)?;
            link(game, output, &mut self.game.ready, &mut self.output.ready)?;
            link(
                output,
                game,
                &mut self.output.returned,
                &mut self.game.returned,
            )?;
        }
        Ok(())
    }

    /// Both queues have finished all use of this pair.
    pub unsafe fn destroy(self, game: &Gpu, output: &Gpu) {
        let imported = (game.d.handle() != output.d.handle()).then_some((output, self.output));
        for (gpu, h) in imported.into_iter().chain([(game, self.game)]) {
            // SAFETY: queues drained, all child views closed by the caller.
            unsafe {
                gpu.d.destroy_semaphore(h.returned, None);
                gpu.d.destroy_semaphore(h.ready, None);
                gpu.d.destroy_image(h.image, None);
                gpu.d.free_memory(h.allocation, None);
            }
        }
    }
}

unsafe fn link(a: &Gpu, b: &Gpu, from: &mut vk::Semaphore, to: &mut vk::Semaphore) -> Result<()> {
    let mut ext = vk::ExportSemaphoreCreateInfo::default().handle_types(SEM);
    // SAFETY: fresh binary objects share a permanent opaque payload. Both
    // devices enabled external_semaphore_fd and have matching device UUIDs.
    unsafe {
        *from = a.d.create_semaphore(
            &vk::SemaphoreCreateInfo::default().push_next(&mut ext),
            None,
        )?;
        *to =
            b.d.create_semaphore(&vk::SemaphoreCreateInfo::default(), None)?;
        let fd = OwnedFd::from_raw_fd(
            a.sem_fd.get_semaphore_fd(
                &vk::SemaphoreGetFdInfoKHR::default()
                    .semaphore(*from)
                    .handle_type(SEM),
            )?,
        );
        b.sem_fd.import_semaphore_fd(
            &vk::ImportSemaphoreFdInfoKHR::default()
                .semaphore(*to)
                .handle_type(SEM)
                .fd(fd.as_raw_fd()),
        )?;
        let _ = fd.into_raw_fd();
    }
    Ok(())
}

impl Half {
    /// Record one side of an ownership transfer. Layout is GENERAL in both
    /// devices throughout every handoff. The first draw alone discards.
    pub fn transfer(&self, gpu: &Gpu, cmd: vk::CommandBuffer, give: bool, first: bool) {
        use vk::{AccessFlags as A, ImageLayout as L};
        let (src, dst) = match (first, give) {
            (true, false) => (vk::QUEUE_FAMILY_IGNORED, vk::QUEUE_FAMILY_IGNORED),
            (false, true) => (gpu.family, self.peer),
            (false, false) => (self.peer, gpu.family),
            (true, true) => unreachable!(),
        };
        let access = A::MEMORY_WRITE | A::MEMORY_READ;
        let barrier = vk::ImageMemoryBarrier::default()
            .image(self.image)
            .subresource_range(RANGE)
            .src_queue_family_index(src)
            .dst_queue_family_index(dst)
            .old_layout(if first { L::UNDEFINED } else { L::GENERAL })
            .new_layout(L::GENERAL)
            .src_access_mask(if give { access } else { A::empty() })
            .dst_access_mask(if give { A::empty() } else { access });
        // SAFETY: this half and recording command both belong to gpu.
        unsafe {
            gpu.d.cmd_pipeline_barrier(
                cmd,
                ALL,
                ALL,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &[barrier],
            );
        }
    }
}
