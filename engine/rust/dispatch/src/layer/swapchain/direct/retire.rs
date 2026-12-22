// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Proves that nothing uses a retired swapchain, then frees it. A failed
//! proof keeps every object, because the GPU may still use them.
use super::{
    slice, vk, CopySlot, Direct, Lane, Result, State, Status, Write, FAILED, SLOTS, TIMEOUT,
    UNSUPPORTED,
};

impl Direct {
    // Mixed output acquires without a fence. Consume the signal of an image
    // that never reached a copy, so that retirement can observe it.
    unsafe fn drain_acquired(&self, slot: &CopySlot) -> Result<()> {
        let info = vk::SubmitInfo::default()
            .wait_semaphores(slice::from_ref(&slot.acquired))
            .wait_dst_stage_mask(&[vk::PipelineStageFlags::ALL_COMMANDS]);
        // SAFETY: the acquisition succeeded and nothing else waits on it. Both
        // handles stay live until the caller observes the unsignaled fence.
        crate::transport::retry_allocation(|| unsafe {
            self.owner.private.submit(
                self.owner.device.fp_v1_0().queue_submit,
                &info,
                slot.ready,
                crate::private::Tag::default(),
            )
        })
        .result()
    }

    pub(in crate::layer::swapchain) fn retire(
        mut self,
        state: &State,
        handle: vk::SwapchainKHR,
    ) -> Result<()> {
        self.join()?;
        if self.handoffs > 0 {
            let _ = writeln!(
                std::io::stderr(),
                "framegen-vulkan: worker joined handoffs={} queue_drains={} device_drains={}",
                self.handoffs,
                self.queue_drains,
                self.device_drains
            );
        }
        if self.resources.transfer.is_some() {
            let hits: u64 = self.resources.slots.iter().map(|s| s.cache.hits).sum();
            let _ = writeln!(
                std::io::stderr(),
                "framegen-vulkan: cached compute transfers={hits} total={}",
                self.copies
            );
        }
        let owner = self.owner.clone();
        let d = &owner.device;
        // SAFETY: the mapping is unpublished and the worker joined. Drain
        // submissions and prove every lower wait separately.
        unsafe {
            let idle = self.owner.private.private_idle(d.fp_v1_0().queue_wait_idle);
            owner.health.observe(idle);
            if idle != Status::ERROR_DEVICE_LOST {
                idle.result()?;
                if let Some(generator) = &self.resources.generator {
                    generator.drain_sources(d)?;
                }
                for bridge in &self.resources.bridges {
                    if bridge.pending {
                        d.wait_for_fences(&[bridge.submitted], true, TIMEOUT)?;
                    }
                }
                for target in &self.resources.targets {
                    if target.pending {
                        d.wait_for_fences(&[target.presented], true, TIMEOUT)?;
                        self.completed += 1;
                    }
                }
                if let Some(fence) = self.drain_fence {
                    d.wait_for_fences(&[fence], true, TIMEOUT)?;
                    let _ = writeln!(std::io::stderr(), "framegen-vulkan: rejected wait drained");
                }
                if let Some((slot, index)) = self.outstanding {
                    // The acquire signal may have no queue consumer. Device
                    // idle alone does not prove its WSI operation completed.
                    let r = &self.resources.slots[slot];
                    let fenced = self.resources.transfer.is_none();
                    if !fenced && self.unconsumed {
                        self.drain_acquired(r)?;
                    }
                    if fenced || self.unconsumed {
                        d.wait_for_fences(&[r.ready], true, TIMEOUT)?;
                    }
                    if let Some(output) = &self.resources.direct {
                        output.release(index);
                    } else {
                        let release = state.release_khr.or(state.release_ext).ok_or(UNSUPPORTED)?;
                        let info = vk::ReleaseSwapchainImagesInfoEXT::default()
                            .swapchain(handle)
                            .image_indices(slice::from_ref(&index));
                        release(d.handle(), &info).result()?;
                    }
                    let _ = writeln!(
                        std::io::stderr(),
                        "framegen-vulkan: private lower image released"
                    );
                }
                let reused = self.drained;
                while self.drained < self.copies {
                    if let Err(error) = self.drain_oldest() {
                        // Private work has completed. Keep
                        // the failed verification visible through teardown.
                        let _ = writeln!(
                            std::io::stderr(),
                            "framegen-vulkan: lower verification failed {error:?}"
                        );
                        break;
                    }
                }
                let _ = writeln!(
                    std::io::stderr(),
                    "framegen-vulkan: copy slots={SLOTS} reused={reused} tail={}",
                    self.drained - reused
                );
                if self.resources.slots[0].readback.is_some() {
                    let pixels = u64::from(self.extent.width) * u64::from(self.extent.height);
                    let _ = writeln!(
                        std::io::stderr(),
                        "framegen-vulkan: lower verified={} pixels={}",
                        self.drained,
                        self.drained * pixels
                    );
                }
                let (host, queued) = self.pool.acquire_counts();
                let _ = writeln!(
                    std::io::stderr(),
                    "framegen-vulkan: virtual acquire host={host} queued={queued} tail={}",
                    self.owner.private.submitted().is_some()
                );
                let mut value = 0;
                for lane in [Lane::Private, Lane::Compute] {
                    if let Some((timeline, submitted)) = self.pool.submitted(lane) {
                        if d.get_semaphore_counter_value(timeline)? != submitted {
                            return Err(FAILED);
                        }
                        if lane == self.copy_lane() {
                            value = submitted;
                        }
                    }
                }
                let _ =
                    writeln!(std::io::stderr(),
                    "framegen-vulkan: private images={} lower={} copies={} timeline={} retired={}",
                    self.resources.sources.len(), self.resources.targets.len(),
                    self.copies, value, self.completed);
            }
            drop(self.registration);
            self.resources.free(d, self.pool);
        }
        Ok(())
    }
}
