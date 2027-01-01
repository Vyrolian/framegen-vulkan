// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2027 Vyrolian
//! A virtual swapchain image backed by one allocation on two logical
//! devices. The game signals `ready`, generation signals `generated`, and the
//! last read of the source signals `returned`. Reacquire consumes only the
//! latter. None of the application's semaphores cross the device boundary.
use super::{retry_allocation, with_waits, Private};
use crate::{handles::Handles, present};
use ash::vk::{self, Result as Status};
use std::{
    slice,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc,
    },
};

pub(crate) struct Side {
    pub image: vk::Image,
    pub release: vk::CommandBuffer,
    pub acquire: vk::CommandBuffer,
    pub ready: vk::Semaphore,
    pub generated: vk::Semaphore,
    pub returned: vk::Semaphore,
}

pub(crate) struct Source {
    pub copy_release: vk::CommandBuffer,
    pub game: Side,
    pub output: Side,
    pub timeline: vk::Semaphore,
    pub last: AtomicU64,
    pub returning: AtomicBool,
}

pub(crate) struct Crossing {
    pub game: ash::Device,
    pub private: Arc<Private>,
    pub handles: Handles,
    pub sources: Vec<Source>,
}

const ALL: vk::PipelineStageFlags = vk::PipelineStageFlags::ALL_COMMANDS;
impl Source {
    fn take_return(&self) -> bool {
        self.returning.swap(false, Ordering::AcqRel)
    }

    /// Only the actual job retirement uses this. Releasing a never-presented
    /// acquisition must not consume a second external semaphore.
    pub(super) fn return_to_game(
        &self,
        lane: crate::images::Lane,
    ) -> (vk::CommandBuffer, vk::Semaphore) {
        self.returning.store(true, Ordering::Release);
        let cmd = if matches!(lane, crate::images::Lane::Copy) {
            self.copy_release
        } else {
            self.output.release
        };
        (cmd, self.output.returned)
    }
}

impl Crossing {
    pub(super) unsafe fn acquire(
        &self,
        index: usize,
        semaphore: vk::Semaphore,
        fence: vk::Fence,
    ) -> Status {
        let s = &self.sources[index];
        let back = s.take_return();
        let mut info = vk::SubmitInfo::default();
        if back {
            info = info
                .wait_semaphores(slice::from_ref(&s.game.returned))
                .wait_dst_stage_mask(&[ALL])
                .command_buffers(slice::from_ref(&s.game.acquire));
        }
        if semaphore != vk::Semaphore::null() {
            info = info.signal_semaphores(slice::from_ref(&semaphore));
        }
        // SAFETY: the ring gives us exclusive access and the matching external
        // signal has been submitted before this index was returned.
        retry_allocation(|| unsafe {
            self.private
                .submit_acquire(self.game.fp_v1_0().queue_submit, &info, fence)
        })
    }

    /// The caller holds this game's queue. The acquire barrier runs on the
    /// same private queue as generation, even for bypass and history frames.
    pub(crate) fn begin(
        &self,
        call: &present::Managed<'_>,
        output: &Private,
        submit: vk::PFN_vkQueueSubmit,
    ) -> Result<(), Status> {
        let s = &self.sources[call.image as usize];
        self.game_submit(s, call.queue, call.waits, true, vk::Fence::null())?;
        call.consume_waits();
        let info = vk::SubmitInfo::default()
            .wait_semaphores(slice::from_ref(&s.output.ready))
            .wait_dst_stage_mask(&[ALL])
            .command_buffers(slice::from_ref(&s.output.acquire));
        // SAFETY: both commands refer to the same allocation. This device
        // permanently imported the game's external binary.
        retry_allocation(|| unsafe { output.submit_acquire(submit, &info, vk::Fence::null()) })
            .result()
    }

    /// Preserve ordering with the next game submission, without making the
    /// game wait for the real display copy or the presentation deadline.
    pub(crate) fn finish(
        &self,
        call: present::Managed<'_>,
        output: &Private,
        submit: vk::PFN_vkQueueSubmit,
        fence: vk::Fence,
    ) -> Result<(), Status> {
        let s = &self.sources[call.image as usize];
        let info =
            vk::SubmitInfo::default().signal_semaphores(slice::from_ref(&s.output.generated));
        // SAFETY: follows all generation work on the same queue.
        retry_allocation(|| unsafe { output.submit_acquire(submit, &info, vk::Fence::null()) })
            .result()?;
        self.game_submit(
            s,
            call.queue,
            slice::from_ref(&s.game.generated),
            false,
            fence,
        )?;
        call.hand_off();
        Ok(())
    }

    fn game_submit(
        &self,
        s: &Source,
        queue: vk::Queue,
        waits: &[vk::Semaphore],
        release: bool,
        fence: vk::Fence,
    ) -> Result<(), Status> {
        let last = s.last.load(Ordering::Acquire);
        let prior = (last != 0).then_some((s.timeline, last));
        let signals = [s.timeline, s.game.ready];
        let values = [last + 1, 0];
        let count = 1 + usize::from(release);
        with_waits(waits, [prior, None], |request, points| {
            let mut times = vk::TimelineSemaphoreSubmitInfo::default()
                .wait_semaphore_values(points)
                .signal_semaphore_values(&values[..count]);
            let mut info = request
                .push_next(&mut times)
                .signal_semaphores(&signals[..count]);
            if release {
                info = info.command_buffers(slice::from_ref(&s.game.release));
            }
            // SAFETY: the application queue is borrowed for this call. The
            // prior point orders reuse even if the calling queue changed.
            retry_allocation(|| unsafe {
                (self.game.fp_v1_0().queue_submit)(queue, 1, &info, fence)
            })
        })
        .result()?;
        s.last.store(last + 1, Ordering::Release);
        Ok(())
    }

    /// The worker has joined. Include a release whose matching generation
    /// failed, and any unpresented acquisition on the game's private queue.
    pub(crate) fn drain(&self) -> Result<(), Status> {
        // SAFETY: the device and queue outlive this pool.
        unsafe {
            self.private
                .private_idle(self.game.fp_v1_0().queue_wait_idle)
        }
        .result()?;
        for s in &self.sources {
            let last = s.last.load(Ordering::Acquire);
            if last == 0 {
                continue;
            }
            let info = vk::SemaphoreWaitInfo::default()
                .semaphores(slice::from_ref(&s.timeline))
                .values(slice::from_ref(&last));
            // SAFETY: only successfully submitted values are recorded.
            unsafe {
                self.game.wait_semaphores(&info, 2_000_000_000)?;
            }
        }
        Ok(())
    }

    pub(crate) unsafe fn free(self) {
        // SAFETY: no submission on construction failure, or both devices drained.
        unsafe { self.handles.free(&self.game) }
    }
}

#[test]
fn return_uses_the_last_readers_family_and_only_one_acquire_waits() {
    use crate::images::Lane;
    use vk::Handle;
    let side = || Side {
        image: vk::Image::null(),
        release: vk::CommandBuffer::from_raw(1),
        acquire: vk::CommandBuffer::null(),
        ready: vk::Semaphore::null(),
        generated: vk::Semaphore::null(),
        returned: vk::Semaphore::from_raw(3),
    };
    let s = Source {
        game: side(),
        output: side(),
        copy_release: vk::CommandBuffer::from_raw(2),
        timeline: vk::Semaphore::null(),
        last: Default::default(),
        returning: Default::default(),
    };
    assert!(!s.take_return());
    for (lane, command) in [(Lane::Copy, 2), (Lane::Private, 1)] {
        let (cmd, signal) = s.return_to_game(lane);
        assert_eq!(cmd.as_raw(), command);
        assert_eq!(signal.as_raw(), 3);
        assert!(s.take_return());
        // The game can release without presenting and reacquire this image.
        assert!(!s.take_return());
    }
}
