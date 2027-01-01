// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! Sees whether the GPU ran out of the game's work on the queue on which the
//! game presents. Every submission with work gets one more batch, which only
//! signals a timeline of the layer. If that signal has arrived when the next
//! submission comes, the GPU had finished everything before it.
//!
//! The game's own semaphores would not do. It can destroy one as soon as its
//! last use finished, and it need not signal any.
use ash::vk::{self, Handle};
use fgvk_policy::Time;
use std::{
    ptr, slice,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering::*},
        OnceLock,
    },
    time::Duration,
};

/// The game's batches in one call that get ours in the same call.
const INLINE: usize = 8;
/// Looks at the timeline before the device goes, 0.1 ms apart.
const PATIENCE: usize = 1000;

/// When the GPU may have had nothing to do since the present before.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Work {
    /// The first submission with work.
    pub first: Time,
    /// Last observation of a drained queue at submission or hand-over.
    pub dry: Option<Time>,
}

/// One queue of the game. Vulkan has the game synchronize all submissions
/// and presents of a queue, so these values never change at the same time.
struct Line {
    queue: vk::Queue,
    timeline: vk::Semaphore,
    on: AtomicBool,
    /// The latest value that a submission signals.
    submitted: AtomicU64,
    /// Nanoseconds, or zero for none.
    first: AtomicU64,
    dry: AtomicU64,
}

pub struct Feed {
    device: vk::Device,
    create: vk::PFN_vkCreateSemaphore,
    destroy: vk::PFN_vkDestroySemaphore,
    counter: vk::PFN_vkGetSemaphoreCounterValue,
    /// None after a failure. A game presents from one queue as a rule.
    lines: [OnceLock<Option<Line>>; 2],
}

/// The value that one more batch after a submission signals.
struct Ticket<'a> {
    line: &'a Line,
    value: u64,
}

impl Ticket<'_> {
    /// Submit the game's batches and ours after them, in one call unless
    /// there are many. `call` gets whether to pass the game's fence.
    fn submit<T: Copy + Default>(
        &self,
        batches: &[T],
        own: T,
        call: impl Fn(&[T], bool) -> vk::Result,
    ) -> vk::Result {
        let mut together = [T::default(); INLINE + 1];
        let Some(used) = together.get_mut(..=batches.len()) else {
            let result = call(batches, true);
            if result == vk::Result::SUCCESS {
                self.settle(call(slice::from_ref(&own), false));
            }
            return result;
        };
        used[..batches.len()].copy_from_slice(batches);
        used[batches.len()] = own;
        let result = call(used, true);
        self.settle(result);
        result
    }

    fn settle(&self, result: vk::Result) {
        if result == vk::Result::SUCCESS {
            self.line.submitted.store(self.value, Relaxed);
        } else {
            // The count can no longer say what finished.
            self.line.on.store(false, Relaxed);
        }
    }
}

impl Feed {
    /// # Safety
    /// The functions belong to this live device, which enabled timelines.
    /// `retire` must run before the device is destroyed.
    pub unsafe fn new(
        device: vk::Device,
        create: vk::PFN_vkCreateSemaphore,
        destroy: vk::PFN_vkDestroySemaphore,
        counter: vk::PFN_vkGetSemaphoreCounterValue,
    ) -> Self {
        Self {
            device,
            create,
            destroy,
            counter,
            lines: Default::default(),
        }
    }

    fn line(&self, queue: vk::Queue) -> Option<&Line> {
        self.lines
            .iter()
            .filter_map(|l| l.get()?.as_ref())
            .find(|l| l.queue == queue)
    }

    /// Follow the submissions to this queue from now on, or stop.
    pub fn follow(&self, queue: vk::Queue, on: bool) {
        if let Some(line) = self.line(queue) {
            line.on.store(on, Relaxed);
        } else if on {
            if let Some(free) = self.lines.iter().find(|l| l.get().is_none()) {
                free.get_or_init(|| self.open(queue));
            }
        }
    }

    /// Follow nothing until the next `follow`. The other swapchains of the
    /// device ask for it again with their next present.
    pub fn pause(&self) {
        for line in self.lines.iter().filter_map(|l| l.get()?.as_ref()) {
            line.on.store(false, Relaxed);
        }
    }

    fn open(&self, queue: vk::Queue) -> Option<Line> {
        let mut kind =
            vk::SemaphoreTypeCreateInfo::default().semaphore_type(vk::SemaphoreType::TIMELINE);
        let info = vk::SemaphoreCreateInfo::default().push_next(&mut kind);
        let mut timeline = vk::Semaphore::null();
        // SAFETY: the device enabled timelines, as `new` requires.
        let result = unsafe { (self.create)(self.device, &info, ptr::null(), &mut timeline) };
        (result == vk::Result::SUCCESS && !timeline.is_null()).then(|| Line {
            queue,
            timeline,
            on: AtomicBool::new(true),
            submitted: AtomicU64::new(0),
            first: AtomicU64::new(0),
            dry: AtomicU64::new(0),
        })
    }

    /// What the game submitted to this queue since its last present there.
    /// None when nobody followed it, or without work.
    pub fn take(&self, queue: vk::Queue) -> Option<Work> {
        let line = self.line(queue)?;
        let time = |ns: u64| (ns != 0).then(|| Time::from_ns(ns));
        let (first, dry) = (line.first.swap(0, Relaxed), line.dry.swap(0, Relaxed));
        time(first)
            .filter(|_| line.on.load(Relaxed))
            .map(|first| Work {
                first,
                dry: time(dry),
            })
    }

    fn finished(&self, line: &Line, submitted: u64) -> bool {
        let mut finished = 0;
        // SAFETY: this device owns the timeline until `retire`.
        let result = unsafe { (self.counter)(self.device, line.timeline, &mut finished) };
        result == vk::Result::SUCCESS && finished >= submitted
    }

    /// A game can submit all its work, wait on a token and then present.
    /// No later submission would see the queue drain during that wait.
    pub(crate) fn at_present(
        &self,
        queue: vk::Queue,
        at: Time,
        held: impl FnOnce(Time) -> bool,
    ) -> Option<Work> {
        let mut work = self.take(queue)?;
        if held(work.first) {
            let line = self.line(queue)?;
            if self.finished(line, line.submitted.load(Relaxed)) {
                work.dry = Some(at);
            }
        }
        Some(work)
    }

    fn note(&self, queue: vk::Queue, now: Time) -> Option<Ticket<'_>> {
        let line = self.line(queue).filter(|l| l.on.load(Relaxed))?;
        let submitted = line.submitted.load(Relaxed);
        if line.first.load(Relaxed) == 0 {
            line.first.store(now.ns(), Relaxed);
        } else if self.finished(line, submitted) {
            line.dry.store(now.ns(), Relaxed);
        }
        Some(Ticket {
            line,
            value: submitted + 1,
        })
    }

    /// Forward a vkQueueSubmit that the game made at `now`.
    ///
    /// # Safety
    /// As for `lower`, the vkQueueSubmit of this device.
    pub unsafe fn submit(
        &self,
        lower: vk::PFN_vkQueueSubmit,
        now: Time,
        queue: vk::Queue,
        batches: &[vk::SubmitInfo<'_>],
        fence: vk::Fence,
    ) -> vk::Result {
        let call = |batches: &[vk::SubmitInfo<'_>], fenced: bool| {
            let fence = if fenced { fence } else { vk::Fence::null() };
            // SAFETY: guaranteed by the caller. Our batch only signals a new
            // value of a timeline that nothing else signals.
            unsafe { lower(queue, batches.len() as u32, batches.as_ptr(), fence) }
        };
        let works = batches.iter().any(|b| b.command_buffer_count != 0);
        let Some(ticket) = works.then(|| self.note(queue, now)).flatten() else {
            return call(batches, true);
        };
        let mut value = vk::TimelineSemaphoreSubmitInfo::default()
            .signal_semaphore_values(slice::from_ref(&ticket.value));
        let own = vk::SubmitInfo::default()
            .signal_semaphores(slice::from_ref(&ticket.line.timeline))
            .push_next(&mut value);
        ticket.submit(batches, own, call)
    }

    /// Forward a vkQueueSubmit2 that the game made at `now`.
    ///
    /// # Safety
    /// As for `lower`, the vkQueueSubmit2 of this device.
    pub unsafe fn submit2(
        &self,
        lower: vk::PFN_vkQueueSubmit2,
        now: Time,
        queue: vk::Queue,
        batches: &[vk::SubmitInfo2<'_>],
        fence: vk::Fence,
    ) -> vk::Result {
        let call = |batches: &[vk::SubmitInfo2<'_>], fenced: bool| {
            let fence = if fenced { fence } else { vk::Fence::null() };
            // SAFETY: as in `submit`.
            unsafe { lower(queue, batches.len() as u32, batches.as_ptr(), fence) }
        };
        let works = batches.iter().any(|b| b.command_buffer_info_count != 0);
        let Some(ticket) = works.then(|| self.note(queue, now)).flatten() else {
            return call(batches, true);
        };
        let signal = vk::SemaphoreSubmitInfo::default()
            .semaphore(ticket.line.timeline)
            .value(ticket.value)
            .stage_mask(vk::PipelineStageFlags2::ALL_COMMANDS);
        let own = vk::SubmitInfo2::default().signal_semaphore_infos(slice::from_ref(&signal));
        ticket.submit(batches, own, call)
    }

    /// # Safety
    /// The device is about to be destroyed. The caller has exclusive
    /// access to its queues and supplies their lower vkQueueWaitIdle.
    pub unsafe fn retire(&self, idle: vk::PFN_vkQueueWaitIdle) {
        for line in self.lines.iter().filter_map(|l| l.get()?.as_ref()) {
            line.on.store(false, Relaxed);
            // The game may know from a semaphore of its last batch that its
            // work finished. Ours comes right after that one.
            let submitted = line.submitted.load(Relaxed);
            let mut done = false;
            for _ in 0..PATIENCE {
                let mut finished = 0;
                // SAFETY: the timeline is still live.
                let result = unsafe { (self.counter)(self.device, line.timeline, &mut finished) };
                done = result == vk::Result::ERROR_DEVICE_LOST
                    || result == vk::Result::SUCCESS && finished >= submitted;
                if done || result != vk::Result::SUCCESS {
                    break;
                }
                std::thread::sleep(Duration::from_micros(100));
            }
            if !done {
                // SAFETY: device teardown has exclusive access to this queue.
                let status = unsafe { idle(line.queue) };
                if !matches!(status, vk::Result::SUCCESS | vk::Result::ERROR_DEVICE_LOST) {
                    log!("framegen-vulkan: keeping submission timeline after queue idle failed: {status:?}");
                    continue;
                }
            }
            // SAFETY: the last signal completed, the queue drained or the device was lost.
            unsafe { (self.destroy)(self.device, line.timeline, ptr::null()) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[derive(Default)]
    struct Driver {
        finished: u64,
        drains: usize,
        fail_counter: bool,
        live: i32,
        refuse: bool,
        /// Batches of each call, whether it had the fence, and our value.
        calls: Vec<(usize, bool, Option<u64>)>,
    }
    thread_local!(static DRIVER: RefCell<Driver> = RefCell::default());
    fn driver<R>(call: impl FnOnce(&mut Driver) -> R) -> R {
        DRIVER.with(|d| call(&mut d.borrow_mut()))
    }

    unsafe extern "system" fn create(
        _: vk::Device,
        _: *const vk::SemaphoreCreateInfo<'_>,
        _: *const vk::AllocationCallbacks<'_>,
        out: *mut vk::Semaphore,
    ) -> vk::Result {
        driver(|d| d.live += 1);
        // SAFETY: the caller passes a writable handle.
        unsafe { *out = vk::Semaphore::from_raw(99) };
        vk::Result::SUCCESS
    }
    unsafe extern "system" fn destroy(
        _: vk::Device,
        _: vk::Semaphore,
        _: *const vk::AllocationCallbacks<'_>,
    ) {
        driver(|d| d.live -= 1);
    }
    unsafe extern "system" fn counter(
        _: vk::Device,
        _: vk::Semaphore,
        out: *mut u64,
    ) -> vk::Result {
        if driver(|d| d.fail_counter) {
            return vk::Result::ERROR_OUT_OF_HOST_MEMORY;
        }
        // SAFETY: the caller passes a writable value.
        unsafe { *out = driver(|d| d.finished) };
        vk::Result::SUCCESS
    }
    unsafe extern "system" fn idle(_: vk::Queue) -> vk::Result {
        driver(|d| {
            d.drains += 1;
            if d.refuse {
                return vk::Result::ERROR_OUT_OF_HOST_MEMORY;
            }
            d.finished = u64::MAX;
            vk::Result::SUCCESS
        })
    }
    fn answer(count: u32, fence: vk::Fence, own: Option<u64>) -> vk::Result {
        driver(|d| {
            d.calls.push((count as usize, !fence.is_null(), own));
            if d.refuse {
                vk::Result::ERROR_OUT_OF_HOST_MEMORY
            } else {
                vk::Result::SUCCESS
            }
        })
    }
    unsafe extern "system" fn lower(
        _: vk::Queue,
        count: u32,
        batches: *const vk::SubmitInfo<'_>,
        fence: vk::Fence,
    ) -> vk::Result {
        // SAFETY: the caller passes readable arrays, and our batch is the
        // only one here with a semaphore.
        let own = unsafe {
            let last = &*batches.add(count as usize - 1);
            (last.signal_semaphore_count == 1).then(|| {
                assert_eq!((*last.p_signal_semaphores).as_raw(), 99);
                let next = last.p_next.cast::<vk::TimelineSemaphoreSubmitInfo<'_>>();
                *(*next).p_signal_semaphore_values
            })
        };
        answer(count, fence, own)
    }
    unsafe extern "system" fn lower2(
        _: vk::Queue,
        count: u32,
        batches: *const vk::SubmitInfo2<'_>,
        fence: vk::Fence,
    ) -> vk::Result {
        // SAFETY: as above.
        let own = unsafe {
            let last = &*batches.add(count as usize - 1);
            (last.signal_semaphore_info_count == 1).then(|| (*last.p_signal_semaphore_infos).value)
        };
        answer(count, fence, own)
    }

    fn feed() -> Feed {
        // SAFETY: the functions above accept any handle.
        unsafe { Feed::new(vk::Device::null(), create, destroy, counter) }
    }
    fn queue(raw: u64) -> vk::Queue {
        vk::Queue::from_raw(raw)
    }
    /// Submit batches with (or without) work to queue 1.
    fn send(feed: &Feed, at: u64, batches: usize, works: bool, old: bool) {
        assert_eq!(try_send(feed, at, batches, works, old), vk::Result::SUCCESS);
    }
    fn try_send(feed: &Feed, at: u64, batches: usize, works: bool, old: bool) -> vk::Result {
        let (at, fence) = (Time::from_ns(at), vk::Fence::from_raw(5));
        let count = u32::from(works);
        // SAFETY: the functions above read no command buffer.
        unsafe {
            if old {
                let batch = vk::SubmitInfo {
                    command_buffer_count: count,
                    ..Default::default()
                };
                feed.submit(lower, at, queue(1), &vec![batch; batches], fence)
            } else {
                let batch = vk::SubmitInfo2 {
                    command_buffer_info_count: count,
                    ..Default::default()
                };
                feed.submit2(lower2, at, queue(1), &vec![batch; batches], fence)
            }
        }
    }

    #[test]
    fn a_wait_between_the_only_submit_and_present_can_hide_a_drained_queue() {
        for old in [false, true] {
            let feed = feed();
            driver(|d| *d = Driver::default());
            feed.follow(queue(1), true);
            for (i, held, finished, failure, dry) in [
                (1, true, 0, false, false),
                (2, true, 2, false, true),
                (3, false, 3, false, false),
                (4, true, 4, true, false),
            ] {
                send(&feed, i * 10, 1, true, old);
                driver(|d| {
                    d.finished = finished;
                    d.fail_counter = failure;
                });
                let at = Time::from_ns(i * 10 + 5);
                let observed = feed.at_present(queue(1), at, |_| held).unwrap();
                assert_eq!(observed.first, Time::from_ns(i * 10));
                assert_eq!(observed.dry, dry.then_some(at));
                assert_eq!(feed.take(queue(1)), None);
            }
            driver(|d| d.fail_counter = false);
            // SAFETY: all four timeline signals completed.
            unsafe { feed.retire(idle) };
        }
    }

    #[test]
    fn it_tells_when_work_came_and_when_the_gpu_had_run_dry() {
        for old in [false, true] {
            let feed = feed();
            driver(|d| *d = Driver::default());
            // Nobody follows the queue yet.
            send(&feed, 1, 1, true, old);
            assert_eq!(feed.take(queue(1)), None);
            feed.follow(queue(1), true);
            send(&feed, 5, 1, false, old);
            assert_eq!(feed.take(queue(1)), None);
            assert_eq!(driver(|d| d.calls.clone()), [(1, true, None); 2]);

            send(&feed, 10, 2, true, old);
            send(&feed, 20, 1, true, old);
            driver(|d| d.finished = 2);
            send(&feed, 30, 1, true, old);
            send(&feed, 40, 1, true, old);
            let (first, dry) = (Time::from_ns(10), Some(Time::from_ns(30)));
            assert_eq!(feed.take(queue(1)), Some(Work { first, dry }));
            let calls = driver(|d| d.calls.split_off(2));
            let own = |n, value| (n, true, Some(value));
            assert_eq!(calls, [own(3, 1), own(2, 2), own(2, 3), own(2, 4)]);

            // All finished long ago, but the first submission says that.
            driver(|d| d.finished = 4);
            send(&feed, 50, 1, true, old);
            let first = Time::from_ns(50);
            assert_eq!(feed.take(queue(1)), Some(Work { first, dry: None }));
            assert_eq!(feed.take(queue(1)), None);
            assert_eq!(feed.take(queue(2)), None);

            feed.pause();
            send(&feed, 60, 1, true, old);
            assert_eq!(driver(|d| d.calls.pop()), Some((1, true, None)));
            // The submission at 50 was the fifth and last tracked one.
            driver(|d| d.finished = 5);
            // SAFETY: nothing uses the timeline.
            unsafe { feed.retire(idle) };
            assert_eq!(driver(|d| d.live), 0);
            assert_eq!(driver(|d| d.drains), 0);
        }
    }

    #[test]
    fn a_private_signal_can_outlive_the_games_fence() {
        for (fail_counter, refuse) in [(false, true), (true, false), (true, true)] {
            let feed = feed();
            driver(|d| *d = Driver::default());
            feed.follow(queue(1), true);
            send(&feed, 1, INLINE + 1, true, false);
            driver(|d| {
                d.fail_counter = fail_counter;
                d.refuse = refuse;
            });
            // SAFETY: the mock queue has no other users.
            unsafe { feed.retire(idle) };
            assert_eq!(driver(|d| d.drains), 1);
            assert_eq!(driver(|d| d.live), i32::from(refuse));
        }
    }

    #[test]
    fn many_batches_take_two_calls_and_a_failure_ends_it() {
        for old in [false, true] {
            let feed = feed();
            driver(|d| *d = Driver::default());
            feed.follow(queue(1), true);
            send(&feed, 10, INLINE, true, old);
            send(&feed, 20, INLINE + 1, true, old);
            let calls = driver(|d| std::mem::take(&mut d.calls));
            let expected = [
                (INLINE + 1, true, Some(1)),
                (INLINE + 1, true, None),
                (1, false, Some(2)),
            ];
            assert_eq!(calls, expected);

            driver(|d| d.refuse = true);
            let result = try_send(&feed, 30, 1, true, old);
            assert_eq!(result, vk::Result::ERROR_OUT_OF_HOST_MEMORY);
            assert_eq!(feed.take(queue(1)), None);
            // The next present follows it again, with the value that no
            // submission signaled.
            driver(|d| d.refuse = false);
            feed.follow(queue(1), true);
            send(&feed, 40, 1, true, old);
            assert_eq!(driver(|d| d.calls.pop()), Some((2, true, Some(3))));
        }
    }

    #[test]
    fn it_follows_two_queues_and_leaves_a_third_alone() {
        let feed = feed();
        for raw in 1..=3 {
            feed.follow(queue(raw), true);
            feed.follow(queue(raw), true);
        }
        assert!(feed.line(queue(1)).is_some() && feed.line(queue(2)).is_some());
        assert!(feed.line(queue(3)).is_none());
    }
}
