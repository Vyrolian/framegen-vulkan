// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Fixed ordered presentation policy. See engine/docs/RUST-RENDERER.md.
#![no_std]
#![forbid(unsafe_code)]

pub mod beat;
pub mod holder;
pub mod latency;
pub mod lateness;
pub mod lowest;
pub mod pacing;
mod plan;
pub mod predictor;
pub mod profile;
#[cfg(kani)]
mod proofs;
pub mod rate;
mod recovery;
pub mod refresh;
pub mod resample;
pub mod source;
pub mod steady;
pub mod time;
pub mod tuning;
pub mod vblank;

pub use plan::{Plan, PlanError};
use recovery::{Mode, Recovery};
pub use time::Time;

#[derive(Default)]
pub struct Ordered {
    recovery: Recovery,
    warmup: u8,
}

impl Ordered {
    pub fn request_warmup(&mut self, restart: bool) {
        if restart || self.warmup == 0 {
            self.warmup = 3;
        }
    }

    fn warming_up(&self) -> bool {
        self.warmup != 0
    }

    /// Report only history actually submitted to the backend.
    pub fn history_submitted(&mut self) {
        self.warmup = self.warmup.saturating_sub(1);
    }

    /// A streaming worker acquires each destination just before its copy.
    /// None means bypass, and an empty plan means submit history only.
    pub fn streaming_plan(&mut self, now_ns: u64, requested: Plan) -> Option<Plan> {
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
        Some(if self.warming_up() || requested.len() == 0 {
            Plan::default()
        } else if probe {
            Plan::midpoint()
        } else {
            requested
        })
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

    /// Clear transport retries. The caller owns the separate
    /// decision to preserve or restart history across this transition.
    pub fn reset_recovery(&mut self) {
        self.recovery.reset();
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
