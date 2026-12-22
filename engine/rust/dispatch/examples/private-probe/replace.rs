// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! Hold an acquired image across replacement and wait on application IDs.
use super::{khr, vk, Client, Result, Status, INVALID, TIMEOUT};
use std::slice;

impl Client {
    pub(super) fn replace(
        &self,
        wait: &khr::present_wait::Device,
        info: &vk::SwapchainCreateInfoKHR<'_>,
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
                    let done = d.create_semaphore(&vk::SemaphoreCreateInfo::default(), None)?;
                    semaphores.extend([acquire, done]);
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
                        .signal_semaphores(slice::from_ref(&done));
                    d.queue_submit(self.queue, &[submit], vk::Fence::null())?;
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
                        current = self
                            .swaps
                            .create_swapchain(&info.old_swapchain(old), None)?;
                    }
                    let ids = [0x1_0000_0001u64 + turn as u64];
                    let mut id = vk::PresentIdKHR::default().present_ids(&ids);
                    let mut result = [Status::ERROR_UNKNOWN];
                    let mut present = vk::PresentInfoKHR::default()
                        .swapchains(slice::from_ref(&chain))
                        .image_indices(slice::from_ref(&index))
                        .wait_semaphores(slice::from_ref(&ready))
                        .results(&mut result);
                    if !deferred {
                        present = present.push_next(&mut id);
                    }
                    let outcome = self.swaps.queue_present(self.queue, &present);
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
