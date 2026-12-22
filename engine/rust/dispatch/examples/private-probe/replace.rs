// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! Hold an acquired image across replacement and wait on application IDs.
use super::{khr, vk, Client, Result, Status, INVALID, TIMEOUT};
use std::slice;

pub(super) unsafe fn compatible(
    entry: &ash::Entry,
    instance: &ash::Instance,
    physical: vk::PhysicalDevice,
    surface: vk::SurfaceKHR,
) -> Result<([vk::PresentModeKHR; 2], u32)> {
    use vk::PresentModeKHR as Mode;
    let query = khr::get_surface_capabilities2::Instance::new(entry, instance);
    let mut fifo = vk::SurfacePresentModeEXT::default().present_mode(Mode::FIFO);
    let input = vk::PhysicalDeviceSurfaceInfo2KHR::default()
        .surface(surface)
        .push_next(&mut fifo);
    let mut count = vk::SurfacePresentModeCompatibilityEXT::default();
    // SAFETY: the selected surface belongs to this instance. Keep the input and
    // output chains live for each corresponding surface query.
    unsafe {
        query.get_physical_device_surface_capabilities2(
            physical,
            &input,
            &mut vk::SurfaceCapabilities2KHR::default().push_next(&mut count),
        )?;
        let mut modes = vec![Mode::FIFO; count.present_mode_count as usize];
        let mut list = vk::SurfacePresentModeCompatibilityEXT::default().present_modes(&mut modes);
        let mut caps = vk::SurfaceCapabilities2KHR::default().push_next(&mut list);
        query.get_physical_device_surface_capabilities2(physical, &input, &mut caps)?;
        let minimum = caps.surface_capabilities.min_image_count;
        let returned = list.present_mode_count as usize;
        modes.truncate(returned);
        let other = [Mode::FIFO_RELAXED, Mode::MAILBOX, Mode::IMMEDIATE]
            .into_iter()
            .find(|mode| modes.contains(mode))
            .ok_or(Status::ERROR_FEATURE_NOT_PRESENT)?;
        let mut select = vk::SurfacePresentModeEXT::default().present_mode(other);
        let mut second = vk::SurfaceCapabilities2KHR::default();
        query.get_physical_device_surface_capabilities2(
            physical,
            &vk::PhysicalDeviceSurfaceInfo2KHR::default()
                .surface(surface)
                .push_next(&mut select),
            &mut second,
        )?;
        let required = minimum.max(second.surface_capabilities.min_image_count);
        println!("framegen-vulkan: switching from FIFO to {other:?} minimum={required}");
        Ok(([Mode::FIFO, other], required))
    }
}

impl Client {
    pub(super) fn replace(
        &self,
        wait: &khr::present_wait::Device,
        info: &vk::SwapchainCreateInfoKHR<'_>,
        modes: Option<[vk::PresentModeKHR; 2]>,
    ) -> Result<()> {
        let d = &self.device;
        // SAFETY: the isolated client owns both swapchains. Each command and
        // semaphore is used once and retained until the final device drain.
        unsafe {
            let pool = d.create_command_pool(
                &vk::CommandPoolCreateInfo::default().queue_family_index(self.family),
                None,
            )?;
            let mut semaphores = Vec::new();
            let old = self.swaps.create_swapchain(info, None)?;
            let mut current = old;
            let mut waits = 0;
            let mut rejected = 0;
            for retiring in [true, false] {
                let chain = current;
                let images = self.swaps.get_swapchain_images(chain)?;
                let commands = d.allocate_command_buffers(
                    &vk::CommandBufferAllocateInfo::default()
                        .command_pool(pool)
                        .command_buffer_count(if retiring { 6 } else { 5 }),
                )?;
                let mut render = |turn: usize| -> Result<_> {
                    let acquire = d.create_semaphore(&vk::SemaphoreCreateInfo::default(), None)?;
                    semaphores.push(acquire);
                    let count = if modes.is_some() {
                        [0, 1, 2, 17, 0, 0][turn]
                    } else {
                        1
                    };
                    let mut done = Vec::with_capacity(count);
                    for _ in 0..count {
                        done.push(d.create_semaphore(&vk::SemaphoreCreateInfo::default(), None)?);
                    }
                    semaphores.extend_from_slice(&done);
                    let (index, _) = self.swaps.acquire_next_image(
                        chain,
                        TIMEOUT,
                        acquire,
                        vk::Fence::null(),
                    )?;
                    // Discard the entire previous contents on each clear.
                    self.paint(commands[turn], images[index as usize], turn, true)?;
                    let submit = vk::SubmitInfo::default()
                        .wait_semaphores(slice::from_ref(&acquire))
                        .wait_dst_stage_mask(&[vk::PipelineStageFlags::ALL_COMMANDS])
                        .command_buffers(slice::from_ref(&commands[turn]))
                        .signal_semaphores(&done);
                    if done.is_empty() {
                        // Finish the layout transition before presenting without
                        // a semaphore, including when validation sees the app side.
                        let fence = d.create_fence(&vk::FenceCreateInfo::default(), None)?;
                        d.queue_submit(self.queue, &[submit], fence)?;
                        d.wait_for_fences(&[fence], true, TIMEOUT)?;
                        d.destroy_fence(fence, None);
                    } else {
                        d.queue_submit(self.queue, &[submit], vk::Fence::null())?;
                    }
                    Ok((index, done))
                };
                let mut ahead = None;
                for turn in 0..commands.len() {
                    let (index, ready) = match ahead.take() {
                        Some(frame) => frame,
                        None => render(turn)?,
                    };
                    let deferred = retiring && turn == 4;
                    if deferred {
                        ahead = Some(render(turn + 1)?);
                    }
                    let stale = retiring && turn == 5;
                    if stale {
                        let replacement = info.old_swapchain(old);
                        if modes.is_some() {
                            // An unsupported but valid request still retires old.
                            let rejected = replacement
                                .flags(vk::SwapchainCreateFlagsKHR::DEFERRED_MEMORY_ALLOCATION_EXT);
                            if self.swaps.create_swapchain(&rejected, None)
                                != Err(Status::ERROR_INITIALIZATION_FAILED)
                            {
                                return Err(INVALID);
                            }
                            current = self.swaps.create_swapchain(info, None)?;
                            println!("framegen-vulkan: retried rejected replacement");
                        } else {
                            current = self.swaps.create_swapchain(&replacement, None)?;
                        }
                    }
                    let ids = [0x1_0000_0001u64 + turn as u64];
                    let mut id = vk::PresentIdKHR::default().present_ids(&ids);
                    let mut result = [Status::ERROR_UNKNOWN];
                    let mut present = vk::PresentInfoKHR::default()
                        .swapchains(slice::from_ref(&chain))
                        .image_indices(slice::from_ref(&index))
                        .wait_semaphores(&ready)
                        .results(&mut result);
                    // Exercise both pNext orders, mode only, and ID only. The
                    // retired image also has no explicit application wait.
                    let selected = [modes.map_or(info.present_mode, |values| {
                        values[usize::from(matches!(turn, 2 | 4))]
                    })];
                    let mut mode =
                        vk::SwapchainPresentModeInfoEXT::default().present_modes(&selected);
                    present = match (modes.is_some(), turn, deferred) {
                        (false, _, true) => present,
                        (false, _, false) | (true, 1, _) => present.push_next(&mut id),
                        (true, _, true) => present.push_next(&mut mode),
                        (true, 2, _) => present.push_next(&mut mode).push_next(&mut id),
                        _ => present.push_next(&mut id).push_next(&mut mode),
                    };
                    let fences = [if modes.is_some() {
                        d.create_fence(&vk::FenceCreateInfo::default(), None)?
                    } else {
                        vk::Fence::null()
                    }];
                    let mut fence_info =
                        vk::SwapchainPresentFenceInfoEXT::default().fences(&fences);
                    if modes.is_some() {
                        present = present.push_next(&mut fence_info);
                    }
                    let outcome = self.swaps.queue_present(self.queue, &present);
                    if modes.is_some() {
                        d.wait_for_fences(&fences, true, TIMEOUT)?;
                        d.destroy_fence(fences[0], None);
                    }
                    if stale {
                        if outcome != Err(Status::ERROR_OUT_OF_DATE_KHR)
                            || result != [Status::ERROR_OUT_OF_DATE_KHR]
                        {
                            return Err(INVALID);
                        }
                        rejected += 1;
                    } else {
                        let expected = if outcome? {
                            Status::SUBOPTIMAL_KHR
                        } else {
                            Status::SUCCESS
                        };
                        if result != [expected] {
                            return Err(INVALID);
                        }
                        if !deferred {
                            wait.wait_for_present(chain, ids[0], TIMEOUT)?;
                            waits += 1;
                        }
                    }
                }
            }
            d.device_wait_idle()?;
            for semaphore in semaphores {
                d.destroy_semaphore(semaphore, None);
            }
            d.destroy_command_pool(pool, None);
            self.swaps.destroy_swapchain(old, None);
            self.swaps.destroy_swapchain(current, None);
            println!("framegen-vulkan: replacement waits={waits} stale={rejected}");
            Ok(())
        }
    }
}
