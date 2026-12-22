// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Serialize access to both private queues and publish successful tail signals.
use ash::vk::{self, Result as Status};
use std::{
    ptr, slice,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex,
    },
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Tag {
    pub kind: u8,
    pub application: Option<u32>,
    pub lower: Option<u32>,
    pub reason: u8,
    pub source: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Submission {
    pub value: u64,
    pub tag: Tag,
    pub waits: u32,
    pub fence: vk::Fence,
}

pub struct Timeline {
    pub create: vk::PFN_vkCreateSemaphore,
    pub destroy: vk::PFN_vkDestroySemaphore,
}

impl Timeline {
    /// The device must support timeline semaphores and own these functions.
    pub(crate) unsafe fn allocate(&self, device: vk::Device) -> Result<vk::Semaphore, Status> {
        let mut kind =
            vk::SemaphoreTypeCreateInfo::default().semaphore_type(vk::SemaphoreType::TIMELINE);
        let info = vk::SemaphoreCreateInfo::default().push_next(&mut kind);
        let mut handle = vk::Semaphore::null();
        // SAFETY: the caller enabled timeline semaphores for the device.
        let status = unsafe { (self.create)(device, &info, ptr::null(), &mut handle) };
        if status != Status::SUCCESS {
            return Err(status);
        }
        if handle == vk::Semaphore::null() {
            return Err(Status::ERROR_INITIALIZATION_FAILED);
        }
        Ok(handle)
    }
}

type History = [Option<Submission>; 16];

#[must_use = "retire the private timeline after the device has finished using it"]
pub struct Private {
    device: vk::Device,
    wsi: vk::Queue,
    output: vk::Queue,
    provider: Option<vk::Queue>,
    tail: Option<(vk::Semaphore, vk::PFN_vkDestroySemaphore)>,
    submitted: AtomicU64,
    host_disabled: AtomicBool,
    lock: Arc<Mutex<Option<Box<History>>>>,
}

impl Private {
    /// # Safety
    /// Queues must be live private queues of this device and remain exclusively
    /// synchronized by this owner. Supply timeline functions only when the
    /// device has the feature enabled. All handles must outlive this owner.
    pub unsafe fn create(
        device: vk::Device,
        present: vk::Queue,
        compute: Option<vk::Queue>,
        timeline: Option<Timeline>,
        profile: bool,
    ) -> Self {
        let tail = timeline.and_then(|functions| {
            // SAFETY: timeline creation is optional on this device.
            unsafe { functions.allocate(device) }
                .ok()
                .map(|handle| (handle, functions.destroy))
        });
        Self {
            device,
            wsi: present,
            output: present,
            provider: compute,
            tail,
            submitted: AtomicU64::new(0),
            host_disabled: AtomicBool::new(false),
            lock: Arc::new(Mutex::new(
                (profile && tail.is_some()).then(|| Box::new([None; 16])),
            )),
        }
    }

    // One surface can support compute presentation while another needs
    // graphics. Both views serialize the same two queues, including idle.
    #[cfg(feature = "layer-probe")]
    pub(crate) fn compute_output(&self, compute_wsi: bool) -> Option<Self> {
        let output = self.provider?;
        if self.tail.is_some() {
            return None;
        }
        Some(Self {
            device: self.device,
            wsi: if compute_wsi { output } else { self.output },
            output,
            provider: Some(self.output),
            tail: None,
            submitted: AtomicU64::new(0),
            host_disabled: AtomicBool::new(false),
            lock: self.lock.clone(),
        })
    }

    pub(crate) fn device(&self) -> vk::Device {
        self.device
    }

    pub(crate) fn has_compute(&self) -> bool {
        self.provider.is_some()
    }

    pub(crate) fn host_available(&self) -> bool {
        !self.host_disabled.load(Ordering::Acquire)
    }

    pub(crate) fn disable_host(&self) {
        self.host_disabled.store(true, Ordering::Release);
    }

    #[cfg(feature = "layer-probe")]
    pub(crate) fn schedule<T>(
        &self,
        submit: impl FnOnce(vk::Queue) -> Result<T, Status>,
    ) -> Result<T, Status> {
        let _guard = self.lock.lock().map_err(|_| Status::ERROR_UNKNOWN)?;
        submit(self.provider.unwrap_or(self.output))
    }

    /// The request must be valid for the chosen private queue. A compute
    /// copy has its own release timeline. A queued acquire needs no tail.
    pub(crate) unsafe fn untailed(
        &self,
        compute: bool,
        lower: vk::PFN_vkQueueSubmit,
        info: &vk::SubmitInfo<'_>,
        fence: vk::Fence,
    ) -> Status {
        let queue = if compute {
            let Some(queue) = self.provider else {
                return Status::ERROR_INITIALIZATION_FAILED;
            };
            queue
        } else {
            self.output
        };
        let Ok(_guard) = self.lock.lock() else {
            return Status::ERROR_UNKNOWN;
        };
        // SAFETY: the same mutex covers both queues and the input lives through the call.
        unsafe { lower(queue, 1, info, fence) }
    }

    /// # Safety
    /// The request must be valid for this private presentation queue. Keep its
    /// handles live through retirement and its backing arrays through the call.
    pub unsafe fn present(
        &self,
        lower: vk::PFN_vkQueuePresentKHR,
        info: &vk::PresentInfoKHR<'_>,
    ) -> Status {
        let Ok(_guard) = self.lock.lock() else {
            return Status::ERROR_UNKNOWN;
        };
        // SAFETY: this mutex also serializes submit and idle on this queue.
        unsafe { lower(self.wsi, info) }
    }

    /// Latest successful signal submission. Completion needs a driver query.
    pub fn submitted(&self) -> Option<(vk::Semaphore, u64)> {
        self.tail
            .map(|(handle, _)| (handle, self.submitted.load(Ordering::Acquire)))
    }

    pub fn recent(&self, value: u64) -> Option<Submission> {
        let history = self.lock.try_lock().ok()?;
        history.as_ref()?[value as usize % 16].filter(|s| s.value == value)
    }

    /// # Safety
    /// The original submit must be valid for the private presentation queue.
    /// The caller retains wait and signal arrays through the call and must
    /// never include the private tail itself. Keep all submitted resources
    /// live until the device finishes using them.
    pub unsafe fn submit(
        &self,
        lower: vk::PFN_vkQueueSubmit,
        info: &vk::SubmitInfo<'_>,
        fence: vk::Fence,
        tag: Tag,
    ) -> Status {
        let Ok(mut history) = self.lock.lock() else {
            return Status::ERROR_UNKNOWN;
        };
        // SAFETY: the queue is locked and the input is valid unchanged.
        let forward = || unsafe { lower(self.output, 1, info, fence) };
        let Some((tail, _)) = self.tail else {
            return forward();
        };
        let mut timeline = vk::TimelineSemaphoreSubmitInfo::default();
        if !info.p_next.is_null() {
            let header = info.p_next.cast::<vk::BaseInStructure<'_>>();
            // SAFETY: read only the common header before checking the tag.
            if unsafe { (*header).s_type } != vk::StructureType::TIMELINE_SEMAPHORE_SUBMIT_INFO {
                return forward();
            }
            // SAFETY: the tag identifies the structure. Modify only a local copy.
            timeline = unsafe {
                info.p_next
                    .cast::<vk::TimelineSemaphoreSubmitInfo<'_>>()
                    .read()
            };
            if !timeline.p_next.is_null()
                || (timeline.signal_semaphore_value_count != 0
                    && timeline.signal_semaphore_value_count != info.signal_semaphore_count)
            {
                return forward();
            }
        }
        let Some(count) = info.signal_semaphore_count.checked_add(1) else {
            return Status::ERROR_OUT_OF_HOST_MEMORY;
        };
        let Some(next) = self.submitted.load(Ordering::Relaxed).checked_add(1) else {
            return Status::ERROR_UNKNOWN;
        };
        let mut stack_signals = [vk::Semaphore::null(); 3];
        let mut stack_values = [0u64; 3];
        let (mut extra_signals, mut extra_values) = (Vec::new(), Vec::new());
        let count = count as usize;
        let (signals, values) = if count <= 3 {
            (&mut stack_signals[..count], &mut stack_values[..count])
        } else {
            if extra_signals.try_reserve_exact(count).is_err()
                || extra_values.try_reserve_exact(count).is_err()
            {
                return Status::ERROR_OUT_OF_HOST_MEMORY;
            }
            extra_signals.resize(count, vk::Semaphore::null());
            extra_values.resize(count, 0);
            (extra_signals.as_mut_slice(), extra_values.as_mut_slice())
        };
        let n = count - 1;
        if n != 0 {
            // SAFETY: application arrays span n original signals and, when
            // present, exactly n values. The final slots are our private tail.
            unsafe {
                signals[..n].copy_from_slice(slice::from_raw_parts(info.p_signal_semaphores, n));
                if timeline.signal_semaphore_value_count != 0 {
                    values[..n].copy_from_slice(slice::from_raw_parts(
                        timeline.p_signal_semaphore_values,
                        n,
                    ));
                }
            }
        }
        signals[n] = tail;
        values[n] = next;
        timeline = timeline.signal_semaphore_values(values);
        let mut request = (*info).signal_semaphores(signals);
        request.p_next = ptr::from_ref(&timeline).cast();
        // SAFETY: both arrays and the timeline node stay live through the call.
        let status = unsafe { lower(self.output, 1, &request, fence) };
        if status == Status::SUCCESS {
            self.submitted.store(next, Ordering::Release);
            if let Some(records) = history.as_mut() {
                records[next as usize % 16] = Some(Submission {
                    value: next,
                    tag,
                    waits: info.wait_semaphore_count,
                    fence,
                });
            }
        }
        status
    }

    /// # Safety
    /// The caller must synchronize all application queues and provide the
    /// matching lower wait function. Drain workers before taking this lock.
    pub unsafe fn device_idle(&self, lower: vk::PFN_vkDeviceWaitIdle) -> Status {
        let Ok(_guard) = self.lock.lock() else {
            return Status::ERROR_UNKNOWN;
        };
        // SAFETY: both private queues remain synchronized across the wait.
        unsafe { lower(self.device) }
    }

    /// # Safety
    /// Supply the device's lower wait command after draining the retiring
    /// worker. No access to an application queue is required.
    pub unsafe fn private_idle(&self, lower: vk::PFN_vkQueueWaitIdle) -> Status {
        {
            let Ok(_guard) = self.lock.lock() else {
                return Status::ERROR_UNKNOWN;
            };
            for queue in [
                Some(self.output),
                self.provider.filter(|&q| q != self.output),
            ]
            .into_iter()
            .flatten()
            {
                // SAFETY: the owner serializes both distinct private queues.
                let status = unsafe { lower(queue) };
                if status != Status::SUCCESS {
                    return status;
                }
            }
        }
        Status::SUCCESS
    }

    /// # Safety
    /// The caller holds host access to this recognized application queue,
    /// has drained workers and supplies the device's lower wait function.
    pub unsafe fn queue_idle(
        &self,
        application: vk::Queue,
        lower: vk::PFN_vkQueueWaitIdle,
    ) -> Status {
        // SAFETY: the caller drained workers and supplied the matching command.
        let status = unsafe { self.private_idle(lower) };
        if status != Status::SUCCESS {
            return status;
        }
        // SAFETY: caller owns host access to the application queue.
        unsafe { lower(application) }
    }

    /// # Safety
    /// All operations using the private tail must have completed. No
    /// destructor can establish this condition by itself.
    pub unsafe fn retire(self) {
        if let Some((handle, destroy)) = self.tail {
            // SAFETY: consumed once, with the original device and allocator.
            unsafe { destroy(self.device, handle, ptr::null()) };
        }
    }
}

/// Borrow one device's live records for the duration of an idle call.
pub struct Idle<'a, T> {
    pub device: vk::Device,
    pub application: &'a [crate::device::Bound],
    pub private: Option<&'a Private>,
    pub live: &'a crate::registry::Registry<T>,
}

impl<T> Idle<'_, T> {
    fn drain(&self, mut complete: impl FnMut(&mut T)) {
        self.live.visit(|_, context| {
            // Do not skip the other contexts if one completion unwinds.
            crate::contain((), || {
                context.with(&mut complete);
            });
        });
    }

    /// # Safety
    /// The caller owns host access to every application queue of this device,
    /// supplies the matching lower wait, and joins all work in complete.
    pub unsafe fn device_idle(
        &self,
        lower: vk::PFN_vkDeviceWaitIdle,
        complete: impl FnMut(&mut T),
    ) -> Status {
        self.drain(complete);
        // SAFETY: the owner locks both private queues after the worker joins.
        unsafe {
            match self.private {
                Some(owner) => owner.device_idle(lower),
                None => lower(self.device),
            }
        }
    }

    /// # Safety
    /// The caller owns host access to queue and provides its lower wait.
    /// For registered queues complete joins all deferred work for a context.
    pub unsafe fn queue_idle(
        &self,
        queue: vk::Queue,
        lower: vk::PFN_vkQueueWaitIdle,
        complete: impl FnMut(&mut T),
    ) -> Status {
        if self.application.iter().any(|q| q.handle == queue) {
            self.drain(complete);
            if let Some(owner) = self.private {
                // SAFETY: this device owns both the queue and all drained work.
                return unsafe { owner.queue_idle(queue, lower) };
            }
        }
        // SAFETY: no private queue participates in this wait.
        unsafe { lower(queue) }
    }
}

#[cfg(all(test, feature = "layer-probe"))]
mod tests {
    use super::*;
    use ash::vk::Handle;

    unsafe extern "system" fn copy(
        queue: vk::Queue,
        _: u32,
        _: *const vk::SubmitInfo<'_>,
        _: vk::Fence,
    ) -> Status {
        if queue.as_raw() == 2 {
            Status::SUCCESS
        } else {
            Status::ERROR_UNKNOWN
        }
    }

    unsafe extern "system" fn present(
        queue: vk::Queue,
        _: *const vk::PresentInfoKHR<'_>,
    ) -> Status {
        if queue.as_raw() == 2 {
            Status::SUCCESS
        } else {
            Status::SUBOPTIMAL_KHR
        }
    }

    #[test]
    fn both_output_routes_submit_copies_on_compute_and_share_synchronization() {
        let graphics = vk::Queue::from_raw(1);
        let compute = vk::Queue::from_raw(2);
        // SAFETY: all calls use local fakes with opaque handles and no GPU resources.
        unsafe {
            let original =
                Private::create(vk::Device::null(), graphics, Some(compute), None, false);
            for compute_wsi in [true, false] {
                let view = original.compute_output(compute_wsi).unwrap();
                assert!(Arc::ptr_eq(&original.lock, &view.lock));
                assert_eq!(view.schedule(Ok), Ok(graphics));
                assert_eq!(
                    view.untailed(false, copy, &vk::SubmitInfo::default(), vk::Fence::null()),
                    Status::SUCCESS
                );
                assert_eq!(
                    view.present(present, &vk::PresentInfoKHR::default()),
                    if compute_wsi {
                        Status::SUCCESS
                    } else {
                        Status::SUBOPTIMAL_KHR
                    }
                );
            }
            assert_eq!(original.schedule(Ok), Ok(compute));
        }
    }
}
