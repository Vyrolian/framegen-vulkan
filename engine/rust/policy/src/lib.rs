// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Fixed ordered presentation policy. See engine/docs/RUST-RENDERER.md.
#![no_std]
#![forbid(unsafe_code)]

pub mod beat;
pub mod latency;
pub mod lowest;
pub mod pacing;
mod plan;
pub mod profile;
mod recovery;
pub mod refresh;
pub mod resample;
mod schedule;
pub mod source;
pub mod time;
pub mod timeline;
pub mod vblank;

pub use plan::{Plan, PlanError};
use recovery::{Mode, Recovery};
pub use schedule::{Batch, Fallback, Wait};
pub use time::Time;

#[derive(Clone, Copy, Debug)]
pub struct Pool {
    pub minimum: u32,
    pub returned: u32,
}

impl Pool {
    fn spare(self) -> usize {
        self.returned.saturating_sub(self.minimum) as usize
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct Budget(Option<u64>);

impl Budget {
    /// None means stop. Some(0) authorizes one nonblocking poll.
    pub fn next_timeout_ns(&self, consumed_ns: u64, stalled: bool) -> Option<u64> {
        let limit = match self.0 {
            Some(total) if consumed_ns >= total => return None,
            Some(total) => total - consumed_ns,
            None => 100_000_000,
        };
        Some(if stalled { 0 } else { limit })
    }
}

#[derive(Default)]
pub struct Ordered {
    recovery: Recovery,
    warmup: u8,
    pressure: bool,
}

#[must_use]
pub enum Decision<'a> {
    Native,
    History,
    Acquire(Admission<'a>),
    Deliver(Batch<Budget>),
}

/// A pending admission borrows the swapchain policy until resolved.
#[must_use]
pub struct Admission<'a> {
    owner: &'a mut Ordered,
    plan: Plan,
    probe_ns: Option<u64>,
}

impl Ordered {
    pub fn can_prepare(&self, pool: Pool, capacity: Plan) -> bool {
        !self.pressure && capacity.len() > 0 && pool.spare() >= capacity.len()
    }

    pub fn request_warmup(&mut self, restart: bool) {
        if restart || self.warmup == 0 {
            self.warmup = 3;
        }
    }

    pub fn warming_up(&self) -> bool {
        self.warmup != 0
    }

    /// Report only history actually submitted to the backend.
    pub fn history_submitted(&mut self) {
        self.warmup = self.warmup.saturating_sub(1);
    }

    // Both streaming and ordered delivery share the same probe and
    // warm-up state. Only ordered delivery preacquires an image budget.
    fn recover(&mut self, now_ns: u64, requested: Plan) -> Option<(Plan, bool)> {
        let probe = match self.recovery.before(now_ns) {
            Mode::Native => return None,
            Mode::Ready => false,
            Mode::Probe { begin_warmup } => {
                if begin_warmup {
                    self.request_warmup(false);
                }
                true
            }
        };
        let plan = if self.warming_up() || requested.len() == 0 {
            Plan::default()
        } else if probe {
            Plan::midpoint()
        } else {
            requested
        };
        Some((plan, probe))
    }

    /// A streaming worker acquires each destination just before its copy.
    /// None means bypass, and an empty plan means submit history only.
    pub fn streaming_plan(&mut self, now_ns: u64, requested: Plan) -> Option<Plan> {
        self.recover(now_ns, requested).map(|(plan, _)| plan)
    }

    pub fn begin(
        &mut self,
        now_ns: u64,
        requested: Plan,
        pool: Pool,
        configured_ns: Option<u64>,
    ) -> Decision<'_> {
        let Some((plan, probe)) = self.recover(now_ns, requested) else {
            return Decision::Native;
        };
        if plan.len() == 0 {
            return Decision::History;
        }
        let limit = if pool.spare() == plan.len() {
            Some(configured_ns.unwrap_or(u64::MAX).min(50_000_000))
        } else {
            configured_ns
        };
        if probe || pool.spare() < plan.len() {
            Decision::Acquire(Admission {
                owner: self,
                plan,
                probe_ns: probe.then_some(limit.unwrap_or(0)),
            })
        } else {
            Decision::Deliver(Batch {
                plan,
                destination: Budget(limit),
            })
        }
    }

    /// An explicit timeout or deadline failure, never inferred from elapsed time.
    pub fn transport_failed(&mut self, now_ns: u64) {
        self.recovery.fail(now_ns);
    }

    /// Only report completed generated transport. A native present, history
    /// submission or successful preacquire cannot confirm a pending probe.
    pub fn transport_succeeded(&mut self) {
        self.recovery.success();
    }

    fn disable(&mut self) {
        self.warmup = 0;
        self.recovery.reset();
    }

    pub fn arm_recreation(&mut self) {
        self.recovery.arm();
    }

    pub fn take_recreation(&mut self) -> bool {
        self.recovery.take_recreation()
    }

    /// Clear transport pressure and retries. The caller owns the separate
    /// decision to preserve or restart history across this transition.
    pub fn reset_recovery(&mut self) {
        self.recovery.reset();
        self.pressure = false;
    }
}

/// T is the transport's image lease. The policy never duplicates one.
#[derive(Debug)]
#[must_use]
pub struct Images<T>([Option<T>; plan::MAX]);

impl<T> Images<T> {
    pub fn into_images(self) -> impl Iterator<Item = T> {
        self.0.into_iter().flatten()
    }
}

#[derive(Debug)]
#[must_use]
pub enum Admitted<T> {
    Native,
    History,
    Generate(Batch<Images<T>>),
}

#[derive(Debug)]
pub struct AcquireError<T, E> {
    pub cause: E,
    pub retire: Images<T>,
}

/// A transport reports the completion time of a miss, including any blocking wait.
pub enum Attempt<T> {
    Acquired(T),
    Unavailable { at_ns: u64 },
}

impl Admission<'_> {
    pub fn request(&self) -> Plan {
        self.plan
    }

    pub fn timeout_ns(&self) -> u64 {
        self.probe_ns.unwrap_or(0)
    }

    /// The callback runs once per attempted slot. A consumed admission cannot
    /// issue a second set of acquires.
    ///
    /// ```compile_fail,E0382
    /// use fgvk_policy::{Admission, Attempt};
    /// fn duplicate(token: Admission<'_>) {
    ///     let poll = |_, _| Ok::<_, ()>(Attempt::Acquired(1));
    ///     let _ = token.acquire(poll);
    ///     let _ = token.acquire(poll);
    /// }
    /// ```
    pub fn acquire<T, E>(
        self,
        mut poll: impl FnMut(usize, u64) -> Result<Attempt<T>, E>,
    ) -> Result<Admitted<T>, AcquireError<T, E>> {
        let mut images = Images(core::array::from_fn(|_| None));
        for index in 0..self.plan.len() {
            match poll(index, self.timeout_ns()) {
                Ok(Attempt::Acquired(image)) => images.0[index] = Some(image),
                Err(cause) => {
                    return Err(AcquireError {
                        cause,
                        retire: images,
                    })
                }
                Ok(Attempt::Unavailable { at_ns }) => {
                    if self.probe_ns.is_some() {
                        self.owner.transport_failed(at_ns);
                        return Ok(Admitted::Native);
                    }
                    self.owner.pressure = true;
                    if index == 0 {
                        return Ok(Admitted::History);
                    }
                    let plan = self
                        .plan
                        .admit(index)
                        .expect("index is below requested count");
                    return Ok(Admitted::Generate(Batch {
                        plan,
                        destination: images,
                    }));
                }
            }
        }
        if self.probe_ns.is_none() {
            self.owner.pressure = false;
        }
        Ok(Admitted::Generate(Batch {
            plan: self.plan,
            destination: images,
        }))
    }
}

#[cfg(test)]
mod streaming_tests {
    use super::*;
    #[test]
    fn recovery_requires_completed_midpoint_after_three_history_submissions() {
        let full = Plan::fixed(3).unwrap();
        let mut owner = Ordered::default();
        owner.transport_failed(100);
        assert!(owner.streaming_plan(250_000_099, full).is_none());
        for _ in 0..3 {
            assert_eq!(owner.streaming_plan(250_000_100, full).unwrap().len(), 0);
            owner.history_submitted();
        }
        for _ in 0..2 {
            assert_eq!(
                owner.streaming_plan(250_000_101, full).unwrap().samples(),
                &[0.5]
            );
        }
        owner.transport_failed(250_000_102);
        assert!(owner.streaming_plan(750_000_101, full).is_none());
        for _ in 0..3 {
            assert_eq!(owner.streaming_plan(750_000_102, full).unwrap().len(), 0);
            owner.history_submitted();
        }
        assert_eq!(owner.streaming_plan(750_000_102, full).unwrap().len(), 1);
        owner.transport_succeeded();
        assert_eq!(owner.streaming_plan(750_000_103, full).unwrap().len(), 3);
    }
}
