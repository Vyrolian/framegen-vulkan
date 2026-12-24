// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! What direct output needs from a window, on Wayland and on X11.
use super::{wayland, x11, Result};
use ash::vk::{self, Result as Status};
use std::{
    os::fd::OwnedFd,
    sync::{Arc, Condvar, Mutex, PoisonError},
    time::{Duration, Instant},
};

/// The newest present ID that the desktop has shown or replaced.
#[derive(Default)]
pub(super) struct Settled {
    latest: Mutex<u64>,
    changed: Condvar,
}

/// The present ID to report once the desktop is done with an image.
pub(super) type Feedback = (Arc<Settled>, u64);

impl Settled {
    pub fn reach(&self, id: u64) {
        let mut latest = self.latest.lock().unwrap_or_else(PoisonError::into_inner);
        *latest = id.max(*latest);
        self.changed.notify_all();
    }

    pub fn wait(&self, id: u64, timeout: Duration, alive: impl Fn() -> bool) -> Status {
        // Notice a lost connection between two notifications.
        const SLICE: Duration = Duration::from_millis(50);
        let started = Instant::now();
        let mut latest = self.latest.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            if *latest >= id {
                return Status::SUCCESS;
            }
            if !alive() {
                return Status::ERROR_OUT_OF_DATE_KHR;
            }
            let left = timeout.saturating_sub(started.elapsed());
            if left.is_zero() {
                return Status::TIMEOUT;
            }
            latest = self
                .changed
                .wait_timeout(latest, left.min(SLICE))
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }
}

/// The memory plane of an exported image.
pub(super) struct Plane {
    pub file: OwnedFd,
    pub offset: u32,
    pub pitch: u32,
    pub extent: vk::Extent2D,
    pub format: vk::Format,
    pub modifier: u64,
}

/// The application's window, with what presents on it.
pub(super) enum Wire {
    Wayland(Box<wayland::Wire>),
    X11(x11::Wire),
}

/// A kernel timeline that the desktop also knows.
pub(super) enum Timeline {
    Wayland(wayland::Timeline),
    X11(x11::Object),
}

/// An exported image that the desktop can show.
pub(super) enum Buffer {
    Wayland(wayland::Buffer),
    X11(x11::Object),
}

/// How an image follows the one before it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(in crate::layer) enum Show {
    /// Asynchronous page flips, as for VK_PRESENT_MODE_IMMEDIATE_KHR.
    Tearing,
    /// At a refresh, in place of any image that still waits.
    Newest,
    /// At a refresh of its own, not before this time of CLOCK_MONOTONIC.
    /// Zero is no time.
    Ordered(u64),
}

/// One attached image with its two synchronization points.
pub(super) struct Commit<'a> {
    pub buffer: &'a Buffer,
    pub ready: &'a Timeline,
    pub release: &'a Timeline,
    pub point: u64,
    pub show: Show,
    pub feedback: Option<Feedback>,
}

impl Wire {
    pub fn supports(&self, format: vk::Format, modifier: u64) -> bool {
        match self {
            Self::Wayland(wire) => wire.supports(format, modifier),
            Self::X11(wire) => wire.supports(format, modifier),
        }
    }

    /// The window still has the size of the swapchain. A Wayland surface
    /// takes its size from the image.
    pub fn fits(&self, extent: vk::Extent2D) -> bool {
        match self {
            Self::Wayland(_) => true,
            Self::X11(wire) => wire.fits(extent),
        }
    }

    pub fn alive(&self) -> bool {
        match self {
            Self::Wayland(wire) => wire.alive(),
            Self::X11(wire) => wire.alive(),
        }
    }

    /// The last ordered image has not been shown, and the desktop would drop
    /// it for the next one.
    pub fn queued(&self) -> bool {
        match self {
            Self::Wayland(wire) => wire.queued(),
            Self::X11(wire) => wire.queued(),
        }
    }

    /// The desktop holds an ordered image until its time.
    pub fn timed(&self) -> bool {
        match self {
            Self::Wayland(wire) => wire.timed(),
            Self::X11(_) => false,
        }
    }

    pub fn activate(&self) {
        if let Self::Wayland(wire) = self {
            wire.activate();
        }
    }

    pub fn deactivate(&self) {
        match self {
            Self::Wayland(wire) => wire.deactivate(),
            Self::X11(wire) => wire.deactivate(),
        }
    }

    pub fn timeline(&self, file: OwnedFd) -> Result<Timeline> {
        Ok(match self {
            Self::Wayland(wire) => Timeline::Wayland(wire.timeline(&file)),
            Self::X11(wire) => Timeline::X11(wire.timeline(file)?),
        })
    }

    /// The desktop can refuse the image.
    pub fn buffer(&self, plane: Plane) -> Result<Buffer> {
        Ok(match self {
            Self::Wayland(wire) => Buffer::Wayland(wire.buffer(plane)?),
            Self::X11(wire) => Buffer::X11(wire.buffer(plane)?),
        })
    }

    pub fn commit(&self, commit: Commit<'_>) -> bool {
        let Commit {
            point,
            show,
            feedback,
            ..
        } = commit;
        match (self, commit.buffer, commit.ready, commit.release) {
            (
                Self::Wayland(wire),
                Buffer::Wayland(buffer),
                Timeline::Wayland(ready),
                Timeline::Wayland(release),
            ) => wire.commit(buffer, [ready, release], point, show, feedback),
            (
                Self::X11(wire),
                Buffer::X11(buffer),
                Timeline::X11(ready),
                Timeline::X11(release),
            ) => wire.commit(buffer, [ready, release], point, show, feedback),
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wait_ends_at_a_newer_present_a_lost_connection_or_its_timeout() {
        let settled = Settled::default();
        let poll = |id, alive: bool| settled.wait(id, Duration::ZERO, || alive);
        assert_eq!(poll(3, true), Status::TIMEOUT);
        assert_eq!(poll(3, false), Status::ERROR_OUT_OF_DATE_KHR);
        settled.reach(5);
        settled.reach(4);
        assert_eq!(poll(3, false), Status::SUCCESS);
        assert_eq!(poll(5, true), Status::SUCCESS);
        assert_eq!(poll(6, true), Status::TIMEOUT);
    }
}
