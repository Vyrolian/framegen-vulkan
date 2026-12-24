// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Absolute source cap. The caller owns the actual wait and cadence policy.

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum RateChange {
    Restart,
    PreservePhase,
}

#[derive(Debug, PartialEq, Eq)]
#[must_use]
pub struct Deadline {
    pub return_ns: u64,
    pub late_ns: u64,
}

struct Active {
    hz: f64,
    next_ns: u64,
}

#[derive(Default)]
pub struct SourceClock(Option<Active>);

impl SourceClock {
    pub(crate) fn rate(&self) -> Option<f64> {
        self.0.as_ref().map(|active| active.hz)
    }

    /// Disable the clock when there is no representable positive period.
    /// Rebase after a stall instead of accumulating missed deadlines.
    pub fn schedule(&mut self, now_ns: u64, hz: f64, change: RateChange) -> Deadline {
        let seconds = 1.0 / hz;
        let period = (seconds * 1e9) as u64;
        if !hz.is_finite() || hz <= 0.0 || period == 0 || period > i64::MAX as u64 {
            self.0 = None;
            return Deadline {
                return_ns: now_ns,
                late_ns: 0,
            };
        }
        let boundary = match &self.0 {
            Some(active) if hz == active.hz => active.next_ns,
            Some(active) if change == RateChange::PreservePhase => {
                // Truncate the signed delta once, preserving fractional changes.
                let delta = ((seconds - 1.0 / active.hz) * 1e9) as i64;
                active.next_ns.saturating_add_signed(delta)
            }
            _ => now_ns,
        };
        let return_ns = now_ns.max(boundary);
        self.0 = return_ns
            .checked_add(period)
            .map(|next_ns| Active { hz, next_ns });
        Deadline {
            return_ns,
            late_ns: now_ns.saturating_sub(boundary),
        }
    }
}

#[cfg(kani)]
pub(crate) mod proofs;
