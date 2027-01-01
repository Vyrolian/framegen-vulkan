// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
use fgvk_policy::{
    steady::Spread,
    tuning::{Rule, Rules},
};
use std::time::{Duration, Instant};

pub(super) const MAX: usize = 5;

/// The output before a batch.
#[derive(Clone, Copy)]
pub(super) struct Last {
    /// When it was due.
    pub(super) slot: Instant,
    /// When it really left, which is not before that.
    pub(super) left: Instant,
}

impl Last {
    /// Where the next outputs continue. Every output leaves a moment after its
    /// slot. Counted from there, each batch would move the ones after it a
    /// little further from the times at which they finish.
    fn base(self, interval: Duration) -> Instant {
        if self.left > self.slot + interval / 2 {
            self.left
        } else {
            self.slot
        }
    }
}

/// Absolute worker deadlines. The slots of an early just-in-time batch share
/// the time since the last output evenly.
pub(super) struct Slots {
    times: [Instant; MAX],
    interval: Duration,
    compressed: bool,
    refresh_paced: bool,
    previous_slot: Option<Instant>,
    held: bool,
    /// No output is due later, if it keeps a distance to the one before.
    limit: Option<Instant>,
    /// When the batch was finished.
    ready: Instant,
    /// The number of generated outputs, and how much later than those the real
    /// ones usually leave, in nanoseconds.
    later: (usize, i64),
}

impl Slots {
    pub(super) fn new(
        times: [Instant; MAX],
        count: usize,
        just_in_time: bool,
        previous: Option<Last>,
    ) -> Self {
        Self::spread(
            times,
            count,
            previous.filter(|_| just_in_time),
            |over, interval| Spread::new(over, interval, count),
        )
    }

    pub(super) fn from_first(times: [Instant; MAX], count: usize, previous: Option<Last>) -> Self {
        Self::spread(times, count, previous, |ready, interval| {
            Spread::from_first(ready, interval, count)
        })
    }

    pub(super) fn tuned(
        times: [Instant; MAX],
        count: usize,
        released: bool,
        previous: Option<Last>,
        per_image: bool,
        rules: &Rules,
    ) -> Self {
        if !released {
            return Self::new(times, count, false, previous);
        }
        if rules[Rule::Smooth] == 10 && rules[Rule::PerImage] == 10 {
            return if per_image {
                Self::from_first(times, count, previous)
            } else {
                Self::new(times, count, true, previous)
            };
        }
        Self::spread(times, count, previous, |ready, interval| {
            Spread::tuned(ready, interval, count, per_image, rules)
        })
    }

    fn spread(
        mut times: [Instant; MAX],
        count: usize,
        previous: Option<Last>,
        spacing: impl FnOnce(u64, u64) -> Spread,
    ) -> Self {
        let interval = if count > 1 {
            times[1].duration_since(times[0])
        } else {
            Duration::ZERO
        };
        let ready = times[0];
        let mut compressed = false;
        if let Some(last) = previous.filter(|_| !interval.is_zero()) {
            let base = last.base(interval);
            let over = ready.saturating_duration_since(base);
            let spread = spacing(over.as_nanos() as u64, interval.as_nanos() as u64);
            compressed = spread.early;
            times[0] = (base + Duration::from_nanos(spread.first)).max(last.left + interval / 4);
            for i in 1..count {
                times[i] = times[i - 1] + Duration::from_nanos(spread.step);
            }
        }
        Self {
            times,
            interval,
            compressed,
            refresh_paced: false,
            previous_slot: None,
            held: false,
            limit: None,
            ready,
            later: (0, 0),
        }
    }

    /// An isolated batch can finish early because it started during
    /// the previous batch. That head start doesn't increase the display rate.
    pub(super) fn cap_floor(
        mut self,
        previous: Option<Last>,
        count: usize,
        step: Duration,
    ) -> Self {
        if let Some(last) = previous.filter(|_| self.compressed) {
            let at = last.base(step);
            if self.times[0] < at + step {
                for (i, slot) in self.times[..count].iter_mut().enumerate() {
                    *slot = at + step * (i as u32 + 1);
                }
            }
        }
        self
    }

    pub(super) fn within(self, limit: Option<Instant>) -> Self {
        Self { limit, ..self }
    }

    /// Times that already account for the outputs before them.
    pub(super) fn exact(times: [Instant; MAX]) -> Self {
        Self {
            times,
            interval: Duration::ZERO,
            compressed: false,
            refresh_paced: false,
            previous_slot: None,
            held: false,
            limit: None,
            ready: times[0],
            later: (0, 0),
        }
    }

    pub(super) fn fifo(times: [Instant; MAX]) -> Self {
        Self {
            refresh_paced: true,
            ..Self::exact(times)
        }
    }

    pub(super) fn adjust_center(&mut self, generated: usize, difference: i64, rules: &Rules) {
        let scaled = difference
            .max(0)
            .saturating_mul(i64::from(rules[Rule::CenterStrength]))
            / 10;
        let ceiling = self.interval.as_nanos() * u128::from(rules[Rule::CenterLimit]) / 256;
        self.center(generated, scaled.min(ceiling.min(i64::MAX as u128) as i64));
    }

    /// Real outputs usually leave this much later after their slots than the
    /// first `generated` ones.
    pub(super) fn center(&mut self, generated: usize, later: i64) {
        self.later = (generated, later);
    }

    /// Move a generated output, so that it leaves in the middle and not only
    /// its slot is there. Those of a late batch are overdue and do not move. The
    /// usual times can be chance, so it is at most a sixteenth of the spacing.
    fn centered(&self, index: usize, at: Instant, previous: Option<Instant>) -> Instant {
        let (generated, later) = self.later;
        if !self.compressed || index >= generated {
            return at;
        }
        let by = Duration::from_nanos(later.unsigned_abs()).min(self.interval / 16);
        if later >= 0 {
            return at + by;
        }
        let least = previous.map_or(self.ready, |last| self.ready.max(last + self.interval / 4));
        at - by.min(at.saturating_duration_since(least))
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

    // The deadline compares against the original plan even if the preceding
    // slot was moved. The floor protects the actual scheduled copy slot.
    pub(super) fn target(&mut self, index: usize, previous: Option<Instant>) -> Instant {
        let mut at = self.times[index];
        let left = previous;
        let previous = previous.filter(|_| index > 0 && !self.refresh_paced);
        if let Some(last) = previous {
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
        let at = self.centered(index, at, left);
        self.limit.map_or(at, |limit| {
            at.min(previous.map_or(limit, |last| limit.max(last + self.interval / 4)))
        })
    }
}

#[test]
fn overlapping_batches_keep_the_cap_but_do_not_postpone_late_work() {
    let base = Instant::now();
    let last = Some(Last {
        slot: base,
        left: base,
    });
    let step = Duration::from_millis(4);
    for (ready, first) in [(1, 4), (5, 5)] {
        let times = std::array::from_fn(|i| base + Duration::from_millis(ready) + step * i as u32);
        for count in 2..=MAX {
            let slots = Slots::new(times, count, true, last).cap_floor(last, count, step);
            assert_eq!(slots.last(1), base + Duration::from_millis(first));
            for i in 2..=count {
                assert_eq!(slots.last(i), slots.last(i - 1) + step);
            }
        }
    }
}

// In this file because a test includes it by its path.
#[cfg(kani)]
mod proofs {
    //! Run by `scripts/dev.sh check-rust-proofs`.
    use super::*;

    /// A length up to four seconds, without the division of `from_nanos`.
    fn any_length() -> Duration {
        let (secs, nanos): (u64, u32) = (kani::any(), kani::any());
        kani::assume(secs < 4 && nanos < 1_000_000_000);
        Duration::new(secs, nanos)
    }

    fn origin() -> Instant {
        // SAFETY: zero seconds and nanoseconds are a moment on Linux.
        unsafe { std::mem::zeroed::<Instant>() }
    }

    fn any_moment() -> Instant {
        origin() + any_length()
    }

    #[kani::proof]
    #[kani::unwind(6)]
    #[kani::solver(kissat)]
    fn full_fifo_keeps_the_planned_refresh() {
        let i: usize = kani::any();
        kani::assume(i >= 1 && i < MAX);
        let next = any_moment();
        let mut slots = Slots::fifo([origin(); MAX]);
        slots.times[i] = next;
        slots.previous_slot = Some(any_moment());
        assert!(slots.target(i, Some(any_moment())) == next);
    }

    /// Begin a fixed batch with a first image ready within one interval
    /// of the last real slot. Both Spread paths prove these upper bounds.
    #[kani::proof]
    #[kani::unwind(6)]
    #[kani::solver(kissat)]
    fn small_departure_delays_do_not_move_the_next_base() {
        let step = u64::from(kani::any::<u32>());
        kani::assume((1_000_000..=1_000_000_000).contains(&step));
        let interval = Duration::from_nanos(step);
        let offset = |upper| {
            let ns = u64::from(kani::any::<u32>());
            kani::assume(ns <= upper);
            Duration::from_nanos(ns)
        };
        let last = Last {
            slot: origin(),
            left: origin() + offset(step / 2),
        };
        assert!(last.base(interval) == last.slot);
        let mut times = [last.slot + offset(step); MAX];
        times[1] = times[0] + interval;
        // Only the first item is being checked. The loop can extend the
        // other slots by at most one interval each.
        let mut slots = Slots::spread(times, 2, Some(last), |ready, spacing| {
            assert!(ready <= spacing && spacing == step);
            let first = u64::from(kani::any::<u32>());
            kani::assume(first <= spacing);
            Spread {
                first,
                step: spacing,
                early: kani::any(),
            }
        });
        slots.center(1, kani::any());
        let first = slots.target(0, Some(last.left));
        assert!(slots.times[0] <= last.slot + interval);
        assert!(slots.previous_slot == Some(slots.times[0]));
        assert!(first <= last.slot + interval + interval / 16);
    }

    /// Inductive step for adjacent fixed outputs. Centering may use a
    /// sixteenth on a generated slot. That allowance never reaches a real.
    #[kani::proof]
    #[kani::solver(kissat)]
    fn small_departure_delays_do_not_compound_with_centering() {
        let step = u64::from(kani::any::<u32>());
        kani::assume((1_000_000..=1_000_000_000).contains(&step));
        let interval = Duration::from_nanos(step);
        let bound = origin() + interval;
        let compressed = kani::any();
        let generated = kani::any();
        let mut slots = Slots {
            times: [origin(); MAX],
            interval,
            compressed,
            refresh_paced: false,
            previous_slot: None,
            held: false,
            limit: None,
            ready: origin(),
            later: (if generated { 2 } else { 1 }, kani::any()),
        };
        let requested = any_moment();
        kani::assume(requested <= bound);
        slots.previous_slot = Some(requested);
        slots.times[0] = requested;
        slots.times[1] = if compressed {
            let next = any_moment();
            kani::assume(next >= requested && next <= bound + interval);
            next
        } else {
            requested + interval
        };
        let left = any_moment();
        let previous = if compressed {
            bound + interval / 16
        } else {
            requested
        };
        kani::assume(left <= previous + interval / 2);
        let at = slots.target(1, Some(left));
        if !compressed {
            assert!(slots.previous_slot == Some(slots.times[1]));
        }
        assert!(at <= bound + interval + interval / 16);
        assert!(generated || at <= bound + interval);
    }

    /// What `target` relies on for neighbouring slots. `Spread` has its proofs.
    fn apart(slots: &Slots, i: usize) -> bool {
        let next = slots.times[i];
        let least = if slots.compressed {
            slots.interval / 4
        } else {
            slots.interval
        };
        next >= slots.times[i - 1] + least
    }

    /// Whenever the output before really left, the next one follows at least
    /// a quarter of the spacing later. A limit takes nothing of that away.
    #[kani::proof]
    #[kani::unwind(6)]
    #[kani::solver(kissat)]
    fn an_output_follows_the_one_before_it() {
        let i: usize = kani::any();
        kani::assume(i >= 1 && i < MAX);
        let mut slots = Slots {
            times: [origin(); MAX],
            interval: any_length(),
            compressed: kani::any(),
            refresh_paced: false,
            previous_slot: None,
            held: kani::any(),
            limit: kani::any::<bool>().then(any_moment),
            ready: any_moment(),
            later: (kani::any(), kani::any()),
        };
        (slots.times[i - 1], slots.times[i]) = (any_moment(), any_moment());
        kani::assume(apart(&slots, i));
        // A skip can leave the last planned slot earlier than times[i - 1].
        let (planned, left) = (any_moment(), any_moment());
        slots.previous_slot = Some(planned);
        let at = slots.target(i, Some(left));
        let least = left + slots.interval / 4;
        assert!(at >= least);
        match slots.limit {
            Some(limit) => assert!(at <= limit.max(least)),
            None => {
                assert!(slots.previous_slot >= Some(slots.times[i]));
                assert!(at + slots.interval / 4 >= slots.times[i]);
                assert!(i < slots.later.0 || slots.previous_slot == Some(at));
            }
        }
    }
}
