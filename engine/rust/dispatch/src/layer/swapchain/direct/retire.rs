// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Proves that nothing uses a retired swapchain, then frees it. A failed
//! proof keeps every object, because the GPU may still use them.
use super::{
    factory::Health, first, slice, vk, CopySlot, Direct, Lane, Origin, Outstanding, ReleaseImages,
    Result, State, Status, FAILED, SLOTS, TIMEOUT, UNSUPPORTED,
};

/// Everything that must end before the objects are freed. A lost device runs
/// nothing and accepts no new work, whenever the loss was noticed. Any other
/// failure keeps the objects, because their use is not known to have ended.
fn settle(health: &Health, idle: Status, finish: impl FnOnce() -> Result<()>) -> Result<()> {
    health.observe(idle);
    if health.lost() {
        return Ok(());
    }
    let ended = idle.result().and_then(|()| finish());
    if let Err(error) = ended {
        health.observe(error);
    }
    if health.lost() {
        return Ok(());
    }
    ended
}

#[cfg(test)]
#[test]
fn a_lost_device_never_keeps_the_swapchain() {
    use Status as S;
    let settled = |lost: bool, idle: Status, end: Status| {
        let health = Health::default();
        if lost {
            health.observe(S::ERROR_DEVICE_LOST);
        }
        let mut waited = false;
        let result = settle(&health, idle, || {
            waited = true;
            end.result()
        });
        (result, waited, health.lost())
    };
    for idle in [
        S::SUCCESS,
        S::ERROR_DEVICE_LOST,
        S::ERROR_OUT_OF_HOST_MEMORY,
    ] {
        for end in [S::SUCCESS, S::TIMEOUT, S::ERROR_DEVICE_LOST] {
            // Known before. No wait and no submission follows.
            assert_eq!(settled(true, idle, end), (Ok(()), false, true));
        }
    }
    let lost = S::ERROR_DEVICE_LOST;
    assert_eq!(
        settled(false, S::SUCCESS, S::SUCCESS),
        (Ok(()), true, false)
    );
    assert_eq!(settled(false, lost, S::SUCCESS), (Ok(()), false, true));
    assert_eq!(settled(false, S::SUCCESS, lost), (Ok(()), true, true));
    // Not known to have ended, so nothing may be freed.
    for error in [S::TIMEOUT, S::ERROR_OUT_OF_HOST_MEMORY] {
        assert_eq!(settled(false, S::SUCCESS, error), (Err(error), true, false));
        assert_eq!(
            settled(false, error, S::SUCCESS),
            (Err(error), false, false)
        );
    }
}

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
            self.owner
                .private
                .submit(self.owner.device.fp_v1_0().queue_submit, &info, slot.ready)
        })
        .result()
    }

    pub(in crate::layer::swapchain) fn retire(
        mut self,
        state: &State,
        handle: vk::SwapchainKHR,
    ) -> Result<()> {
        self.join()?;
        self.report_worker();
        let owner = self.owner.clone();
        owner.feed.pause();
        let d = &owner.device;
        // SAFETY: the mapping is unpublished and the worker joined.
        let idle = unsafe { owner.private.private_idle(d.fp_v1_0().queue_wait_idle) };
        if let Some(crossing) = &self.pool.crossing {
            crossing.drain()?;
        }
        self.end(idle, owner.release_fn(state), handle)?;
        drop(self.registration);
        // SAFETY: the checks above proved that all work is complete, or the
        // device is lost and runs none.
        unsafe { self.resources.free(d, self.pool) };
        Ok(())
    }

    /// Take back whatever a frame left behind, on every way to the screen.
    pub(super) fn end(
        &mut self,
        idle: Status,
        release: Option<ReleaseImages>,
        handle: vk::SwapchainKHR,
    ) -> Result<()> {
        let health = self.owner.health.clone();
        settle(&health, idle, || {
            self.wait_submitted()?;
            self.drain_first()?;
            self.release_outstanding(release, handle)?;
            self.verify_copies();
            self.check_timelines()
        })
    }

    /// Omit empty summaries during a resize. All retirement checks still run.
    fn report_copies(&self) -> bool {
        self.copies != 0 || self.failure.is_some() || !self.owner.families.caller
    }

    fn report_worker(&self) {
        if self.handoffs > 0 {
            log!(
                "framegen-vulkan: worker joined handoffs={} queue_drains={} device_drains={}",
                self.handoffs,
                self.queue_drains,
                self.device_drains
            );
        }
        if self.resources.transfer.is_some() && self.report_copies() {
            let hits: u64 = self.resources.slots.iter().map(|s| s.cache.hits).sum();
            log!(
                "framegen-vulkan: cached compute transfers={hits} total={}",
                self.copies
            );
        }
    }

    /// An idle queue does not prove the fences of other queues and of
    /// presentation. Wait for each one that was submitted.
    fn wait_submitted(&mut self) -> Result<()> {
        let d = &self.owner.device;
        // SAFETY: the worker joined, so nothing else uses these live fences.
        let wait = |fence| unsafe { d.wait_for_fences(&[fence], true, TIMEOUT) };
        if let Some(generator) = &mut self.resources.generator {
            // SAFETY: as above, for the generator of this device.
            unsafe { generator.drain(d)? };
        }
        for bridge in self.resources.bridges.iter().filter(|b| b.pending) {
            wait(bridge.submitted)?;
        }
        for target in self.resources.targets.iter().filter(|t| t.pending) {
            wait(target.presented)?;
            self.completed += 1;
        }
        if let Some(fence) = self.drain_fence {
            wait(fence)?;
            log!("framegen-vulkan: rejected wait drained");
        }
        Ok(())
    }

    /// Give back a lower image that was acquired but never presented.
    fn release_outstanding(
        &self,
        release: Option<ReleaseImages>,
        handle: vk::SwapchainKHR,
    ) -> Result<()> {
        let Some(Outstanding { index, origin }) = self.outstanding else {
            return Ok(());
        };
        let (slot, unconsumed) = match origin {
            Origin::Acquisition(slot) => (slot, true),
            Origin::Copy(slot) => (slot, false),
            // `drain_first` has already given it back.
            Origin::Booking => return Err(FAILED),
        };
        let d = &self.owner.device;
        // The acquire signal may have no queue consumer. Device idle alone
        // does not prove its WSI operation completed.
        let slot = &self.resources.slots[slot];
        let fenced = self.resources.transfer.is_none();
        // SAFETY: the acquisition succeeded, and the worker that could have
        // used its signal joined. The image belongs to this swapchain.
        unsafe {
            if !fenced && unconsumed {
                self.drain_acquired(slot)?;
            }
            if fenced || unconsumed {
                d.wait_for_fences(&[slot.ready], true, TIMEOUT)?;
            }
            if let Some(output) = &self.resources.direct {
                output.release(index);
            } else {
                let release = release.ok_or(UNSUPPORTED)?;
                let info = vk::ReleaseSwapchainImagesInfoEXT::default()
                    .swapchain(handle)
                    .image_indices(slice::from_ref(&index));
                first::released(release(d.handle(), &info)).result()?;
            }
        }
        log!("framegen-vulkan: private lower image released");
        Ok(())
    }

    fn verify_copies(&mut self) {
        let reused = self.drained;
        while self.drained < self.copies {
            if let Err(error) = self.drain_oldest() {
                // Private work has completed. Keep the failed verification
                // visible through teardown.
                log!("framegen-vulkan: lower verification failed {error:?}");
                break;
            }
        }
        if self.report_copies() {
            log!(
                "framegen-vulkan: copy slots={SLOTS} reused={reused} tail={}",
                self.drained - reused
            );
        }
        if self.resources.slots[0].readback.is_some() {
            let pixels = u64::from(self.extent.width) * u64::from(self.extent.height);
            log!(
                "framegen-vulkan: lower verified={} pixels={}",
                self.drained,
                self.drained * pixels
            );
        }
    }

    fn check_timelines(&self) -> Result<()> {
        let (host, queued) = self.pool.acquire_counts();
        if self.report_copies() || host != 0 || queued != 0 {
            log!(
                "framegen-vulkan: virtual acquire host={host} queued={queued} tail={}",
                self.owner.private.submitted().is_some()
            );
        }
        let mut value = 0;
        for lane in [Lane::Private, Lane::Copy] {
            if let Some((timeline, submitted)) = self.pool.submitted(lane) {
                // SAFETY: the pool owns this live timeline of the device.
                let reached = unsafe { self.owner.device.get_semaphore_counter_value(timeline)? };
                if reached != submitted {
                    return Err(FAILED);
                }
                if lane == self.copy_lane() {
                    value = submitted;
                }
            }
        }
        if self.report_copies() || value != 0 {
            log!(
                "framegen-vulkan: private images={} lower={} copies={} timeline={value} retired={}",
                self.resources.sources.len(),
                self.resources.targets.len(),
                self.copies,
                self.completed
            );
        }
        Ok(())
    }
}
