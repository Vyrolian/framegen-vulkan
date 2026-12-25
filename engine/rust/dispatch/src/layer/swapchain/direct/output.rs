// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! One owned lower presentation at a time. Only the swapchain owner receives
//! replies and updates its acquired image and maintenance fence records.
mod exit;
pub(super) mod id;
mod wake;
use super::{Interrupt, Result, FAILED};
use crate::transport::{allocation_error, retry_allocation};
use ash::vk::{self, Result as Status};
use std::{
    io::Write,
    slice,
    sync::mpsc::{sync_channel, Receiver, SyncSender, TryRecvError},
    thread::{Builder, JoinHandle},
};

pub(super) struct Request {
    pub handle: vk::SwapchainKHR,
    pub index: u32,
    pub copied: vk::Semaphore,
    pub fence: vk::Fence,
    pub interrupt: Option<Interrupt>,
    pub metadata: id::Metadata,
}

pub(super) enum Reply {
    Called(Status),
    Cancelled,
    Rejected { error: Status, drain: Status },
}

pub(super) const TIMING_QUEUE_FULL: Status = Status::from_raw(-1_000_208_000);

impl Reply {
    pub fn enqueued(&self) -> bool {
        matches!(
            self,
            Self::Called(
                Status::SUCCESS
                    | Status::SUBOPTIMAL_KHR
                    | Status::ERROR_OUT_OF_DATE_KHR
                    | Status::ERROR_SURFACE_LOST_KHR
                    | TIMING_QUEUE_FULL
                    | Status::ERROR_FULL_SCREEN_EXCLUSIVE_MODE_LOST_EXT
            )
        )
    }

    pub fn status(self) -> Status {
        match self {
            Self::Called(status) => status,
            Self::Cancelled => Status::ERROR_OUT_OF_DATE_KHR,
            Self::Rejected { error, .. } => error,
        }
    }
}

impl Request {
    pub fn deferred(
        self,
        mut present: impl FnMut(&vk::PresentInfoKHR<'_>) -> Status,
        drain: impl FnOnce(Status, vk::Semaphore, vk::Fence) -> Status,
    ) -> Reply {
        let (copied, fence, fault) = (self.copied, self.fence, self.interrupt);
        let mut attempt = 0;
        let reply = self.run(|info| {
            retry_allocation(|| {
                attempt += 1;
                match (fault, attempt) {
                    (Some(Interrupt::Retry | Interrupt::Drain), 1) => {
                        Status::ERROR_OUT_OF_HOST_MEMORY
                    }
                    (Some(Interrupt::Drain), 2) => Status::ERROR_OUT_OF_DEVICE_MEMORY,
                    _ => present(info),
                }
            })
        });
        if attempt == 2 {
            let _ = writeln!(
                std::io::stderr(),
                "framegen-vulkan: retried lower presentation"
            );
        }
        match reply {
            Reply::Called(error) if allocation_error(error) => Reply::Rejected {
                error,
                drain: drain(error, copied, fence),
            },
            other => other,
        }
    }

    pub fn run(self, present: impl FnOnce(&vk::PresentInfoKHR<'_>) -> Status) -> Reply {
        if self.interrupt == Some(Interrupt::Cancelled) {
            return Reply::Cancelled;
        }
        let send = |chain| {
            let mut fence =
                vk::SwapchainPresentFenceInfoEXT::default().fences(slice::from_ref(&self.fence));
            fence.p_next = chain;
            let mut info = vk::PresentInfoKHR::default()
                .swapchains(slice::from_ref(&self.handle))
                .image_indices(slice::from_ref(&self.index))
                .wait_semaphores(slice::from_ref(&self.copied));
            info.p_next = std::ptr::from_ref(&fence).cast();
            present(&info)
        };
        let actual = self.metadata.with_chain(send);
        if !matches!(actual, Status::SUCCESS | Status::SUBOPTIMAL_KHR) {
            return Reply::Called(actual);
        }
        let injected = match self.interrupt {
            Some(Interrupt::Enqueued) => Status::ERROR_OUT_OF_DATE_KHR,
            Some(Interrupt::Suboptimal) => Status::SUBOPTIMAL_KHR,
            _ => return Reply::Called(actual),
        };
        let _ = writeln!(
            std::io::stderr(),
            "framegen-vulkan: before injected feedback lower={actual:?} injected={injected:?}"
        );
        Reply::Called(injected)
    }
}

pub(super) type Worker = Mailbox<Request, Reply>;

/// The process is on its way out: nothing may wait for a lower image any more.
pub(super) fn ending() -> bool {
    exit::EXIT.ending()
}

pub(super) struct Mailbox<T, R> {
    requests: Option<SyncSender<(T, exit::Job)>>,
    replies: Receiver<R>,
    thread: Option<JoinHandle<()>>,
    pending: usize,
    limit: usize,
}

impl<T: Send + 'static, R: Send + 'static> Mailbox<T, R> {
    pub fn start(present: impl FnMut(T) -> R + Send + 'static) -> Result<Self> {
        Self::bounded(1, present)
    }

    pub fn bounded(limit: usize, mut present: impl FnMut(T) -> R + Send + 'static) -> Result<Self> {
        exit::watch();
        let (requests, jobs) = sync_channel::<(T, exit::Job)>(limit);
        let (done, replies) = sync_channel(limit);
        let thread = Builder::new()
            .name("fgvk-present".into())
            .spawn(move || {
                wake::promptly();
                while let Ok((job, _running)) = jobs.recv() {
                    if done.send(present(job)).is_err() {
                        break;
                    }
                }
            })
            .map_err(|_| Status::ERROR_OUT_OF_HOST_MEMORY)?;
        Ok(Self {
            requests: Some(requests),
            replies,
            thread: Some(thread),
            pending: 0,
            limit,
        })
    }

    pub fn pending(&self) -> bool {
        self.pending != 0
    }

    pub fn depth(&self) -> usize {
        self.pending
    }

    pub fn submit(&mut self, request: T) -> Result<()> {
        if self.pending == self.limit {
            return Err(FAILED);
        }
        self.requests
            .as_ref()
            .ok_or(FAILED)?
            .send((request, exit::EXIT.job()))
            .map_err(|_| FAILED)?;
        // It may be waiting for an output time and watch its successors.
        if let Some(worker) = &self.thread {
            worker.thread().unpark();
        }
        self.pending += 1;
        exit::EXIT.submitted();
        Ok(())
    }

    // A disconnected worker leaves the request outstanding. Its lower call
    // may have consumed the image, so retirement must fail closed.
    pub fn receive(&mut self, block: bool) -> Result<Option<R>> {
        if !self.pending() {
            return Ok(None);
        }
        let reply = if block {
            self.replies.recv().map_err(|_| FAILED)?
        } else {
            match self.replies.try_recv() {
                Ok(reply) => reply,
                Err(TryRecvError::Empty) => return Ok(None),
                Err(TryRecvError::Disconnected) => return Err(FAILED),
            }
        };
        self.pending -= 1;
        Ok(Some(reply))
    }
}

impl<T, R> Drop for Mailbox<T, R> {
    fn drop(&mut self) {
        // Each submitted task reserves a reply, so the worker never needs the
        // receiver to run in order to exit after this disconnect.
        drop(self.requests.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ash::vk::Handle;
    use std::{sync::mpsc::channel, thread};

    #[test]
    fn full_render_ring_joins_only_the_oldest_and_preserves_two_newer_batches() {
        let (permit, wait) = channel();
        let mut worker = Mailbox::bounded(3, move |input| {
            wait.recv().unwrap();
            input
        })
        .unwrap();
        for input in 1..=3 {
            worker.submit(input).unwrap();
        }
        assert_eq!(worker.depth(), 3);
        assert_eq!(worker.submit(4), Err(FAILED));
        assert_eq!(worker.receive(false), Ok(None));
        permit.send(()).unwrap();
        assert_eq!(worker.receive(true), Ok(Some(1)));
        assert_eq!(worker.depth(), 2);
        worker.submit(4).unwrap();
        for expected in 2..=4 {
            permit.send(()).unwrap();
            assert_eq!(worker.receive(true), Ok(Some(expected)));
        }
        assert!(!worker.pending());
    }

    fn request(index: u32) -> Request {
        Request {
            handle: vk::SwapchainKHR::from_raw(7),
            index,
            copied: vk::Semaphore::from_raw(8),
            fence: vk::Fence::from_raw(9),
            interrupt: None,
            metadata: Default::default(),
        }
    }

    #[test]
    fn retries_keep_the_same_mode_and_real_id_behind_the_private_fence() {
        let ids = [0xabc0_0001_0002];
        let modes = [vk::PresentModeKHR::MAILBOX];
        let mode = vk::SwapchainPresentModeInfoEXT::default().present_modes(&modes);
        let mut input = vk::PresentIdKHR::default().present_ids(&ids);
        input.p_next = std::ptr::from_ref(&mode).cast();
        let mut job = request(2);
        // SAFETY: both valid nodes and their arrays remain live.
        job.metadata =
            unsafe { id::Metadata::read(std::ptr::from_ref(&input).cast(), &modes, true) }.unwrap();
        let mut attempts = 0;
        let reply = job.deferred(
            |info| {
                attempts += 1;
                // SAFETY: Request builds this chain for the callback's lifetime.
                unsafe {
                    let fence = &*info.p_next.cast::<vk::SwapchainPresentFenceInfoEXT<'_>>();
                    assert_eq!(fence.swapchain_count, 1);
                    assert_eq!((*fence.p_fences).as_raw(), 9);
                    let id = &*fence.p_next.cast::<vk::PresentIdKHR<'_>>();
                    assert_eq!(id.s_type, vk::StructureType::PRESENT_ID_KHR);
                    assert_eq!(id.swapchain_count, 1);
                    assert_ne!(id.p_present_ids, ids.as_ptr());
                    assert_eq!(*id.p_present_ids, ids[0]);
                    let mode = &*id.p_next.cast::<vk::SwapchainPresentModeInfoEXT<'_>>();
                    assert_eq!(
                        mode.s_type,
                        vk::StructureType::SWAPCHAIN_PRESENT_MODE_INFO_EXT
                    );
                    assert_eq!(mode.swapchain_count, 1);
                    assert_ne!(mode.p_present_modes, modes.as_ptr());
                    assert_eq!(*mode.p_present_modes, modes[0]);
                    assert!(mode.p_next.is_null());
                }
                if attempts == 1 {
                    Status::ERROR_OUT_OF_DEVICE_MEMORY
                } else {
                    Status::SUCCESS
                }
            },
            |_, _, _| panic!("successful retry needs no drain"),
        );
        assert_eq!(attempts, 2);
        assert!(reply.enqueued());
    }

    #[test]
    fn poll_does_not_wait_or_allow_a_second_request() {
        let caller = thread::current().id();
        let (resume, blocked) = channel();
        let mut worker = Worker::start(move |job| {
            assert_ne!(thread::current().id(), caller);
            blocked.recv().unwrap();
            job.run(|info| {
                // SAFETY: run builds one lower entry and one fence node.
                unsafe {
                    assert_eq!((*info.p_swapchains).as_raw(), 7);
                    assert_eq!(*info.p_image_indices, 2);
                    assert_eq!((*info.p_wait_semaphores).as_raw(), 8);
                    let fences = &*info.p_next.cast::<vk::SwapchainPresentFenceInfoEXT<'_>>();
                    assert_eq!((*fences.p_fences).as_raw(), 9);
                }
                Status::SUBOPTIMAL_KHR
            })
        })
        .unwrap();
        worker.submit(request(2)).unwrap();
        assert!(worker.receive(false).unwrap().is_none());
        assert!(worker.submit(request(1)).is_err());
        resume.send(()).unwrap();
        let reply = worker.receive(true).unwrap().unwrap();
        assert!(reply.enqueued());
        assert_eq!(reply.status(), Status::SUBOPTIMAL_KHR);
        assert!(worker.receive(true).unwrap().is_none());
    }

    #[test]
    fn out_of_date_requires_a_fence_only_after_the_call() {
        let mut worker = Worker::start(|request| match request.index {
            0 => Reply::Cancelled,
            1 => Reply::Called(Status::ERROR_OUT_OF_DATE_KHR),
            _ => Reply::Called(Status::ERROR_OUT_OF_DEVICE_MEMORY),
        })
        .unwrap();
        for index in 0..3 {
            worker.submit(request(index)).unwrap();
            let reply = worker.receive(true).unwrap().unwrap();
            assert_eq!(reply.enqueued(), index == 1);
            if index < 2 {
                assert_eq!(reply.status(), Status::ERROR_OUT_OF_DATE_KHR);
            }
        }
    }

    #[test]
    fn feedback_injection_preserves_driver_errors_and_both_accepted_results() {
        for actual in [
            Status::SUCCESS,
            Status::SUBOPTIMAL_KHR,
            Status::ERROR_DEVICE_LOST,
            Status::ERROR_OUT_OF_DEVICE_MEMORY,
        ] {
            let mut job = request(1);
            job.interrupt = Some(Interrupt::Enqueued);
            let reply = job.run(|_| actual);
            let accepted = matches!(actual, Status::SUCCESS | Status::SUBOPTIMAL_KHR);
            assert_eq!(reply.enqueued(), accepted);
            assert_eq!(
                reply.status(),
                if accepted {
                    Status::ERROR_OUT_OF_DATE_KHR
                } else {
                    actual
                }
            );
        }
    }

    #[test]
    fn retry_only_after_rejection_and_drain_only_two_allocation_errors() {
        for (first, last, expected_calls, expected_drains) in [
            (Status::ERROR_SURFACE_LOST_KHR, Status::SUCCESS, 1, 0),
            (Status::ERROR_OUT_OF_DATE_KHR, Status::SUCCESS, 1, 0),
            (Status::ERROR_OUT_OF_HOST_MEMORY, Status::SUCCESS, 2, 0),
            (
                Status::ERROR_OUT_OF_DEVICE_MEMORY,
                Status::ERROR_OUT_OF_DATE_KHR,
                2,
                0,
            ),
            (
                Status::ERROR_OUT_OF_DEVICE_MEMORY,
                Status::ERROR_OUT_OF_HOST_MEMORY,
                2,
                1,
            ),
        ] {
            let mut calls = 0;
            let mut drains = 0;
            let mut original = None;
            let reply = request(0).deferred(
                |info| {
                    calls += 1;
                    let pointer = std::ptr::from_ref(info).cast::<()>();
                    assert_eq!(*original.get_or_insert(pointer), pointer);
                    if calls == 1 {
                        first
                    } else {
                        last
                    }
                },
                |error, wait, fence| {
                    assert_eq!(error, last);
                    assert_eq!((wait.as_raw(), fence.as_raw()), (8, 9));
                    drains += 1;
                    Status::SUCCESS
                },
            );
            assert_eq!((calls, drains), (expected_calls, expected_drains));
            assert_eq!(reply.enqueued(), expected_drains == 0);
            assert_eq!(reply.status(), if calls == 1 { first } else { last });
        }
    }

    #[test]
    fn lost_reply_never_authorizes_reuse() {
        let mut worker = Worker::start(|_| panic!("injected failure")).unwrap();
        worker.submit(request(0)).unwrap();
        assert!(worker.receive(true).is_err());
        assert!(worker.pending());
        assert!(worker.submit(request(1)).is_err());
    }

    #[test]
    fn teardown_joins_even_with_an_unread_reply() {
        let (done, seen) = channel();
        let mut worker = Worker::start(move |_| {
            done.send(()).unwrap();
            Reply::Cancelled
        })
        .unwrap();
        worker.submit(request(0)).unwrap();
        drop(worker);
        assert!(seen.try_recv().is_ok());
    }
}
