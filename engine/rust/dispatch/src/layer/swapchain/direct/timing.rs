// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! One source clock and one sequence of absolute worker targets per swapchain.
use super::batch::MAX;
use fgvk_policy::{
    pacing::{CapMode, Pacer},
    source::RateChange,
};
use std::{
    io::Write,
    thread,
    time::{Duration, Instant},
};

const OUTPUT_HZ: u64 = 60;
pub(super) const INTERVAL: u64 = 1_000_000_000 / OUTPUT_HZ;

#[derive(Default)]
struct Schedule {
    pacer: Pacer,
    last_dispatch: Option<u64>,
    minimum_gap: Option<u64>,
    max_dispatch_delay: u64,
    planned: u64,
    restarted: u64,
    partial: u64,
    dispatches: u64,
}

impl Schedule {
    fn reserve(&mut self, arrival: u64, count: usize) -> u64 {
        let hz = OUTPUT_HZ as f64 / count as f64;
        self.pacer.cap(arrival, hz, RateChange::Restart).return_ns
    }

    fn plan(&mut self, ready: u64, deadline: Option<u64>, count: usize) -> [u64; MAX] {
        let mut times = [0; MAX];
        if let Some(deadline) = deadline {
            if let Some(batch) = self.pacer.capped(
                ready,
                deadline,
                OUTPUT_HZ as f64,
                count,
                CapMode::DetachedFixed,
            ) {
                self.planned += 1;
                for (slot, target) in times[..count].iter_mut().zip(batch.targets()) {
                    *slot = target;
                }
                return times;
            }
            self.restarted += 1;
        } else {
            self.partial += 1;
            self.pacer.reset_outputs();
        }
        // No cap-owned plan survives a full miss or incomplete source.
        for (index, slot) in times[..count].iter_mut().enumerate() {
            *slot = ready + INTERVAL * index as u64;
        }
        times
    }

    fn target(&self, nominal: u64) -> u64 {
        // Keep the spacing floor even across a slow acquire, an idle drain or
        // a fresh source phase. Never spend a missed slot on a catch-up call.
        self.last_dispatch
            .map_or(nominal, |last| nominal.max(last.saturating_add(INTERVAL)))
    }

    fn dispatched(&mut self, target: u64, actual: u64) {
        if let Some(previous) = self.last_dispatch.replace(actual) {
            let gap = actual.saturating_sub(previous);
            self.minimum_gap = Some(self.minimum_gap.map_or(gap, |old| old.min(gap)));
        }
        self.max_dispatch_delay = self.max_dispatch_delay.max(actual.saturating_sub(target));
        self.dispatches += 1;
    }
}

pub(super) struct Clock {
    origin: Instant,
    schedule: Schedule,
}

impl Clock {
    pub fn new() -> Self {
        Self {
            origin: Instant::now(),
            schedule: Schedule::default(),
        }
    }

    fn now(&self) -> u64 {
        self.origin.elapsed().as_nanos() as u64
    }

    pub fn reserve(&mut self, count: usize) -> Instant {
        let deadline = self.schedule.reserve(self.now(), count);
        self.origin + Duration::from_nanos(deadline)
    }

    pub fn targets(
        &mut self,
        deadline: Option<Instant>,
        count: usize,
    ) -> impl Iterator<Item = u64> {
        let deadline = deadline.map(|at| at.duration_since(self.origin).as_nanos() as u64);
        self.schedule
            .plan(self.now(), deadline, count)
            .into_iter()
            .take(count)
    }

    pub fn dispatch(&mut self, nominal: u64) {
        let target = self.schedule.target(nominal);
        wait_until(self.origin + Duration::from_nanos(target));
        self.schedule.dispatched(target, self.now());
    }

    pub fn report(&self, size: usize) {
        let s = &self.schedule;
        let _ = writeln!(std::io::stderr(),
            "framegen-vulkan: batch size={size} planned={} restarted={} partial={} dispatched={} min_gap_ns={} max_dispatch_delay_ns={}",
            s.planned, s.restarted, s.partial, s.dispatches, s.minimum_gap.unwrap_or_default(), s.max_dispatch_delay);
    }
}

/// Absolute worker deadlines. Only the generated slots of an early
/// just-in-time batch move inward. The real keeps its readiness-based slot.
pub(super) struct Slots {
    times: [Instant; MAX],
    guard: Duration,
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
        if let Some(last) = previous.filter(|_| just_in_time && !interval.is_zero()) {
            let start = times[0].max(last + guard);
            let shift = start - times[0];
            let shortfall = interval.saturating_sub(start - last);
            let compression = shortfall / count as u32;
            for (index, slot) in times[..count].iter_mut().enumerate() {
                *slot += shift + compression * (count - 1 - index) as u32;
            }
        }
        Self { times, guard }
    }

    pub(super) fn target(&self, index: usize, previous: Option<Instant>) -> Instant {
        let at = self.times[index];
        previous.map_or(at, |last| at.max(last + self.guard))
    }
}

pub(super) fn wait_until(at: Instant) {
    while let Some(left) = at.checked_duration_since(Instant::now()) {
        if left.is_zero() {
            break;
        }
        thread::sleep(left);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn early_slots_share_the_window_and_late_slots_keep_their_spacing() {
        let last = Instant::now();
        let ms = Duration::from_millis;
        let plan = |first: u64| std::array::from_fn(|i| last + ms(first + i as u64 * 8));
        let early = Slots::new(plan(2), 3, true, Some(last));
        assert_eq!(
            early.times[..3],
            [last + ms(6), last + ms(12), last + ms(18)]
        );
        assert_eq!(early.target(2, Some(last + ms(17))), last + ms(19));
        let guarded = Slots::new(plan(0), 2, true, Some(last));
        assert_eq!(guarded.times[..2], [last + ms(5), last + ms(10)]);
        for count in 2..=MAX {
            assert_eq!(
                Slots::new(plan(10), count, true, Some(last)).times,
                plan(10)
            );
            assert_eq!(Slots::new(plan(4), count, false, Some(last)).times, plan(4));
        }
        let warmup = Slots::new([last; MAX], 1, true, Some(last));
        assert_eq!(warmup.target(0, Some(last)), last);
    }

    #[test]
    fn source_deadline_and_worker_phase_are_independent() {
        for count in 2..=5 {
            let mut s = Schedule::default();
            let arrival = 1_000_000_000;
            let deadline = s.reserve(arrival, count);
            assert_eq!(deadline, arrival);
            let ready = arrival + 50_000;
            let plan = s.plan(ready, Some(deadline), count);
            for (i, &target) in plan[..count].iter().enumerate() {
                assert_eq!(target, ready + i as u64 * INTERVAL);
                assert_eq!(s.target(target), target);
                s.dispatched(target, target);
            }
            let last = s.last_dispatch.unwrap();
            let next = s.reserve(last, count);
            assert_eq!(next, arrival + count as u64 * 1_000_000_000 / OUTPUT_HZ);
            assert_eq!(s.plan(last, Some(next), count)[0], last + INTERVAL);
            assert_eq!((s.planned, s.restarted), (2, 0));
        }
    }

    #[test]
    fn a_full_miss_restarts_and_a_short_drain_cannot_bunch_outputs() {
        let mut s = Schedule::default();
        let deadline = s.reserve(0, 3);
        let late = deadline + INTERVAL;
        assert_eq!(
            s.plan(late, Some(deadline), 3)[..3],
            [late, late + INTERVAL, late + 2 * INTERVAL]
        );
        s.dispatched(late, late + 8_000_000);
        let target = s.target(late + INTERVAL);
        assert_eq!(target, late + 8_000_000 + INTERVAL);
        s.dispatched(target, target);
        let drain = s.plan(target, None, 1)[0];
        assert_eq!(s.target(drain), target + INTERVAL);
        assert_eq!((s.planned, s.restarted, s.partial), (0, 1, 1));
    }
}
