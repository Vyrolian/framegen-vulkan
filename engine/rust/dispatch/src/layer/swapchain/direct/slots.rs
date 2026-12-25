// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
use std::time::{Duration, Instant};

pub(super) const MAX: usize = 5;

/// Absolute worker deadlines. The slots of an early just-in-time batch share
/// the time since the last output evenly.
pub(super) struct Slots {
    times: [Instant; MAX],
    interval: Duration,
    compressed: bool,
    previous_slot: Option<Instant>,
    held: bool,
    /// No output is due later, if it keeps a distance to the one before.
    limit: Option<Instant>,
}

/// How long the real frame of an early batch waits. The more of its interval
/// is over, the more of the rest, so that small jitter does not show. A batch
/// from a queue comes right after the last output and does not wait.
fn patience(rest: Duration, over: Duration, interval: Duration) -> Duration {
    let wait = rest.as_nanos() * over.as_nanos() / interval.as_nanos();
    Duration::from_nanos(wait as u64).min(rest)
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
            let over = times[0].saturating_duration_since(last);
            let rest = patience(shortfall, over, interval) / count as u32;
            for (index, slot) in times[..count].iter_mut().enumerate() {
                let index = index as u32;
                *slot += shift + compression * (count as u32 - 1 - index) + rest * (index + 1);
            }
        }
        Self {
            times,
            interval,
            compressed,
            previous_slot: None,
            held: false,
            limit: None,
        }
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
            previous_slot: None,
            held: false,
            limit: None,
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

    // The deadline compares against the original plan even if the preceding
    // slot was moved. The floor protects the actual scheduled copy slot.
    pub(super) fn target(&mut self, index: usize, previous: Option<Instant>) -> Instant {
        let mut at = self.times[index];
        let previous = previous.filter(|_| index > 0);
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
        self.limit.map_or(at, |limit| {
            at.min(previous.map_or(limit, |last| limit.max(last + self.interval / 4)))
        })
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

    /// What `target` relies on for neighbouring slots.
    fn apart(slots: &Slots, i: usize) -> bool {
        let next = slots.times[i];
        let least = if slots.compressed {
            slots.interval / 4
        } else {
            slots.interval
        };
        next >= slots.times[i - 1] + least
    }

    /// All that the slots rely on. Whole numbers of this size are too much
    /// for the solver to multiply and divide.
    fn any_patience(rest: Duration, _: Duration, _: Duration) -> Duration {
        any_length().min(rest)
    }

    /// A batch starts after the output before it, and never earlier than
    /// planned. An early one ends no later than a regular one.
    fn room_between_outputs(count: usize) {
        let (interval, first) = (any_length(), any_moment());
        let mut times = [first; MAX];
        for i in 1..count {
            times[i] = times[i - 1] + interval;
        }
        let before = kani::any::<bool>().then(any_moment);
        let just_in_time = kani::any();
        let slots = Slots::new(times, count, just_in_time, before);
        assert!(slots.times[0] >= first);
        if just_in_time && count > 1 && !interval.is_zero() {
            assert!(before.is_none_or(|b| slots.times[0] >= b + interval / 4));
        }
        if slots.compressed {
            let regular = (0..count).fold(before.unwrap(), |at, _| at + interval);
            assert!(slots.times[count - 1] <= regular);
        }
        for i in 1..count {
            assert!(apart(&slots, i));
        }
    }

    macro_rules! plans {
        ($($name:ident $count:literal)*) => {$(
            #[kani::proof]
            #[kani::unwind(6)]
            #[kani::solver(kissat)]
            #[kani::stub(patience, any_patience)]
            fn $name() {
                room_between_outputs($count);
            }
        )*};
    }
    plans! {
        a_plan_of_one_leaves_room 1
        a_plan_of_two_leaves_room 2
        a_plan_of_three_leaves_room 3
        a_plan_of_four_leaves_room 4
        a_plan_of_five_leaves_room 5
    }

    /// The stand-in above allows every wait that there is.
    #[kani::proof]
    fn a_batch_waits_no_longer_than_it_is_early() {
        let tiny = || Duration::from_nanos(kani::any::<u8>().into());
        let (rest, over, interval) = (tiny(), tiny(), tiny());
        kani::assume(!interval.is_zero());
        let wait = patience(rest, over, interval);
        assert!(wait <= rest);
        assert!(!over.is_zero() || wait.is_zero());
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
            previous_slot: None,
            held: kani::any(),
            limit: kani::any::<bool>().then(any_moment),
        };
        (slots.times[i - 1], slots.times[i]) = (any_moment(), any_moment());
        kani::assume(apart(&slots, i));
        // Where `target` put the one before, and when that one left.
        let (planned, left) = (any_moment(), any_moment());
        kani::assume(planned >= slots.times[i - 1]);
        slots.previous_slot = Some(planned);
        let at = slots.target(i, Some(left));
        let least = left + slots.interval / 4;
        assert!(at >= least);
        match slots.limit {
            Some(limit) => assert!(at <= limit.max(least)),
            None => assert!(at >= slots.times[i] && slots.previous_slot == Some(at)),
        }
    }
}
