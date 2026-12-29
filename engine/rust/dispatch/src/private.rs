// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Serialize access to private queues and publish successful tail signals.
use crate::host::Host;
use ash::vk::{self, Result as Status};
use std::{
    ptr, slice,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex, OnceLock,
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

#[derive(Default)]
struct Tail {
    handle: OnceLock<Option<(vk::Semaphore, vk::PFN_vkDestroySemaphore)>>,
    submitted: AtomicU64,
}

impl Tail {
    unsafe fn enable(&self, device: vk::Device, functions: &Timeline) {
        self.handle.get_or_init(|| {
            // SAFETY: enabled device timeline. A failure keeps acquisition queued.
            unsafe { functions.allocate(device) }
                .ok()
                .map(|handle| (handle, functions.destroy))
        });
    }

    fn handle(&self) -> Option<vk::Semaphore> {
        Some(self.handle.get()?.as_ref()?.0)
    }
}

#[must_use = "retire the private timeline after the device has finished using it"]
pub struct Private {
    device: vk::Device,
    present: vk::Queue,
    graphics: vk::Queue,
    /// Copies outputs in place of the graphics queue.
    copy: Option<vk::Queue>,
    /// Optional queue reserved by the device for compute WSI copies only.
    wsi_copy: Option<vk::Queue>,
    /// Prepares the generator.
    provider: vk::Queue,
    // Graphics tail only. The copy queue has a separate release timeline.
    tail: Arc<Tail>,
    host_disabled: Arc<AtomicBool>,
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
        let tail = Arc::new(Tail::default());
        if let Some(functions) = timeline {
            // SAFETY: the device and timeline support are provided by the caller.
            unsafe { tail.enable(device, &functions) };
        }
        let history = profile && tail.handle().is_some();
        Self {
            device,
            present,
            graphics: present,
            copy: compute,
            wsi_copy: None,
            provider: compute.unwrap_or(present),
            tail,
            host_disabled: Arc::new(AtomicBool::new(false)),
            lock: Arc::new(Mutex::new(history.then(|| Box::new([None; 16])))),
        }
    }

    /// # Safety
    /// The additional handle has the same ownership contract as in `create`.
    pub(crate) unsafe fn with_wsi_copy(mut self, copy: Option<vk::Queue>) -> Self {
        self.wsi_copy = copy;
        self
    }

    // Surface views share one lock. DMA-BUF still copies on compute.
    pub(crate) fn compute_output(&self) -> Option<Self> {
        Some(self.output(self.copy?))
    }

    pub(crate) fn compute_wsi(&self) -> Option<Self> {
        let mut view = self.compute_output()?;
        view.copy = self.wsi_copy.or(view.copy);
        Some(view)
    }

    /// The graphics queue copies in the compute queue's place.
    pub(crate) fn graphics_output(&self) -> Self {
        self.output(self.graphics)
    }

    fn output(&self, queue: vk::Queue) -> Self {
        Self {
            device: self.device,
            present: queue,
            graphics: self.graphics,
            copy: Some(queue),
            wsi_copy: None,
            provider: self.graphics,
            tail: self.tail.clone(),
            host_disabled: self.host_disabled.clone(),
            lock: self.lock.clone(),
        }
    }

    pub(crate) unsafe fn enable_tail(&self, functions: &Timeline) {
        // SAFETY: called before publishing any pool on this queue.
        unsafe { self.tail.enable(self.device, functions) }
    }

    pub(crate) fn device(&self) -> vk::Device {
        self.device
    }

    pub(crate) fn copies(&self) -> bool {
        self.copy.is_some()
    }

    pub(crate) fn host_available(&self) -> bool {
        !self.host_disabled.load(Ordering::Acquire)
    }

    pub(crate) fn disable_host(&self) {
        self.host_disabled.store(true, Ordering::Release);
    }

    pub(crate) fn schedule<T>(
        &self,
        submit: impl FnOnce(vk::Queue) -> Result<T, Status>,
    ) -> Result<T, Status> {
        let _guard = self.lock.lock().map_err(|_| Status::ERROR_UNKNOWN)?;
        submit(self.provider)
    }

    /// # Safety
    /// The request must be valid for the copy queue. Its release timeline is
    /// separate, so the tail does not advance.
    pub(crate) unsafe fn submit_copy(
        &self,
        lower: vk::PFN_vkQueueSubmit,
        info: &vk::SubmitInfo<'_>,
        fence: vk::Fence,
    ) -> Status {
        let Some(queue) = self.copy else {
            return Status::ERROR_INITIALIZATION_FAILED;
        };
        // SAFETY: forwarded from the caller.
        unsafe { self.forward(queue, lower, info, fence) }
    }

    /// # Safety
    /// The request must be valid for the graphics queue. A queued acquire
    /// needs no tail.
    pub(crate) unsafe fn submit_acquire(
        &self,
        lower: vk::PFN_vkQueueSubmit,
        info: &vk::SubmitInfo<'_>,
        fence: vk::Fence,
    ) -> Status {
        // SAFETY: forwarded from the caller.
        unsafe { self.forward(self.graphics, lower, info, fence) }
    }

    /// Submit the last layout transition on the same queue as present.
    pub(crate) unsafe fn submit_transition(
        &self,
        lower: vk::PFN_vkQueueSubmit,
        info: &vk::SubmitInfo<'_>,
    ) -> Status {
        // SAFETY: the caller keeps the command and both semaphores live through idle.
        unsafe { self.forward(self.present, lower, info, vk::Fence::null()) }
    }

    unsafe fn forward(
        &self,
        queue: vk::Queue,
        lower: vk::PFN_vkQueueSubmit,
        info: &vk::SubmitInfo<'_>,
        fence: vk::Fence,
    ) -> Status {
        let Ok(_guard) = self.lock.lock() else {
            return Status::ERROR_UNKNOWN;
        };
        // SAFETY: the same mutex covers all queues and the input lives through the call.
        unsafe { lower(queue, 1, info, fence) }
    }

    /// # Safety
    /// The request must be valid for this private presentation queue. Keep its
    /// handles live through retirement and its backing arrays through the call.
    /// `swapchain` guards the presented swapchain.
    pub unsafe fn present(
        &self,
        lower: vk::PFN_vkQueuePresentKHR,
        info: &vk::PresentInfoKHR<'_>,
        swapchain: &Host,
    ) -> Status {
        let Ok(_guard) = self.lock.lock() else {
            return Status::ERROR_UNKNOWN;
        };
        // SAFETY: this mutex also serializes submit and idle on this queue.
        swapchain.with(|| unsafe { lower(self.present, info) })
    }

    /// Latest successful signal submission. Completion needs a driver query.
    pub fn submitted(&self) -> Option<(vk::Semaphore, u64)> {
        let tail = &self.tail;
        Some((tail.handle()?, tail.submitted.load(Ordering::Acquire)))
    }

    pub fn recent(&self, value: u64) -> Option<Submission> {
        let history = self.lock.try_lock().ok()?;
        history.as_ref()?[value as usize % 16].filter(|s| s.value == value)
    }

    /// # Safety
    /// The original submit must be valid for the private graphics queue.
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
        let forward = || unsafe { lower(self.graphics, 1, info, fence) };
        let cursor = &self.tail;
        let Some(tail) = cursor.handle() else {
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
        let Some(next) = cursor.submitted.load(Ordering::Relaxed).checked_add(1) else {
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
        let status = unsafe { lower(self.graphics, 1, &request, fence) };
        if status == Status::SUCCESS {
            cursor.submitted.store(next, Ordering::Release);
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
        // SAFETY: all private queues remain synchronized across the wait.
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
            // The device owner holds the spare queue. A compute WSI view
            // has already bound it to copy and retains the present queue.
            let queues = [
                Some(self.graphics),
                self.copy,
                Some(self.present),
                self.wsi_copy,
            ];
            for (i, &entry) in queues.iter().enumerate() {
                let Some(queue) = entry else { continue };
                if queues[..i].contains(&entry) {
                    continue;
                }
                // SAFETY: the owner serializes each distinct private queue.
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
        // SAFETY: standalone owner with no outstanding views.
        unsafe { self.retire_tails() };
    }

    // Only the device owner retires tails. Dropping a surface view never does.
    pub(crate) unsafe fn retire_tails(&self) {
        if let Some(Some((handle, destroy))) = self.tail.handle.get() {
            // SAFETY: once per device after the last use of all private queues.
            unsafe { destroy(self.device, *handle, ptr::null()) };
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
        // SAFETY: the owner locks all private queues after the worker joins.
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

#[cfg(test)]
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

    unsafe extern "system" fn graphics_submit(
        queue: vk::Queue,
        _: u32,
        _: *const vk::SubmitInfo<'_>,
        _: vk::Fence,
    ) -> Status {
        if queue.as_raw() == 1 {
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
    fn compute_views_share_the_graphics_tail_but_never_signal_it_from_compute() {
        use std::sync::atomic::Ordering::Relaxed;
        static CREATED: AtomicU64 = AtomicU64::new(0);
        static DESTROYED: AtomicU64 = AtomicU64::new(0);
        unsafe extern "system" fn create(
            _: vk::Device,
            _: *const vk::SemaphoreCreateInfo<'_>,
            _: *const vk::AllocationCallbacks<'_>,
            out: *mut vk::Semaphore,
        ) -> Status {
            // SAFETY: the timeline allocator supplied a valid output pointer.
            unsafe { out.write(vk::Semaphore::from_raw(CREATED.fetch_add(1, Relaxed) + 1)) };
            Status::SUCCESS
        }
        unsafe extern "system" fn destroy(
            _: vk::Device,
            semaphore: vk::Semaphore,
            _: *const vk::AllocationCallbacks<'_>,
        ) {
            DESTROYED.fetch_add(semaphore.as_raw(), Relaxed);
        }

        // SAFETY: only fake handles and synchronous commands are used.
        unsafe {
            let timeline = Timeline { create, destroy };
            let device = Private::create(
                vk::Device::null(),
                vk::Queue::from_raw(1),
                Some(vk::Queue::from_raw(2)),
                None,
                false,
            );
            let first = device.compute_output().unwrap();
            let next = device.graphics_output();
            device.enable_tail(&timeline);
            first.enable_tail(&timeline);
            next.enable_tail(&timeline);
            assert_eq!(CREATED.load(Relaxed), 1);
            for (view, copy) in [
                (&first, copy as vk::PFN_vkQueueSubmit),
                (&next, graphics_submit),
            ] {
                assert_eq!(
                    view.submit_copy(copy, &vk::SubmitInfo::default(), vk::Fence::null()),
                    Status::SUCCESS
                );
                assert_eq!(view.submitted(), Some((vk::Semaphore::from_raw(1), 0)));
            }
            assert_eq!(
                first.submit(
                    graphics_submit,
                    &vk::SubmitInfo::default(),
                    vk::Fence::null(),
                    Tag::default()
                ),
                Status::SUCCESS
            );
            assert_eq!(device.submitted(), Some((vk::Semaphore::from_raw(1), 1)));
            assert_eq!(first.submitted(), next.submitted());
            next.disable_host();
            assert!(!first.host_available());
            assert!(!device.host_available());
            drop((first, next));
            device.retire();
        }
        assert_eq!(DESTROYED.load(Relaxed), 1);
    }

    #[test]
    fn dedicated_copy_keeps_compute_presentation_and_drains_each_private_queue_once() {
        use std::sync::atomic::Ordering::Relaxed;
        static MASK: AtomicU64 = AtomicU64::new(0);
        unsafe extern "system" fn idle(q: vk::Queue) -> Status {
            let bit = 1u64 << q.as_raw();
            if MASK.fetch_or(bit, Relaxed) & bit != 0 {
                return Status::ERROR_UNKNOWN;
            }
            Status::SUCCESS
        }
        let [graphics, compute, transfer] = [1, 2, 3].map(vk::Queue::from_raw);
        // SAFETY: synthetic handles and a synchronous fake wait command.
        unsafe {
            let owner = Private::create(vk::Device::null(), graphics, Some(compute), None, false)
                .with_wsi_copy(Some(transfer));
            let view = owner.compute_wsi().unwrap();
            assert_eq!(view.copy, Some(transfer));
            assert_eq!(view.present, compute);
            assert_eq!(
                view.submit_transition(copy, &vk::SubmitInfo::default()),
                Status::SUCCESS
            );
            assert_eq!(view.provider, graphics);
            assert!(Arc::ptr_eq(&view.lock, &owner.lock));
            assert_eq!(owner.compute_output().unwrap().copy, Some(compute));
            assert_eq!(owner.graphics_output().copy, Some(graphics));
            for queues in [&owner, &view] {
                assert_eq!(queues.private_idle(idle), Status::SUCCESS);
                assert_eq!(MASK.swap(0, Relaxed), 0b1110);
            }
            drop(view);
            owner.retire();
        }
    }

    #[test]
    fn an_output_copies_and_presents_on_one_queue_and_shares_synchronization() {
        let graphics = vk::Queue::from_raw(1);
        let compute = vk::Queue::from_raw(2);
        // SAFETY: all calls use local fakes with opaque handles and no GPU resources.
        unsafe {
            let original =
                Private::create(vk::Device::null(), graphics, Some(compute), None, false);
            for view in [
                original.compute_output().unwrap(),
                original.graphics_output(),
            ] {
                let on_compute = view.present == compute;
                let copy = if on_compute { copy } else { graphics_submit };
                assert!(Arc::ptr_eq(&original.lock, &view.lock));
                assert_eq!(view.schedule(Ok), Ok(graphics));
                assert_eq!(
                    view.submit_copy(copy, &vk::SubmitInfo::default(), vk::Fence::null()),
                    Status::SUCCESS
                );
                assert_eq!(
                    view.present(present, &vk::PresentInfoKHR::default(), &Host::default()),
                    if on_compute {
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
