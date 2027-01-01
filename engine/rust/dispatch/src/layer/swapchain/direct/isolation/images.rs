// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2027 Vyrolian
//! Per-swapchain imports. The game and display use identical image descriptions.
//! Only game images are published to the application. No WSI memory is exported.
use super::super::{storage, support};
use super::{Display, Factory, Result, UNSUPPORTED};
use crate::{
    handles::{memory_type, Handles},
    transport::crossing::{Crossing, Side, Source},
};
use ash::{khr, vk, vk::Handle};
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd};

const MEMORY: vk::ExternalMemoryHandleTypeFlags = vk::ExternalMemoryHandleTypeFlags::OPAQUE_FD;
const BINARY: vk::ExternalSemaphoreHandleTypeFlags =
    vk::ExternalSemaphoreHandleTypeFlags::OPAQUE_FD;

struct Endpoint<'a> {
    device: &'a ash::Device,
    handles: &'a mut Handles,
    binary: khr::external_semaphore_fd::DeviceFn,
    pool: vk::CommandPool,
    set: crate::loader::SetDeviceData,
}

impl<'a> Endpoint<'a> {
    fn new(f: &'a Factory, handles: &'a mut Handles, family: u32) -> Result<Self> {
        let device = &f.device;
        // SAFETY: this factory owns both the resolver and the queue family.
        unsafe {
            let binary = khr::external_semaphore_fd::DeviceFn::load(|name| {
                (f.get_proc)(device.handle(), name.as_ptr())
                    .map_or(std::ptr::null(), |p| p as *const _)
            });
            let pool = handles.commands(
                device,
                &vk::CommandPoolCreateInfo::default().queue_family_index(family),
            )?;
            Ok(Self {
                device,
                handles,
                binary,
                pool,
                set: f.set_data,
            })
        }
    }

    fn share(&mut self, other: &mut Endpoint<'_>) -> Result<(vk::Semaphore, vk::Semaphore)> {
        // SAFETY: both devices support opaque FD export and permanent import.
        // On import success the driver takes the file descriptor.
        unsafe {
            let from = self.handles.export_binary(self.device)?;
            let to = other.handles.semaphore(other.device)?;
            let mut fd = -1;
            let info = vk::SemaphoreGetFdInfoKHR::default()
                .semaphore(from)
                .handle_type(BINARY);
            (self.binary.get_semaphore_fd_khr)(self.device.handle(), &info, &mut fd).result()?;
            let fd = OwnedFd::from_raw_fd(fd);
            let take = vk::ImportSemaphoreFdInfoKHR::default()
                .semaphore(to)
                .handle_type(BINARY)
                .fd(fd.as_raw_fd());
            (other.binary.import_semaphore_fd_khr)(other.device.handle(), &take).result()?;
            let _ = fd.into_raw_fd();
            Ok((from, to))
        }
    }

    fn barrier(
        &self,
        pool: vk::CommandPool,
        image: vk::Image,
        release: bool,
    ) -> Result<vk::CommandBuffer> {
        let local = vk::QUEUE_FAMILY_IGNORED;
        let outside = vk::QUEUE_FAMILY_EXTERNAL;
        let access = vk::AccessFlags::MEMORY_WRITE | vk::AccessFlags::MEMORY_READ;
        let range = vk::ImageSubresourceRange::default()
            .aspect_mask(vk::ImageAspectFlags::COLOR)
            .level_count(1)
            .layer_count(1);
        // All the application's families and the display family share this
        // image concurrently. Only the external boundary needs a transfer.
        let barrier = vk::ImageMemoryBarrier::default()
            .image(image)
            .subresource_range(range)
            .old_layout(vk::ImageLayout::GENERAL)
            .new_layout(vk::ImageLayout::GENERAL);
        let barrier = if release {
            barrier
                .src_queue_family_index(local)
                .dst_queue_family_index(outside)
                .src_access_mask(access)
        } else {
            barrier
                .src_queue_family_index(outside)
                .dst_queue_family_index(local)
                .dst_access_mask(access)
        };
        // SAFETY: one permanent command per direction per source. Reuse is
        // ordered on the GPU by the corresponding binary semaphore pair.
        unsafe {
            let d = self.device;
            let info = vk::CommandBufferAllocateInfo::default()
                .command_pool(pool)
                .command_buffer_count(1);
            let cmd = d.allocate_command_buffers(&info)?[0];
            (self.set)(d.handle(), cmd.as_raw() as *mut _).result()?;
            d.begin_command_buffer(
                cmd,
                &vk::CommandBufferBeginInfo::default()
                    .flags(vk::CommandBufferUsageFlags::SIMULTANEOUS_USE),
            )?;
            let all = vk::PipelineStageFlags::ALL_COMMANDS;
            d.cmd_pipeline_barrier(
                cmd,
                all,
                all,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &[barrier],
            );
            d.end_command_buffer(cmd)?;
            Ok(cmd)
        }
    }
}

impl Display {
    pub(in crate::layer::swapchain::direct) fn images(
        &self,
        f: &Factory,
        app: &vk::SwapchainCreateInfoKHR<'_>,
        families: &[u32],
        count: u32,
        handles: &mut Handles,
    ) -> Result<Box<Crossing>> {
        let mut link = Box::new(Crossing {
            game: self.game.device.clone(),
            private: self.game.private.clone(),
            handles: Handles::default(),
            sources: Vec::new(),
        });
        let result = self.populate(f, app, families, count, handles, &mut link);
        if let Err(error) = result {
            // SAFETY: no submission before publication. Output handles will
            // be freed by the normal rollback of storage.
            unsafe { link.free() };
            return Err(error);
        }
        Ok(link)
    }

    fn populate(
        &self,
        f: &Factory,
        app: &vk::SwapchainCreateInfoKHR<'_>,
        families: &[u32],
        count: u32,
        handles: &mut Handles,
        link: &mut Crossing,
    ) -> Result<()> {
        let usage = app.image_usage | vk::ImageUsageFlags::TRANSFER_SRC;
        let flags = support::image_flags(app);
        let mut external = vk::PhysicalDeviceExternalImageFormatInfo::default().handle_type(MEMORY);
        let format = vk::PhysicalDeviceImageFormatInfo2::default()
            .format(app.image_format)
            .usage(usage)
            .ty(vk::ImageType::TYPE_2D)
            .tiling(vk::ImageTiling::OPTIMAL)
            .flags(flags)
            .push_next(&mut external);
        let mut properties = vk::ExternalImageFormatProperties::default();
        let mut details = vk::ImageFormatProperties2::default().push_next(&mut properties);
        let physical = f.parent.ok_or(UNSUPPORTED)?.1;
        let mut sem = vk::ExternalSemaphoreProperties::default();
        // SAFETY: both devices belong to this physical device and instance.
        unsafe {
            self.instance.get_physical_device_image_format_properties2(
                physical,
                &format,
                &mut details,
            )?;
            self.instance
                .get_physical_device_external_semaphore_properties(
                    physical,
                    &vk::PhysicalDeviceExternalSemaphoreInfo::default().handle_type(BINARY),
                    &mut sem,
                );
        }
        let memory = properties
            .external_memory_properties
            .external_memory_features;
        if !memory.contains(
            vk::ExternalMemoryFeatureFlags::IMPORTABLE | vk::ExternalMemoryFeatureFlags::EXPORTABLE,
        ) || !sem.external_semaphore_features.contains(
            vk::ExternalSemaphoreFeatureFlags::EXPORTABLE
                | vk::ExternalSemaphoreFeatureFlags::IMPORTABLE,
        ) {
            return Err(UNSUPPORTED);
        }
        // SAFETY: the creation chain is borrowed during vkCreateSwapchainKHR.
        let formats = unsafe { support::view_formats(app) };
        let mut list = vk::ImageFormatListCreateInfo::default().view_formats(formats);
        let mut external = vk::ExternalMemoryImageCreateInfo::default().handle_types(MEMORY);
        let desc = storage::image(app.image_format, app.image_extent, Some(families))
            .flags(flags)
            .usage(usage)
            .push_next(&mut external);
        let desc = if flags.is_empty() {
            desc
        } else {
            desc.push_next(&mut list)
        };
        let mut game = Endpoint::new(&self.game, &mut link.handles, f.graphics)?;
        let mut out = Endpoint::new(f, handles, f.graphics)?;
        // SAFETY: real copies return ownership on the worker's copy queue.
        let copy_pool = unsafe {
            out.handles.commands(
                out.device,
                &vk::CommandPoolCreateInfo::default().queue_family_index(f.families.copy()),
            )?
        };
        // The game can have a private graphics queue or only compute.
        let family = if f.private_graphics {
            f.graphics
        } else {
            f.compute
        };
        // SAFETY: acquire signals use the game's existing private queue.
        let receive = unsafe {
            game.handles.commands(
                game.device,
                &vk::CommandPoolCreateInfo::default().queue_family_index(family),
            )?
        };
        let get = khr::external_memory_fd::DeviceFn::load(|n| {
            // SAFETY: the downstream resolver belongs to the exporting device.
            unsafe {
                (self.game.get_proc)(game.device.handle(), n.as_ptr())
                    .map_or(std::ptr::null(), |p| p as *const _)
            }
        });
        for _ in 0..count {
            // SAFETY: identical parameters on the same physical device,
            // dedicated allocations matching in size and memory type.
            let (a, b, timeline) = unsafe {
                let a = game.handles.unbound_image(game.device, &desc)?;
                let b = out.handles.unbound_image(out.device, &desc)?;
                let r = game.device.get_image_memory_requirements(a);
                let s = out.device.get_image_memory_requirements(b);
                if r.size != s.size {
                    return Err(UNSUPPORTED);
                }
                let index = memory_type(
                    &f.memory,
                    r.memory_type_bits & s.memory_type_bits,
                    vk::MemoryPropertyFlags::DEVICE_LOCAL,
                )
                .ok_or(UNSUPPORTED)?;
                let base = vk::MemoryAllocateInfo::default()
                    .allocation_size(r.size)
                    .memory_type_index(index);
                let mut export = vk::ExportMemoryAllocateInfo::default().handle_types(MEMORY);
                let mut only = vk::MemoryDedicatedAllocateInfo::default().image(a);
                let allocation = game.handles.memory(
                    game.device,
                    &base.push_next(&mut export).push_next(&mut only),
                )?;
                game.device.bind_image_memory(a, allocation, 0)?;
                let mut fd = -1;
                let ask = vk::MemoryGetFdInfoKHR::default()
                    .memory(allocation)
                    .handle_type(MEMORY);
                (get.get_memory_fd_khr)(game.device.handle(), &ask, &mut fd).result()?;
                let fd = OwnedFd::from_raw_fd(fd);
                let mut import = vk::ImportMemoryFdInfoKHR::default()
                    .handle_type(MEMORY)
                    .fd(fd.as_raw_fd());
                let mut only = vk::MemoryDedicatedAllocateInfo::default().image(b);
                let memory = out.handles.memory(
                    out.device,
                    &base.push_next(&mut import).push_next(&mut only),
                )?;
                let _ = fd.into_raw_fd();
                out.device.bind_image_memory(b, memory, 0)?;
                (a, b, game.handles.timeline(game.device)?)
            };
            let (ready, receive_ready) = game.share(&mut out)?;
            let (generated, resume) = out.share(&mut game)?;
            let (returned, reuse) = out.share(&mut game)?;
            link.sources.push(Source {
                copy_release: out.barrier(copy_pool, b, true)?,
                game: Side {
                    image: a,
                    release: game.barrier(game.pool, a, true)?,
                    acquire: game.barrier(receive, a, false)?,
                    ready,
                    generated: resume,
                    returned: reuse,
                },
                output: Side {
                    image: b,
                    release: out.barrier(out.pool, b, true)?,
                    acquire: out.barrier(out.pool, b, false)?,
                    ready: receive_ready,
                    generated,
                    returned,
                },
                timeline,
                last: Default::default(),
                returning: Default::default(),
            });
        }
        Ok(())
    }
}
