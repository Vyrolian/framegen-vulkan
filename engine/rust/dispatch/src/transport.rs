// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Application image transport. Resource retirement needs actual GPU evidence.
use crate::{
    host::Host,
    images::{Acquired, Held, Lane, Pending, Ring, Stamp},
    private::{Private, Tag, Timeline},
};
use ash::vk::{self, Result as Status};
use std::{
    ptr, slice,
    sync::{
        atomic::{AtomicU64, Ordering::Relaxed},
        Arc,
    },
};

const FAILED: Status = Status::ERROR_INITIALIZATION_FAILED;
const OOM: Status = Status::ERROR_OUT_OF_HOST_MEMORY;

pub(crate) fn allocation_error(status: Status) -> bool {
    matches!(
        status,
        Status::ERROR_OUT_OF_HOST_MEMORY | Status::ERROR_OUT_OF_DEVICE_MEMORY
    )
}

pub(crate) fn retry_allocation(mut send: impl FnMut() -> Status) -> Status {
    let status = send();
    if allocation_error(status) {
        send()
    } else {
        status
    }
}

pub struct Commands {
    pub timeline: Timeline,
    pub submit: vk::PFN_vkQueueSubmit,
    pub counter: Option<vk::PFN_vkGetSemaphoreCounterValue>,
    pub import: Option<vk::PFN_vkImportSemaphoreFdKHR>,
}

#[must_use = "retire the pool explicitly after GPU completion"]
pub struct Pool {
    ring: Arc<Ring>,
    private: Arc<Private>,
    caller: Option<vk::Queue>,
    commands: Commands,
    release: [vk::Semaphore; 3],
    host: AtomicU64,
    queued: AtomicU64,
    swapchain: Arc<Host>,
}

impl Pool {
    pub fn acquire_counts(&self) -> (u64, u64) {
        (self.host.load(Relaxed), self.queued.load(Relaxed))
    }

    pub fn count(&self) -> u32 {
        self.ring.count()
    }

    /// Host access to the lower swapchain behind these images.
    pub fn swapchain(&self) -> &Arc<Host> {
        &self.swapchain
    }

    /// # Safety
    /// The device must have enabled timelines. All commands must belong
    /// to it. Supply an importer only for supported temporary SYNC_FD
    /// imports. The optional application queue must belong to the device.
    pub unsafe fn create(
        count: u32,
        private: Arc<Private>,
        caller: Option<vk::Queue>,
        commands: Commands,
    ) -> Result<Arc<Self>, Status> {
        let ring = Ring::new(count)?;
        let mut pool = Self {
            ring,
            private,
            caller,
            commands,
            release: [vk::Semaphore::null(); 3],
            host: AtomicU64::new(0),
            queued: AtomicU64::new(0),
            swapchain: Arc::default(),
        };
        for (lane, enabled) in [
            (Lane::Private, true),
            (Lane::Call, caller.is_some()),
            (Lane::Copy, pool.private.copies()),
        ] {
            if !enabled {
                continue;
            }
            // SAFETY: each participating queue gets an independent timeline.
            match unsafe { pool.commands.timeline.allocate(pool.private.device()) } {
                Ok(handle) => pool.release[lane as usize] = handle,
                Err(error) => {
                    // SAFETY: nothing has been submitted during construction.
                    unsafe { pool.retire() };
                    return Err(error);
                }
            }
        }
        Ok(Arc::new(pool))
    }

    pub fn report(&self, result: Status) {
        self.ring.report(result);
    }
    pub fn release(&self, indices: &[u32]) -> Status {
        self.ring.release(indices)
    }

    /// The callback must signal the supplied release on this lane's queue.
    pub(crate) fn order(
        &self,
        lane: Lane,
        submit: impl FnOnce(vk::Semaphore, u64) -> Status,
    ) -> Status {
        let release = self.release[lane as usize];
        if release == vk::Semaphore::null() {
            return FAILED;
        }
        self.ring
            .order(lane, |Stamp { value, .. }| submit(release, value))
    }

    pub fn present(self: &Arc<Self>, index: u32) -> Result<Job, Status> {
        Ok(Job {
            pending: self.ring.present(index)?,
            source: None,
            pool: Arc::clone(self),
        })
    }

    /// Drain an unconsumed lower wait after deferred presentation failed.
    ///
    /// # Safety
    /// The copy signaling `copied` must have been submitted, and neither
    /// presentation attempt may have enqueued a wait or associated `fence`.
    /// Retain the lower image and signal objects through completion.
    pub unsafe fn drain_rejected(
        &self,
        error: Status,
        copied: vk::Semaphore,
        fence: vk::Fence,
    ) -> Status {
        if !allocation_error(error) || copied == vk::Semaphore::null() {
            return FAILED;
        }
        self.report(error);
        self.ring.drain_private(|Stamp { lane, value }| {
            let release = self.release[lane as usize];
            let mut timeline = vk::TimelineSemaphoreSubmitInfo::default()
                .wait_semaphore_values(&[0])
                .signal_semaphore_values(slice::from_ref(&value));
            let request = vk::SubmitInfo::default()
                .wait_semaphores(slice::from_ref(&copied))
                .wait_dst_stage_mask(&[vk::PipelineStageFlags::ALL_COMMANDS])
                .signal_semaphores(slice::from_ref(&release))
                .push_next(&mut timeline);
            // SAFETY: the copy signal has no consumer, and only a rejected
            // allocation permits resubmitting these same handles and value.
            retry_allocation(|| unsafe {
                self.private.submit(
                    self.commands.submit,
                    &request,
                    fence,
                    Tag {
                        kind: 2,
                        ..Tag::default()
                    },
                )
            })
        })
    }

    pub fn submitted(&self, lane: Lane) -> Option<(vk::Semaphore, u64)> {
        let handle = self.release[lane as usize];
        (handle != vk::Semaphore::null()).then(|| (handle, self.ring.submitted(lane)))
    }

    /// # Safety
    /// Supply an idle unsignaled binary semaphore and/or fence from this
    /// device, with no pending operations, as for vkAcquireNextImageKHR.
    /// Retain all resources through the resulting signal operation.
    pub unsafe fn acquire(
        &self,
        timeout_ns: u64,
        semaphore: vk::Semaphore,
        fence: vk::Fence,
        suboptimal: bool,
    ) -> Result<Acquired, Status> {
        if semaphore == vk::Semaphore::null() && fence == vk::Fence::null() {
            return Err(Status::ERROR_VALIDATION_FAILED_EXT);
        }
        self.ring.acquire(timeout_ns, suboptimal, |stamp| {
            let release = stamp.map(|s| (self.release[s.lane as usize], s.value));
            // SAFETY: this reservation exclusively owns the signal targets.
            if fence == vk::Fence::null() && unsafe { self.host_signal(semaphore, release) } {
                self.host.fetch_add(1, Relaxed);
                return Status::SUCCESS;
            }
            let wait = release.map(|s| s.0);
            let wait_value = release.map(|s| s.1);
            let stage = release.map(|_| vk::PipelineStageFlags::ALL_COMMANDS);
            let signal = (semaphore != vk::Semaphore::null()).then_some(semaphore);
            let zero = signal.map(|_| 0);
            let mut timeline = vk::TimelineSemaphoreSubmitInfo::default()
                .wait_semaphore_values(wait_value.as_slice())
                .signal_semaphore_values(zero.as_slice());
            let info = vk::SubmitInfo::default()
                .wait_semaphores(wait.as_slice())
                .wait_dst_stage_mask(stage.as_slice())
                .signal_semaphores(signal.as_slice())
                .push_next(&mut timeline);
            // SAFETY: the release stamp was submitted before the ring handed
            // this index back. Queue order covers preceding private work.
            let result = unsafe {
                self.private
                    .submit_acquire(self.commands.submit, &info, fence)
            };
            if result == Status::SUCCESS {
                self.queued.fetch_add(1, Relaxed);
            }
            result
        })
    }

    unsafe fn host_signal(
        &self,
        semaphore: vk::Semaphore,
        release: Option<(vk::Semaphore, u64)>,
    ) -> bool {
        if !self.private.host_available() {
            return false;
        }
        let (Some(counter), Some(import), Some(tail)) = (
            self.commands.counter,
            self.commands.import,
            self.private.submitted(),
        ) else {
            return false;
        };
        let device = self.private.device();
        for (handle, target) in [release, Some(tail)].into_iter().flatten() {
            if target == 0 {
                continue;
            }
            let mut value = 0;
            // SAFETY: both timeline handles are live on this device.
            if unsafe { counter(device, handle, &mut value) } != Status::SUCCESS || value < target {
                return false;
            }
        }
        let info = vk::ImportSemaphoreFdInfoKHR::default()
            .semaphore(semaphore)
            .flags(vk::SemaphoreImportFlags::TEMPORARY)
            .handle_type(vk::ExternalSemaphoreHandleTypeFlags::SYNC_FD)
            .fd(-1);
        // SAFETY: this semaphore is idle. The temporary -1 payload is signaled.
        if unsafe { import(device, &info) } == Status::SUCCESS {
            return true;
        }
        self.private.disable_host();
        false
    }

    /// # Safety
    /// No pending operation may still access any release timeline. The
    /// device and dispatch must still be live.
    pub unsafe fn retire(self) {
        for handle in self.release.into_iter().rev() {
            if handle != vk::Semaphore::null() {
                // SAFETY: the pool is consumed after completion with its original allocator.
                unsafe {
                    (self.commands.timeline.destroy)(self.private.device(), handle, ptr::null())
                };
            }
        }
    }
}

pub struct CopyTarget {
    pub index: u32,
    pub acquired: vk::Semaphore,
    pub copied: vk::Semaphore,
    pub command: vk::CommandBuffer,
    pub fence: vk::Fence,
}

#[must_use = "submit the copy or release the pending image"]
pub struct Job {
    pool: Arc<Pool>,
    pending: Pending,
    source: Option<(vk::Semaphore, u64)>,
}

impl Job {
    // Keep caller reads ahead of the private real copy, including history,
    // bypass after provider failure and cancellation without a lower image.
    pub(crate) fn after_source(&mut self, point: (vk::Semaphore, u64)) {
        self.source = Some(point);
    }

    // Only needed on mixed output for bypass. The caller's presentation fence
    // covers its waits, which this submission or the one before it consumes.
    // A later compute copy cannot rely on private graphics queue order.
    pub(crate) unsafe fn stage_for_compute(
        &mut self,
        waits: &[vk::Semaphore],
        masks: &[vk::PipelineStageFlags],
        fence: vk::Fence,
    ) -> Status {
        let pool = &self.pool;
        let mut next = None;
        let status = pool.ring.drain_private(|Stamp { lane, value }| {
            let release = pool.release[lane as usize];
            let mut timeline = vk::TimelineSemaphoreSubmitInfo::default()
                .signal_semaphore_values(slice::from_ref(&value));
            let waits = if let Some((handle, point)) = &self.source {
                timeline = timeline.wait_semaphore_values(slice::from_ref(point));
                slice::from_ref(handle)
            } else {
                waits
            };
            let submit = vk::SubmitInfo::default()
                .push_next(&mut timeline)
                .wait_semaphores(waits)
                .wait_dst_stage_mask(&masks[..waits.len()])
                .signal_semaphores(slice::from_ref(&release));
            next = Some((release, value));
            // SAFETY: either the caller copy consumed the binaries and
            // signaled source, or this submission is their sole consumer.
            retry_allocation(|| unsafe {
                pool.private
                    .submit(pool.commands.submit, &submit, fence, Tag::default())
            })
        });
        if status == Status::SUCCESS {
            self.source = next;
        }
        status
    }

    pub fn index(&self) -> u32 {
        self.pending.index()
    }

    /// # Safety
    /// The waits are the outstanding binary waits for this image. The
    /// optional application fence is unsignaled and has not been forwarded.
    pub unsafe fn release(self, waits: &[vk::Semaphore], fence: vk::Fence) -> Status {
        // SAFETY: no command is executed. All outstanding waits belong to this release.
        unsafe { self.enqueue(Lane::Private, waits, None, fence) }.0
    }

    /// As `release`. The application gets the image back when the second
    /// value goes away.
    ///
    /// # Safety
    /// As for `release`.
    pub unsafe fn release_held(self) -> (Status, Held) {
        // SAFETY: the caller supplies the same guarantees.
        unsafe { self.enqueue(Lane::Private, &[], None, vk::Fence::null()) }
    }

    /// # Safety
    /// The supplied command must copy this image into the acquired lower
    /// image on the selected queue. The caller must hold queue access for
    /// Lane::Call. All input waits and the lower acquire are distinct binary
    /// signals. The slot fence and output semaphore must be ready for reuse.
    /// Keep all resources live through the last use by the device.
    pub unsafe fn copy(self, lane: Lane, waits: &[vk::Semaphore], target: CopyTarget) -> Status {
        // SAFETY: the same conditions.
        unsafe { self.copy_held(lane, waits, target) }.0
    }

    /// The application gets the image back when the second value goes away.
    ///
    /// # Safety
    /// As for `copy`.
    pub unsafe fn copy_held(
        self,
        lane: Lane,
        waits: &[vk::Semaphore],
        target: CopyTarget,
    ) -> (Status, Held) {
        let fence = target.fence;
        // SAFETY: the caller prepared all resources for this submission.
        unsafe { self.enqueue(lane, waits, Some(target), fence) }
    }

    unsafe fn enqueue(
        self,
        lane: Lane,
        waits: &[vk::Semaphore],
        target: Option<CopyTarget>,
        fence: vk::Fence,
    ) -> (Status, Held) {
        let index = self.pending.index();
        let pool = self.pool;
        self.pending.submit_held(lane, |Stamp { value, .. }| {
            let release = pool.release[lane as usize];
            if release == vk::Semaphore::null() {
                return FAILED;
            }
            let n =
                waits.len() + usize::from(target.is_some()) + usize::from(self.source.is_some());
            if n > u32::MAX as usize {
                return OOM;
            }
            let mut local = [vk::Semaphore::null(); 3];
            let mut extra = Vec::new();
            let mut extra_stages = Vec::new();
            let mut extra_values = Vec::new();
            let stages = [vk::PipelineStageFlags::ALL_COMMANDS; 3];
            let mut local_values = [0u64; 3];
            let (all_waits, stages, wait_values) = if n <= 3 {
                (&mut local[..n], &stages[..n], &mut local_values[..n])
            } else {
                if extra.try_reserve_exact(n).is_err()
                    || extra_stages.try_reserve_exact(n).is_err()
                    || extra_values.try_reserve_exact(n).is_err()
                {
                    return OOM;
                }
                extra.resize(n, vk::Semaphore::null());
                extra_stages.resize(n, vk::PipelineStageFlags::ALL_COMMANDS);
                extra_values.resize(n, 0u64);
                (
                    extra.as_mut_slice(),
                    extra_stages.as_slice(),
                    extra_values.as_mut_slice(),
                )
            };
            all_waits[..waits.len()].copy_from_slice(waits);
            if let Some((semaphore, value)) = self.source {
                all_waits[n - 1] = semaphore;
                wait_values[n - 1] = value;
            }
            let mut signals = [vk::Semaphore::null(), release];
            let values = [0, value];
            let command = target.as_ref().map(|t| t.command);
            let start = if let Some(t) = &target {
                all_waits[waits.len()] = t.acquired;
                signals[0] = t.copied;
                0
            } else {
                1
            };
            let mut timeline = vk::TimelineSemaphoreSubmitInfo::default()
                .wait_semaphore_values(wait_values)
                .signal_semaphore_values(&values[start..]);
            let request = vk::SubmitInfo::default()
                .wait_semaphores(all_waits)
                .wait_dst_stage_mask(stages)
                .command_buffers(command.as_slice())
                .signal_semaphores(&signals[start..])
                .push_next(&mut timeline);
            let submit = pool.commands.submit;
            // SAFETY: all submitted arrays remain live through the lower
            // call. Each lane always uses the same queue and timeline.
            let send = || unsafe {
                match lane {
                    Lane::Private => pool.private.submit(
                        submit,
                        &request,
                        fence,
                        Tag {
                            kind: if target.is_some() { 1 } else { 2 },
                            application: Some(index),
                            lower: target.as_ref().map(|t| t.index),
                            ..Tag::default()
                        },
                    ),
                    Lane::Call => submit(pool.caller.unwrap(), 1, &request, fence),
                    Lane::Copy => pool.private.submit_copy(submit, &request, fence),
                }
            };
            if target.is_none() && fence != vk::Fence::null() {
                retry_allocation(send)
            } else {
                send()
            }
        })
    }
}
