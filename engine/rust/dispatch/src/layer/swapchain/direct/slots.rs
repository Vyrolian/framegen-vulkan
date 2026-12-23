// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
use std::time::{Duration, Instant};

pub(super) const MAX: usize = 5;

/// Absolute worker deadlines. Only the generated slots of an early
/// just-in-time batch move inward. The real keeps its readiness-based slot.
pub(super) struct Slots {
    times: [Instant; MAX],
    interval: Duration,
    compressed: bool,
    previous_slot: Option<Instant>,
    held: bool,
}

impl Slots {
    pub(super) fn new(
        mut times: [Instant; MAX],
        count: usize,
        just_in_time: bool,
        previous: Option<Instant>,
    ) -> Self {
        let interval = if count > 1 {
            times[1].duration_since(times[0])
        } else {
            Duration::ZERO
        };
        let guard = interval / 4;
        let mut compressed = false;
        if let Some(last) = previous.filter(|_| just_in_time && !interval.is_zero()) {
            let start = times[0].max(last + guard);
            let shift = start - times[0];
            let shortfall = interval.saturating_sub(start - last);
            let compression = shortfall / count as u32;
            compressed = !compression.is_zero();
            for (index, slot) in times[..count].iter_mut().enumerate() {
                *slot += shift + compression * (count - 1 - index) as u32;
            }
        }
        Self {
            times,
            interval,
            compressed,
            previous_slot: None,
            held: false,
        }
    }

    /// Times that already account for the outputs before them.
    pub(super) fn exact(times: [Instant; MAX]) -> Self {
        Self {
            times,
            interval: Duration::ZERO,
            compressed: false,
            previous_slot: None,
            held: false,
        }
    }

    /// Move all outputs so that the first one is not before this time.
    pub(super) fn hold(&mut self, floor: Instant) {
        let late = floor.saturating_duration_since(self.times[0]);
        for slot in &mut self.times {
            *slot += late;
        }
        self.held = !late.is_zero();
    }

    /// The application asked for no earlier time than this.
    pub(super) fn floor(&self, index: usize) -> Option<Instant> {
        self.held.then(|| self.times[index])
    }

    /// When the last of these outputs is due.
    pub(super) fn last(&self, count: usize) -> Instant {
        self.times[count - 1]
    }

    // Match nextOutputDeadline and copyTailFloor in deferred_present.hpp.
    // The former compares against the original plan even if the preceding
    // slot was moved. The latter protects the actual scheduled copy slot.
    pub(super) fn target(&mut self, index: usize, previous: Option<Instant>) -> Instant {
        let mut at = self.times[index];
        if let Some(last) = previous.filter(|_| index > 0) {
            if self.compressed {
                at = at.max(last + self.interval / 4);
            } else {
                let requested = self.times[index - 1];
                let step = at.duration_since(requested);
                if last > requested + step / 2 {
                    at = at.max(last + step);
                }
                let scheduled = self.previous_slot.unwrap_or(requested);
                let base = if last > scheduled + self.interval / 2 {
                    last
                } else {
                    scheduled
                };
                at = at.max(base + self.interval);
            }
        }
        self.previous_slot = Some(at);
        at
    }
}
