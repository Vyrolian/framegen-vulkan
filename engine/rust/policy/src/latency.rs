// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Just-in-time release of a capped game. Each present may move the point
//! where the game starts its next frame later, never the cap deadline.
//! Signed durations and absolute times are nanoseconds.

use crate::tuning::{Rule, Rules};

const MS: i64 = 1_000_000;

/// Settles where presents arrive one margin before their cap deadline. The
/// margin grows with the frame-to-frame change of the lead.
#[derive(Default)]
pub struct Release {
    delay: i64,
    previous: Option<i64>,
    change: i64,
}

impl Release {
    /// `lead_ns` is the deadline minus the arrival, negative when late.
    pub fn update(&mut self, active: bool, lead_ns: i64, interval_ns: i64) -> i64 {
        self.tuned(active, lead_ns, interval_ns, &Rules::DEFAULT)
    }

    pub fn tuned(&mut self, active: bool, lead_ns: i64, interval_ns: i64, rules: &Rules) -> i64 {
        let response = i64::from(rules[Rule::Response]);
        if !active || interval_ns <= 0 || response == 0 {
            *self = Self::default();
            return 0;
        }
        // A pause or load screen cannot move the controller arbitrarily.
        let lead = lead_ns.max(-3 * interval_ns);
        if let Some(previous) = self.previous.replace(lead) {
            let change = (lead - previous).abs();
            self.change +=
                (change.min(interval_ns) - self.change) / i64::from(rules[Rule::JitterHistory]);
        }
        // A larger gain oscillates on a three-frame queue.
        let margin = i64::from(rules[Rule::Margin]) * (MS / 10)
            + i64::from(rules[Rule::Jitter]) * self.change;
        self.delay += (lead - margin) / response;
        self.delay = self.delay.clamp(0, 3 * interval_ns);
        self.delay
    }

    pub fn margin(&self) -> i64 {
        MS + 3 * self.change
    }
}

/// A present this far ahead of its deadline must sleep before the release
/// wait can own the cap. Returns the wake time.
pub fn catch_up(arrival_ns: u64, deadline_ns: u64, interval_ns: u64) -> Option<u64> {
    let bound = 3 * interval_ns;
    (interval_ns > 0 && deadline_ns.saturating_sub(arrival_ns) > bound).then(|| deadline_ns - bound)
}

/// The least interval the game's own limiter may hold at an output cap.
pub fn reflex_interval_us(requested: u32, low_latency: bool, generating: bool, cap: f64) -> u32 {
    if !low_latency || !generating || cap <= 0.0 || cap.is_nan() {
        return requested;
    }
    requested.max(rounded_up(1e6 / cap))
}

/// Saturating, and without libm.
fn rounded_up(us: f64) -> u32 {
    let whole = us as u32;
    whole.saturating_add(u32::from(f64::from(whole) < us))
}

#[cfg(kani)]
mod proofs;
