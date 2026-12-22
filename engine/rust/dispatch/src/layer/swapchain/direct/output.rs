// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! One owned lower presentation at a time. Only the swapchain owner receives
//! replies and updates its acquired image and maintenance fence records.
use super::{Interrupt, Result, FAILED};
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
}

pub(super) enum Reply {
    Called(Status),
    Cancelled,
}

impl Reply {
    pub fn enqueued(&self) -> bool {
        matches!(
            self,
            Self::Called(
                Status::SUCCESS
                    | Status::SUBOPTIMAL_KHR
                    | Status::ERROR_OUT_OF_DATE_KHR
                    | Status::ERROR_SURFACE_LOST_KHR
                    | Status::ERROR_FULL_SCREEN_EXCLUSIVE_MODE_LOST_EXT
            )
        )
    }

    pub fn status(self) -> Status {
        match self {
            Self::Called(status) => status,
            Self::Cancelled => Status::ERROR_OUT_OF_DATE_KHR,
        }
    }
}

impl Request {
    pub fn run(self, present: impl FnOnce(&vk::PresentInfoKHR<'_>) -> Status) -> Reply {
        if self.interrupt == Some(Interrupt::Cancelled) {
            return Reply::Cancelled;
        }
        let mut fence =
            vk::SwapchainPresentFenceInfoEXT::default().fences(slice::from_ref(&self.fence));
        let info = vk::PresentInfoKHR::default()
            .push_next(&mut fence)
            .swapchains(slice::from_ref(&self.handle))
            .image_indices(slice::from_ref(&self.index))
            .wait_semaphores(slice::from_ref(&self.copied));
        let actual = present(&info);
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

pub(super) struct Worker {
    requests: Option<SyncSender<Request>>,
    replies: Receiver<Reply>,
    thread: Option<JoinHandle<()>>,
    pending: bool,
}

impl Worker {
    pub fn start(mut present: impl FnMut(Request) -> Reply + Send + 'static) -> Result<Self> {
        let (requests, jobs) = sync_channel(1);
        let (done, replies) = sync_channel(1);
        let thread = Builder::new()
            .name("fgvk-present".into())
            .spawn(move || {
                while let Ok(job) = jobs.recv() {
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
            pending: false,
        })
    }

    pub fn pending(&self) -> bool {
        self.pending
    }

    pub fn submit(&mut self, request: Request) -> Result<()> {
        if self.pending {
            return Err(FAILED);
        }
        self.requests
            .as_ref()
            .ok_or(FAILED)?
            .send(request)
            .map_err(|_| FAILED)?;
        self.pending = true;
        Ok(())
    }

    // A disconnected worker leaves the request outstanding. Its lower call
    // may have consumed the image, so retirement must fail closed.
    pub fn receive(&mut self, block: bool) -> Result<Option<Reply>> {
        if !self.pending {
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
        self.pending = false;
        Ok(Some(reply))
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        // Only one reply can be outstanding, so the worker never needs the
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

    fn request(index: u32) -> Request {
        Request {
            handle: vk::SwapchainKHR::from_raw(7),
            index,
            copied: vk::Semaphore::from_raw(8),
            fence: vk::Fence::from_raw(9),
            interrupt: None,
        }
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
