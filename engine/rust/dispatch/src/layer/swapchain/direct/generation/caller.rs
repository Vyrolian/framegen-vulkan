// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Borrowed only during vkQueuePresentKHR. No caller queue or binary wait
//! array is retained by the presentation worker.
use super::{super::first::Written, vk, First};
use crate::transport::retry_allocation;

pub(in crate::layer::swapchain::direct) struct Caller<'a> {
    pub queue: vk::Queue,
    pub waits: &'a [vk::Semaphore],
    pub reuse: (vk::Semaphore, u64),
    pub set: usize,
    pub accepted: Option<(vk::Semaphore, u64)>,
    /// Where the first output can be drawn into its screen image.
    pub screen: Option<&'a First>,
    pub trace: bool,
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
        const ALL: vk::PipelineStageFlags = vk::PipelineStageFlags::ALL_COMMANDS;
        let extra = [(timeline, previous), self.reuse];
        let n = self.waits.len() + extra.iter().filter(|(_, value)| *value != 0).count();
        if n > u32::MAX as usize {
            return vk::Result::ERROR_OUT_OF_HOST_MEMORY;
        }
        let mut semaphores = [vk::Semaphore::null(); 4];
        let mut values = [0u64; 4];
        let mut spill = (Vec::new(), Vec::new(), Vec::new());
        let (semaphores, values, stages) = if n <= 4 {
            (&mut semaphores[..n], &mut values[..n], &[ALL; 4][..n])
        } else {
            if spill.0.try_reserve_exact(n).is_err()
                || spill.1.try_reserve_exact(n).is_err()
                || spill.2.try_reserve_exact(n).is_err()
            {
                return vk::Result::ERROR_OUT_OF_HOST_MEMORY;
            }
            spill.0.resize(n, vk::Semaphore::null());
            spill.1.resize(n, 0u64);
            spill.2.resize(n, ALL);
            (
                spill.0.as_mut_slice(),
                spill.1.as_mut_slice(),
                spill.2.as_slice(),
            )
        };
        semaphores[..self.waits.len()].copy_from_slice(self.waits);
        for (i, (handle, value)) in extra.into_iter().filter(|(_, v)| *v != 0).enumerate() {
            semaphores[self.waits.len() + i] = handle;
            values[self.waits.len() + i] = value;
        }
        let signals = [timeline];
        let commands = [command];
        let mut times = vk::TimelineSemaphoreSubmitInfo::default()
            .wait_semaphore_values(values)
            .signal_semaphore_values(std::slice::from_ref(&signal));
        let submit = vk::SubmitInfo::default()
            .push_next(&mut times)
            .wait_semaphores(semaphores)
            .wait_dst_stage_mask(stages)
            .command_buffers(&commands)
            .signal_semaphores(&signals);
        // SAFETY: the caller owns this validated graphics queue. Both reuse
        // values have already been submitted. All wait arrays remain live.
        let status = retry_allocation(|| unsafe { lower(self.queue, 1, &submit, fence) });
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
    use std::{cell::RefCell, slice};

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
