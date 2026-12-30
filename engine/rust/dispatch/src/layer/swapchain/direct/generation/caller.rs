// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Borrowed only during vkQueuePresentKHR. No caller queue or binary wait
//! array is retained by the presentation worker.
use super::{super::first::Written, vk, First};
use crate::transport::{retry_allocation, with_waits};
use std::slice;

pub(in crate::layer::swapchain::direct) struct Caller<'a> {
    pub queue: vk::Queue,
    pub waits: &'a [vk::Semaphore],
    pub reuse: (vk::Semaphore, u64),
    pub set: usize,
    pub accepted: Option<(vk::Semaphore, u64)>,
    /// Where the first output can be drawn into its screen image.
    pub screen: Option<&'a First>,
    pub trace: bool,
    pub time_first: bool,
    /// Time whole-batch readiness or the end of work for rate selection.
    pub time_last: bool,
    /// Only filled after the backend accepted a first output drawn there.
    pub drawn: Option<Written>,
}

impl Caller<'_> {
    // Include the previous provider release and the release covering the
    // previous use of this set, even if the presenting caller changed.
    pub(super) unsafe fn source(
        &mut self,
        lower: vk::PFN_vkQueueSubmit,
        command: vk::CommandBuffer,
        fence: vk::Fence,
        timeline: vk::Semaphore,
        previous: u64,
        signal: u64,
    ) -> vk::Result {
        let own = [(timeline, previous), self.reuse].map(|p| Some(p).filter(|p| p.1 != 0));
        let status = with_waits(self.waits, own, |request, values| {
            let mut times = vk::TimelineSemaphoreSubmitInfo::default()
                .wait_semaphore_values(values)
                .signal_semaphore_values(slice::from_ref(&signal));
            let submit = request
                .push_next(&mut times)
                .command_buffers(slice::from_ref(&command))
                .signal_semaphores(slice::from_ref(&timeline));
            // SAFETY: the caller owns this validated graphics queue. Both reuse
            // values have already been submitted. All wait arrays remain live.
            retry_allocation(|| unsafe { lower(self.queue, 1, &submit, fence) })
        });
        if status == vk::Result::SUCCESS {
            self.accepted = Some((timeline, signal));
        }
        status
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ash::vk::Handle;
    use std::cell::RefCell;

    type Observed = (u64, Vec<u64>, Vec<u64>);
    thread_local! {
        static OBSERVED: RefCell<Vec<Observed>> = const { RefCell::new(Vec::new()) };
    }

    unsafe extern "system" fn submit(
        queue: vk::Queue,
        count: u32,
        request: *const vk::SubmitInfo<'_>,
        _: vk::Fence,
    ) -> vk::Result {
        if count != 1 {
            return vk::Result::ERROR_UNKNOWN;
        }
        // SAFETY: source() keeps the submit and matched arrays live.
        unsafe {
            let request = &*request;
            let times = &*request.p_next.cast::<vk::TimelineSemaphoreSubmitInfo<'_>>();
            let n = request.wait_semaphore_count as usize;
            if times.wait_semaphore_value_count as usize != n
                || request.command_buffer_count != 1
                || request.signal_semaphore_count != 1
                || times.signal_semaphore_value_count != 1
                || (*request.p_signal_semaphores).as_raw() != 8
                || !slice::from_raw_parts(request.p_wait_dst_stage_mask, n)
                    .iter()
                    .all(|&s| s == vk::PipelineStageFlags::ALL_COMMANDS)
            {
                return vk::Result::ERROR_UNKNOWN;
            }
            let waits = slice::from_raw_parts(request.p_wait_semaphores, n)
                .iter()
                .map(|h| h.as_raw())
                .collect();
            let values = slice::from_raw_parts(times.p_wait_semaphore_values, n).to_vec();
            OBSERVED.with_borrow_mut(|v| v.push((queue.as_raw(), waits, values)));
        }
        if queue.as_raw() == 3 {
            vk::Result::ERROR_OUT_OF_DEVICE_MEMORY
        } else {
            vk::Result::SUCCESS
        }
    }

    #[test]
    fn source_consumes_binaries_once_on_this_caller_and_waits_for_both_releases() {
        let sem = vk::Semaphore::from_raw;
        for (queue, waits, previous, reuse) in [
            (1, vec![sem(10)], 0, 0),
            (2, vec![sem(11), sem(12), sem(13)], 2, 1),
            (1, vec![sem(14)], 4, 2),
            (3, vec![sem(15)], 6, 3),
        ] {
            let mut caller = Caller {
                queue: vk::Queue::from_raw(queue),
                waits: &waits,
                reuse: (sem(9), reuse),
                set: 0,
                accepted: None,
                screen: None,
                trace: false,
                time_first: false,
                time_last: false,
                drawn: None,
            };
            // SAFETY: simulated dispatch with opaque handles.
            let status = unsafe {
                caller.source(
                    submit,
                    vk::CommandBuffer::from_raw(5),
                    vk::Fence::from_raw(6),
                    sem(8),
                    previous,
                    previous + 1,
                )
            };
            if queue == 3 {
                assert_eq!(status, vk::Result::ERROR_OUT_OF_DEVICE_MEMORY);
                assert_eq!(caller.accepted, None);
            } else {
                assert_eq!(status, vk::Result::SUCCESS);
                assert_eq!(caller.accepted, Some((sem(8), previous + 1)));
            }
        }
        assert_eq!(
            OBSERVED.take(),
            [
                (1, vec![10], vec![0]),
                (2, vec![11, 12, 13, 8, 9], vec![0, 0, 0, 2, 1]),
                (1, vec![14, 8, 9], vec![0, 4, 2]),
                (3, vec![15, 8, 9], vec![0, 6, 3]),
                (3, vec![15, 8, 9], vec![0, 6, 3]),
            ]
        );
    }
}
