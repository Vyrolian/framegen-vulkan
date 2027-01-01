// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! What the application hands over with a present, and how a failed present
//! gives it back.
use super::{
    output, present, slice, vk, Bridge, Direct, Factory, Job, Result, Status, TIMEOUT, UNSUPPORTED,
};

impl Direct {
    pub(super) fn metadata(&self, call: &present::Managed<'_>) -> Result<output::id::Metadata> {
        if !self.owner.independent && !call.chain.is_null() {
            return Err(UNSUPPORTED);
        }
        // SAFETY: the present dispatcher validated the single-swapchain
        // envelope. The original pNext chain is live only in this call.
        let metadata = unsafe { output::id::Metadata::read(call.chain, &self.modes, self.id2) }?;
        if metadata.timed() && !self.timing {
            return Err(UNSUPPORTED);
        }
        Ok(metadata)
    }

    // Only the presenting thread owns the application queue. With no
    // application waits, signal a binary after its preceding work. A bridge
    // per source permits consecutive stale presents after the worker joins.
    pub(super) fn take_source(
        &mut self,
        call: &present::Managed<'_>,
    ) -> Result<(Job, Option<vk::Semaphore>)> {
        let job = match self.pool.present(call.image) {
            Ok(job) => job,
            Err(error) => return Err(self.stop(error)),
        };
        // Stop before the job goes. A dropped one ends the swapchain as well,
        // but the application's acquires would not get this error.
        match Self::bridge(&self.owner, &mut self.resources.bridges, call) {
            Ok(bridge) => Ok((job, bridge)),
            Err(error) => Err(self.stop(error)),
        }
    }

    pub(super) fn bridge(
        owner: &Factory,
        bridges: &mut [Bridge],
        call: &present::Managed<'_>,
    ) -> Result<Option<vk::Semaphore>> {
        if !owner.independent || !call.waits.is_empty() {
            return Ok(None);
        }
        let bridge = &mut bridges[call.image as usize];
        let signal = vk::SubmitInfo::default().signal_semaphores(slice::from_ref(&bridge.ready));
        let device = &owner.device;
        // SAFETY: the caller holds queue access. Reacquiring the image
        // orders reuse after the consuming wait. The fence also covers a
        // signal whose matching submission failed.
        let result = (|| unsafe {
            if bridge.pending {
                device.wait_for_fences(&[bridge.submitted], true, TIMEOUT)?;
                device.reset_fences(&[bridge.submitted])?;
                bridge.pending = false;
            }
            crate::transport::retry_allocation(|| {
                (device.fp_v1_0().queue_submit)(call.queue, 1, &signal, bridge.submitted)
            })
            .result()
        })();
        result?;
        bridge.pending = true;
        Ok(Some(bridge.ready))
    }

    // An image can already have been acquired when a deferred error
    // reaches the producer. Return its waits exactly once without acquiring
    // a new lower image, on either presentation path.
    pub(super) fn reject(&mut self, call: present::Managed<'_>, error: Status) -> Status {
        // The private queue consumes the waits, which any queue may signal.
        let known = self.owner.independent || self.owner.queues.contains(&call.queue);
        if error == Status::ERROR_DEVICE_LOST || !known {
            return error;
        }
        let fence = match self.metadata(&call) {
            Ok(mut metadata) => metadata.take_fence(),
            Err(invalid) => return invalid,
        };
        if let Some(link) = &self.pool.crossing {
            // A rejected source stays on the application device. No ownership
            // was transferred and the chain is about to retire.
            let submit = link.game.fp_v1_0().queue_submit;
            let result = crate::transport::with_waits(call.waits, [None; 2], |info, _| {
                // SAFETY: all wait semaphores, the fence and queue are the caller's.
                crate::transport::retry_allocation(|| unsafe {
                    submit(call.queue, 1, &info, fence)
                })
            });
            if result == Status::SUCCESS {
                call.hand_off();
                return self.stop(error);
            }
            return self.stop(result);
        }
        let (job, bridge) = match self.take_source(&call) {
            Ok(source) => source,
            Err(invalid) => return invalid,
        };
        let waits = if bridge.is_some() {
            bridge.as_slice()
        } else {
            call.waits
        };
        // A rejected submission has consumed neither the waits nor the
        // fence. Let the caller signal the fence and preserve the real error.
        // SAFETY: this job has not been submitted and owns the pending waits.
        let status = unsafe { job.release(waits, fence) };
        if status != Status::SUCCESS {
            return self.stop(status);
        }
        call.hand_off();
        self.stop(error)
    }

    pub(super) fn release_failed(
        &mut self,
        job: Job,
        waits: &[vk::Semaphore],
        error: Status,
        fence: vk::Fence,
    ) -> Status {
        if error == Status::ERROR_DEVICE_LOST {
            return self.stop(error);
        }
        // SAFETY: no copy has consumed this job. Only outstanding waits
        // (application binaries or the zero-wait bridge) are supplied.
        let release = unsafe { job.release(waits, fence) };
        self.stop(if release == Status::SUCCESS {
            error
        } else {
            release
        })
    }
}
