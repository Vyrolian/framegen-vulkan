// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Serialize access to both private queues and publish successful tail signals.
use crate::host::{Host, Named};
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
    wsi: vk::Queue,
    graphics: vk::Queue,
    compute: Option<vk::Queue>,
    #[cfg(feature = "layer-probe")]
    provider: vk::Queue,
    // Graphics tail only. Compute copies have a separate release timeline.
    tail: Arc<Tail>,
    host_disabled: Arc<AtomicBool>,
    named: Arc<Named>,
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
            wsi: present,
            graphics: present,
            compute,
            #[cfg(feature = "layer-probe")]
            provider: compute.unwrap_or(present),
            tail,
            host_disabled: Arc::new(AtomicBool::new(false)),
            named: Arc::default(),
            lock: Arc::new(Mutex::new(history.then(|| Box::new([None; 16])))),
        }
    }

    // One surface can support compute presentation while another needs
    // graphics. Both views serialize the same two queues, including idle.
    #[cfg(feature = "layer-probe")]
    pub(crate) fn compute_output(&self, compute_wsi: bool) -> Option<Self> {
        let compute = self.compute?;
        Some(Self {
            device: self.device,
            wsi: if compute_wsi { compute } else { self.graphics },
            graphics: self.graphics,
            compute: Some(compute),
            provider: self.graphics,
            tail: self.tail.clone(),
            host_disabled: self.host_disabled.clone(),
            named: self.named.clone(),
            lock: self.lock.clone(),
        })
    }

    #[cfg(feature = "layer-probe")]
    pub(crate) unsafe fn enable_tail(&self, functions: &Timeline) {
        // SAFETY: called before publishing any pool on this queue.
        unsafe { self.tail.enable(self.device, functions) }
    }

    pub(crate) fn device(&self) -> vk::Device {
        self.device
    }

    pub(crate) fn has_compute(&self) -> bool {
        self.compute.is_some()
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
        submit(self.provider)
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
            let Some(queue) = self.compute else {
                return Status::ERROR_INITIALIZATION_FAILED;
            };
            queue
        } else {
            self.graphics
        };
        let Ok(_guard) = self.lock.lock() else {
            return Status::ERROR_UNKNOWN;
        };
        let _named = self.named.enter(fence);
        // SAFETY: the same mutex covers both queues and the input lives through the call.
        unsafe { lower(queue, 1, info, fence) }
    }

    /// # Safety
    /// The request must be valid for this private presentation queue. Keep its
    /// handles live through retirement and its backing arrays through the call.
    /// `fence` is the presentation fence in its chain and `swapchain` guards
    /// the presented swapchain.
    pub unsafe fn present(
        &self,
        lower: vk::PFN_vkQueuePresentKHR,
        info: &vk::PresentInfoKHR<'_>,
        fence: vk::Fence,
        swapchain: &Host,
    ) -> Status {
        let Ok(_guard) = self.lock.lock() else {
            return Status::ERROR_UNKNOWN;
        };
        let _named = self.named.enter(fence);
        // SAFETY: this mutex also serializes submit and idle on this queue.
        swapchain.with(|| unsafe { lower(self.wsi, info) })
    }

    /// Call before the application resets or destroys fences. They have
    /// signaled, so any private command that names one has already begun.
    #[cfg(feature = "layer-probe")]
    pub(crate) fn settle(&self, fences: &[vk::Fence]) {
        if self.named.contains(fences) {
            drop(self.lock.lock());
        }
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
        let _named = self.named.enter(fence);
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

    /// Complete a fence that no presentation or release consumed.
    ///
    /// # Safety
    /// The fence must be unsignaled, without any pending operation.
    #[cfg(feature = "layer-probe")]
    pub(crate) unsafe fn signal(&self, lower: vk::PFN_vkQueueSubmit, fence: vk::Fence) -> Status {
        crate::transport::retry_allocation(|| {
            // SAFETY: an empty submission on private graphics owns the fence.
            unsafe { self.submit(lower, &vk::SubmitInfo::default(), fence, Tag::default()) }
        })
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
                Some(self.graphics),
                self.compute.filter(|&q| q != self.graphics),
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
        // SAFETY: standalone owner with no outstanding views.
        unsafe { self.retire_tails() };
    }

    // Only the device owner retires tails. Dropping a surface view never does.
    pub(crate) unsafe fn retire_tails(&self) {
        if let Some(Some((handle, destroy))) = self.tail.handle.get() {
            // SAFETY: once per device after the last use of both queues.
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
            let first = device.compute_output(true).unwrap();
            let next = device.compute_output(false).unwrap();
            device.enable_tail(&timeline);
            first.enable_tail(&timeline);
            next.enable_tail(&timeline);
            assert_eq!(CREATED.load(Relaxed), 1);
            for view in [&first, &next] {
                assert_eq!(
                    view.untailed(true, copy, &vk::SubmitInfo::default(), vk::Fence::null()),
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
                    view.untailed(true, copy, &vk::SubmitInfo::default(), vk::Fence::null()),
                    Status::SUCCESS
                );
                assert_eq!(
                    view.present(
                        present,
                        &vk::PresentInfoKHR::default(),
                        vk::Fence::null(),
                        &Host::default()
                    ),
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

    static STARTED: AtomicBool = AtomicBool::new(false);
    static RETURNED: AtomicBool = AtomicBool::new(false);
    unsafe extern "system" fn slow_present(
        _: vk::Queue,
        _: *const vk::PresentInfoKHR<'_>,
    ) -> Status {
        STARTED.store(true, Ordering::Release);
        std::thread::sleep(std::time::Duration::from_millis(20));
        RETURNED.store(true, Ordering::Release);
        Status::SUCCESS
    }

    #[test]
    fn a_fence_is_not_reset_inside_the_present_that_names_it() {
        let (fence, other) = (vk::Fence::from_raw(7), vk::Fence::from_raw(8));
        let queue = vk::Queue::from_raw(1);
        // SAFETY: local fakes with opaque handles and no GPU resources.
        let private = unsafe { Private::create(vk::Device::null(), queue, None, None, false) };
        std::thread::scope(|threads| {
            threads.spawn(|| {
                let info = vk::PresentInfoKHR::default();
                // SAFETY: as above.
                unsafe { private.present(slow_present, &info, fence, &Host::default()) }
            });
            while !STARTED.load(Ordering::Acquire) {
                std::hint::spin_loop();
            }
            private.settle(&[other]);
            assert!(!RETURNED.load(Ordering::Acquire));
            private.settle(&[other, fence]);
            assert!(RETURNED.load(Ordering::Acquire));
        });
        assert!(!private.named.contains(&[fence, vk::Fence::null()]));
    }
}
