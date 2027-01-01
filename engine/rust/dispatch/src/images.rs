// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Application-visible swapchain images. A free index may still have a GPU
//! dependency. Only the signaling transport can satisfy that dependency.
use ash::vk::{self, Result as Status};
#[cfg(kani)]
use model::{Condvar, Mutex, VecDeque};
#[cfg(not(kani))]
use std::{
    collections::VecDeque,
    sync::{Condvar, Mutex},
};
use std::{
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};

#[cfg(kani)]
mod model;
#[cfg(kani)]
mod proofs;

const MAX: usize = 8;
const INVALID: Status = Status::ERROR_VALIDATION_FAILED_EXT;

pub struct Support {
    pub generation: bool,
    pub deferred: bool,
    pub extent: vk::Extent2D,
    pub format: vk::Format,
    pub lower_count: u32,
    pub surface_max: u32,
    pub view_formats: u32,
    pub blit: bool,
    pub image: bool,
}

impl Support {
    /// Return the first refusal reason used by the renderer diagnostics.
    pub fn count(&self, app: &vk::SwapchainCreateInfoKHR<'_>) -> Result<u32, &'static str> {
        // Present ID2, wait2 and timing postdate the ash headers. Values
        // follow the pinned VkSwapchainCreateFlagBitsKHR declarations.
        let mutable = vk::SwapchainCreateFlagsKHR::MUTABLE_FORMAT;
        let allowed = mutable | vk::SwapchainCreateFlagsKHR::from_raw(0x40 | 0x80 | 0x200);
        if !self.generation {
            return Err("frame-generation-disabled");
        }
        if !self.deferred {
            return Err("no-deferred-present-queue");
        }
        if app.image_extent != self.extent {
            return Err("extent-mismatch");
        }
        if app.image_format != self.format {
            return Err("format-mismatch");
        }
        if app.image_array_layers != 1 {
            return Err("array-layers");
        }
        if app.min_image_count > MAX as u32 {
            return Err("application-min-image-count");
        }
        if self.lower_count < 2 {
            return Err("lower-image-count");
        }
        if app.flags.as_raw() & !allowed.as_raw() != 0
            || (app.flags.contains(mutable) && self.view_formats == 0)
        {
            return Err("create-flags");
        }
        if !self.blit {
            return Err("format-blit");
        }
        if !self.image {
            return Err("image-format");
        }
        let count = app.min_image_count.max(2);
        if self.surface_max != 0 && count > self.surface_max {
            return Err("surface-image-limit");
        }
        Ok(count)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Lane {
    /// The private graphics queue.
    Private,
    /// The caller's queue.
    Call,
    /// The private queue that copies and presents, of either kind.
    Copy,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Stamp {
    pub lane: Lane,
    pub value: u64,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Acquired {
    pub index: u32,
    pub suboptimal: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Free,
    Signaling,
    Acquired,
    Pending,
}

struct State {
    #[cfg(not(kani))]
    free: VecDeque<u32>,
    #[cfg(kani)]
    free: VecDeque,
    phase: [Phase; MAX],
    stamp: [Option<Stamp>; MAX],
    error: Option<Status>,
    suboptimal: bool,
}

impl State {
    fn recycle(&mut self, index: u32) {
        self.phase[index as usize] = Phase::Free;
        self.free.push_back(index);
    }
}

#[derive(Default)]
struct Sequence {
    submit: Mutex<()>,
    last: AtomicU64,
}

pub struct Ring {
    count: u32,
    state: Mutex<State>,
    changed: Condvar,
    // Hold only the selected lane during the signal submission. Never
    // wait for a queue lock while holding the free-list mutex.
    submitted: [Sequence; 3],
}

impl Ring {
    pub(crate) fn count(&self) -> u32 {
        self.count
    }

    pub fn new(count: u32) -> Result<Arc<Self>, Status> {
        if !(2..=MAX as u32).contains(&count) {
            return Err(INVALID);
        }
        Ok(Arc::new(Self {
            count,
            state: Mutex::new(State {
                free: (0..count).collect(),
                phase: [Phase::Free; MAX],
                stamp: [None; MAX],
                error: None,
                suboptimal: false,
            }),
            changed: Condvar::new(),
            submitted: Default::default(),
        }))
    }

    pub fn report(&self, status: Status) {
        let mut state = self.state.lock().unwrap();
        if status == Status::SUBOPTIMAL_KHR {
            state.suboptimal = true;
        } else if status.as_raw() < 0 {
            state.error.get_or_insert(status);
            self.changed.notify_all();
        }
    }

    pub fn acquire(
        &self,
        timeout_ns: u64,
        deferred_suboptimal: bool,
        signal: impl FnOnce(Option<Stamp>) -> Status,
    ) -> Result<Acquired, Status> {
        self.acquire_indexed(timeout_ns, deferred_suboptimal, |_, stamp| signal(stamp))
    }

    pub(crate) fn acquire_indexed(
        &self,
        timeout_ns: u64,
        deferred_suboptimal: bool,
        signal: impl FnOnce(u32, Option<Stamp>) -> Status,
    ) -> Result<Acquired, Status> {
        let (index, dependency) = {
            let mut state = self.state.lock().unwrap();
            let blocked = |s: &mut State| s.free.is_empty() && s.error.is_none();
            if blocked(&mut state) {
                if timeout_ns == 0 {
                    return Err(Status::NOT_READY);
                }
                state = if timeout_ns == u64::MAX {
                    self.changed.wait_while(state, blocked).unwrap()
                } else {
                    self.changed
                        .wait_timeout_while(
                            state,
                            Duration::from_nanos(timeout_ns.min(i64::MAX as u64)),
                            blocked,
                        )
                        .unwrap()
                        .0
                };
            }
            if let Some(error) = state.error {
                return Err(error);
            }
            let index = state.free.pop_front().ok_or(Status::TIMEOUT)?;
            state.phase[index as usize] = Phase::Signaling;
            (index, state.stamp[index as usize])
        };
        let status = crate::contain(Status::ERROR_UNKNOWN, || signal(index, dependency));
        let mut state = self.state.lock().unwrap();
        if status != Status::SUCCESS {
            state.error.get_or_insert(status);
            state.recycle(index);
            self.changed.notify_all();
            return Err(status);
        }
        // A signal already accepted by the driver belongs to this acquire
        // even if another thread reported an error while it was in flight.
        state.phase[index as usize] = Phase::Acquired;
        let suboptimal = std::mem::take(&mut state.suboptimal) || deferred_suboptimal;
        Ok(Acquired { index, suboptimal })
    }

    pub fn release(&self, indices: &[u32]) -> Status {
        let mut state = self.state.lock().unwrap();
        let mut seen = 0u8;
        for &index in indices {
            if index >= self.count
                || state.phase[index as usize] != Phase::Acquired
                || seen & (1 << index) != 0
            {
                return INVALID;
            }
            seen |= 1 << index;
        }
        for &index in indices {
            state.recycle(index);
        }
        self.changed.notify_all();
        Status::SUCCESS
    }

    pub fn present(self: &Arc<Self>, index: u32) -> Result<Pending, Status> {
        let mut state = self.state.lock().unwrap();
        if index >= self.count || state.phase[index as usize] != Phase::Acquired {
            return Err(INVALID);
        }
        state.phase[index as usize] = Phase::Pending;
        Ok(Pending {
            ring: Arc::clone(self),
            index,
            resolved: false,
        })
    }

    // Order a drain or a graphics-to-compute handoff on the private
    // timeline without recycling an application image.
    pub(crate) fn drain_private(&self, signal: impl FnOnce(Stamp) -> Status) -> Status {
        self.signal(Lane::Private, None, signal)
    }

    /// Advance a lane with work that returns no application image.
    pub(crate) fn order(&self, lane: Lane, signal: impl FnOnce(Stamp) -> Status) -> Status {
        self.signal(lane, None, signal)
    }

    fn signal(
        &self,
        lane: Lane,
        index: Option<u32>,
        signal: impl FnOnce(Stamp) -> Status,
    ) -> Status {
        let sequence = &self.submitted[lane as usize];
        let _serial = sequence.submit.lock().unwrap();
        let Some(value) = sequence.last.load(Ordering::Relaxed).checked_add(1) else {
            self.report(Status::ERROR_UNKNOWN);
            return Status::ERROR_UNKNOWN;
        };
        let stamp = Stamp { lane, value };
        let status = crate::contain(Status::ERROR_UNKNOWN, || signal(stamp));
        let mut state = self.state.lock().unwrap();
        if status == Status::SUCCESS {
            sequence.last.store(value, Ordering::Release);
            if let Some(index) = index {
                state.stamp[index as usize] = Some(stamp);
            }
        } else {
            state.error.get_or_insert(status);
        }
        self.changed.notify_all();
        status
    }

    pub fn submitted(&self, lane: Lane) -> u64 {
        self.submitted[lane as usize].last.load(Ordering::Acquire)
    }
}

/// Only this token can return the pending index to the free list.
#[must_use = "submit a copy or a release before reusing the application image"]
pub struct Pending {
    ring: Arc<Ring>,
    index: u32,
    resolved: bool,
}

impl Pending {
    pub fn index(&self) -> u32 {
        self.index
    }

    /// The callback must signal the supplied value on this lane's timeline
    /// and return success only after submission. Retain the GPU resources
    /// separately through actual completion.
    ///
    /// ```compile_fail
    /// use fgvk_dispatch::images::{Lane, Pending};
    /// fn duplicate(image: Pending) {
    ///     image.submit(Lane::Private, |_| ash::vk::Result::SUCCESS);
    ///     image.submit(Lane::Copy, |_| ash::vk::Result::SUCCESS);
    /// }
    /// ```
    pub fn submit(self, lane: Lane, signal: impl FnOnce(Stamp) -> Status) -> Status {
        self.submit_held(lane, signal).0
    }

    /// Like `submit`, but the application gets the image back only when the
    /// second value goes away.
    pub fn submit_held(
        mut self,
        lane: Lane,
        signal: impl FnOnce(Stamp) -> Status,
    ) -> (Status, Held) {
        let status = self.ring.signal(lane, Some(self.index), signal);
        self.resolved = true;
        let ring = Arc::clone(&self.ring);
        let index = self.index;
        (status, Held { ring, index })
    }
}

/// An image whose use was submitted, before it returns to the free list.
#[must_use = "the application cannot get the image before this goes away"]
pub struct Held {
    ring: Arc<Ring>,
    index: u32,
}

impl Drop for Held {
    fn drop(&mut self) {
        self.ring.state.lock().unwrap().recycle(self.index);
        self.ring.changed.notify_all();
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        if !self.resolved {
            // Nothing proves that waits were consumed. Never reissue this
            // index and never strand an application thread waiting for it.
            self.ring.report(Status::ERROR_UNKNOWN);
        }
    }
}
