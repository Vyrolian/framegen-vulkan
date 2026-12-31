// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! Output at a target rate from a source of any rate.
//!
//! `Grid` lays evenly spaced points over the game's own time. A source
//! interval shows the points inside it, so a long frame gets more generated
//! outputs than a short one. A real frame is shown when a point meets it.
//! `Display` then shows each point a nearly constant delay after its time.
use crate::{
    plan::MAX,
    tuning::{Rule, Rules},
    Plan, Time,
};

/// Longer gaps are pauses, not motion. Shorter ones are too, down to
/// `HITCH`, when they are far from the usual interval.
const PAUSE: u64 = 250_000_000;
const HITCH: u64 = 50_000_000;
const LONG: usize = 32;
const STEADY: usize = 16;

/// Outputs of one source interval, in order.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Batch {
    pub samples: Plan,
    /// The source frame itself follows the samples.
    pub real: bool,
    /// Between neighbouring outputs, across batches too.
    pub step_ns: u64,
    /// Shortest interval allowed when recovering spare delay on a whole source.
    pub min_step_ns: u64,
    /// At the FIFO refresh limit, extra output speed only fills the queue.
    pub recover_on_source: bool,
    /// Length of the source interval.
    pub span_ns: u64,
    /// How far the first output lies behind the earliest point that this
    /// interval could have shown. Zero when every batch starts alike. Negative
    /// when the step became shorter than the time left over from a longer one.
    pub early_ns: i64,
    /// Unrelated to the outputs before it.
    pub restart: bool,
    /// From exact source times.
    pub exact: bool,
}

impl Batch {
    pub fn outputs(&self) -> usize {
        self.samples.len() + usize::from(self.real)
    }

    /// Keep the slots selected by the grid. A late wake can leave only
    /// generated slots, in which case the last one becomes the real image.
    /// Redistribute samples whenever that endpoint changes.
    pub fn ending_on_real(mut self, spacing: Spacing) -> Self {
        if self.exact && (!self.real || spacing == Spacing::Even) && self.outputs() > 0 {
            self.samples = Plan::fixed(self.outputs() - 1).expect("existing slots fit");
            self.real = true;
        }
        self
    }
}

/// Where to sample between two real images when both meet their slots.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Spacing {
    Grid,
    Even,
}

#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// Outputs per second.
    pub target: f64,
    /// Game cap divisor for whole sources, output limit for the even grid.
    pub multiplier: usize,
    /// Generated outputs in one batch.
    pub capacity: usize,
    /// Show every real frame. A slow source can use the entire capacity.
    pub whole: bool,
    /// Source times say when simulation started. The grid chooses slots,
    /// and a batch ending on a real frame may redistribute its samples.
    pub exact: bool,
}

pub struct Grid {
    rules: Rules,
    arrivals: [Time; LONG + 1],
    count: usize,
    /// Time of the last output, relative to the latest source.
    last: i64,
    /// Every source ends one whole number of outputs.
    locked: bool,
    /// Consecutive intervals close to that whole number.
    steady: usize,
    target: f64,
    /// Source time that the outputs of whole sources have not covered yet.
    carry: i64,
    /// Admission time past the last output slot on the latest whole source.
    wait_ns: u64,
    /// The preceding game release was deliberately delayed for FIFO.
    source_hold: u64,
    exact: bool,
    /// An exact source clock can also have its own, non-divisor cap.
    whole: bool,
    /// Consecutive sources on the grid.
    met: usize,
}

impl Default for Grid {
    fn default() -> Self {
        Self {
            rules: Rules::default(),
            arrivals: [Time::ZERO; LONG + 1],
            count: 0,
            last: 0,
            locked: false,
            steady: 0,
            target: 0.0,
            carry: 0,
            wait_ns: 0,
            source_hold: 0,
            exact: false,
            whole: false,
            met: 0,
        }
    }
}

/// Between outputs at the target rate.
fn shortest(limits: &Limits) -> u64 {
    (1e9 / limits.target) as u64
}

/// Whole steps in `room`.
fn steps(room: i64, step: i64) -> i64 {
    room / step
}

/// Where `at` lies between two sources.
fn part(at: i64, span: i64) -> f32 {
    (at as f64 / span as f64) as f32
}

fn planned(samples: &[f32]) -> Plan {
    Plan::explicit(samples).unwrap_or_default()
}

/// A wait on the previous present can delay this frame. A wait on this
/// present can absorb an early arrival. Prefer the usual output count only
/// to the extent those two waits can explain the difference.
fn covered_ns(elapsed: u64, previous_wait: u64, wait: u64, usual: u64) -> u64 {
    usual.clamp(
        elapsed.saturating_sub(previous_wait),
        elapsed.saturating_add(wait),
    )
}

impl Grid {
    pub(crate) fn source_hold(&self) -> u64 {
        self.source_hold
    }

    /// Move the next simulation wake and its sampling grid together.
    pub(crate) fn move_beat(&mut self, ns: u64) {
        self.last += ns as i64;
    }

    pub(crate) fn hold_next(&mut self, ns: u64) {
        self.source_hold = ns;
    }

    pub(crate) fn configure(&mut self, rules: Rules) {
        self.rules = rules;
    }

    fn latest(&self) -> Option<Time> {
        let newest = self.count.checked_sub(1)?;
        Some(self.arrivals[newest % (LONG + 1)])
    }

    /// Average interval over up to `sources` intervals.
    fn mean(&self, sources: usize) -> Option<u64> {
        let intervals = self.count.checked_sub(1)?.min(sources);
        if intervals == 0 {
            return None;
        }
        let old = self.arrivals[(self.count - 1 - intervals) % (LONG + 1)];
        Some(self.latest()?.since(old) / intervals as u64)
    }

    fn arrive(&mut self, now: Time) {
        self.arrivals[self.count % (LONG + 1)] = now;
        self.count += 1;
        // Stay small without losing the ring position or the fill level.
        if self.count == 4 * (LONG + 1) {
            self.count -= 2 * (LONG + 1);
        }
    }

    /// The source was shown without the planned outputs.
    pub fn shown(&mut self) {
        self.last = 0;
    }

    /// Start the next interval here without changing the current batch.
    pub fn resume_at(&mut self, now: Time) {
        self.source_hold = 0;
        self.count = 0;
        self.arrive(now);
        self.last = 0;
        self.carry = 0;
        self.met = 0;
        self.locked = false;
        self.steady = 0;
    }

    fn restart(&mut self, now: Time, step: u64) -> Batch {
        self.resume_at(now);
        Batch {
            real: true,
            step_ns: step,
            span_ns: step,
            restart: true,
            ..Batch::default()
        }
    }

    /// Output spacing, and whether sources divide into it evenly.
    fn spacing(&mut self, elapsed: u64, limits: &Limits) -> (u64, bool) {
        let target = shortest(limits);
        let recent = self
            .mean(usize::from(self.rules[Rule::Short]))
            .unwrap_or(target);
        let limited = recent / limits.multiplier as u64;
        if limited > target {
            self.locked = true;
            return (limited, true);
        }
        if limits.exact || self.rules[Rule::Lock] == 0 || self.rules[Rule::Long] == 0 {
            return (target, false);
        }
        // Keep whole ratios exact, so real frames stay on the grid.
        let mean = self
            .mean(usize::from(self.rules[Rule::Long]))
            .unwrap_or(target);
        let whole = ((mean + target / 2) / target).max(1);
        let error = mean as f64 / (whole * target) as f64 - 1.0;
        // Uneven frames look better at their own times than on whole steps.
        let close = elapsed.abs_diff(whole * target) <= target / 4;
        self.steady = if close { self.steady + 1 } else { 0 };
        let slack = if self.locked { 2.0 } else { 1.0 };
        self.locked = (-0.0025 * slack..=0.005 * slack).contains(&error)
            && self.steady
                >= if self.locked {
                    1
                } else {
                    usize::from(self.rules[Rule::Lock])
                };
        if self.locked {
            (mean / whole, true)
        } else {
            (target, false)
        }
    }

    /// Every source ends on its real frame. Outputs stay one step apart, and
    /// what is left of a step carries over to the next source.
    fn whole(
        &mut self,
        elapsed: u64,
        target: u64,
        limits: &Limits,
        previous_wait: u64,
        divisor: usize,
    ) -> Batch {
        // The divisor sets the game cap. Only the provisioned images
        // constrain how many target slots a slow source can fill.
        let most = limits.capacity.min(MAX) + 1;
        let tolerance = u64::from(self.rules[Rule::Tolerance]);
        let recent = self
            .mean(usize::from(self.rules[Rule::Short]))
            .unwrap_or(target)
            / most as u64;
        // Correct blocked admission toward the current cap.
        let capped = divisor as u64 * target;
        let usual = self
            .mean(usize::from(self.rules[Rule::Long]))
            .unwrap_or(capped);
        let held =
            self.rules[Rule::Long] != 0 && usual.abs_diff(capped) < capped * tolerance / 1000;
        // A blocked present must not appear to exhaust the image budget.
        // Keep the actual span for readiness.
        // A later game wake repays queued time. Giving it another output
        // would put the same delay straight back into the FIFO.
        let hold = core::mem::take(&mut self.source_hold);
        let adjusted = elapsed.saturating_sub(hold);
        let covered = covered_ns(adjusted, previous_wait, self.wait_ns, capped);
        // Stretch only if both this interval and the recent source rate
        // exceed capacity. A previous slow cap must never slow a new one.
        let step = target.max(recent.min(covered / most as u64));
        let step = step as i64;
        let before = self.carry;
        let due = covered as i64 + before;
        let outputs = ((due + step / 2) / step).clamp(1, most as i64);
        self.carry = (due - outputs * step).clamp(-step / 2, step / 2);
        if held && (usual <= capped || hold > 0) && self.rules[Rule::Carry] != 0 {
            // Smooth jitter, but keep the fractional time of a source
            // running below the cap so it can earn the next output.
            self.carry -= self.carry / i64::from(self.rules[Rule::Carry]);
        }
        self.last = 0;
        Batch {
            samples: Plan::fixed(outputs as usize - 1).expect("outputs clamped to capacity"),
            real: true,
            step_ns: step as u64,
            // Round the minimum period up to respect the rate tolerance.
            min_step_ns: target - recovery_per_slot(target, &self.rules),
            recover_on_source: false,
            span_ns: elapsed,
            // The display runs ahead of the source by up to half a step.
            early_ns: if held { 0 } else { step / 2 - before },
            restart: false,
            exact: false,
        }
    }

    /// The time of the last output on the grid, near the latest source.
    pub fn beat(&self) -> Option<Time> {
        self.latest()?.offset(self.last)
    }

    pub fn source(&mut self, now: Time, limits: &Limits) -> Batch {
        self.present(now, 0, limits)
    }

    /// The actual source time sets the grid and beat. For whole sources
    /// without a beat, `wait_ns` is the part of admission past the last
    /// slot of the batch that freed the output set.
    pub fn present(&mut self, now: Time, wait_ns: u64, limits: &Limits) -> Batch {
        let whole = (limits.whole && !limits.exact).then_some(limits.multiplier.max(1));
        self.plan(now, wait_ns, limits, whole)
    }

    /// Non-divisor Reflex cap. Keep the simulation clock and display every
    /// real frame. Switching to present timestamps must restart history.
    pub fn capped_source(&mut self, now: Time, limits: &Limits) -> Batch {
        self.plan(now, 0, limits, Some(limits.multiplier))
    }

    fn plan(&mut self, now: Time, wait_ns: u64, limits: &Limits, whole: Option<usize>) -> Batch {
        let wait = if whole.is_some() && !limits.exact && self.rules[Rule::Blocked] != 0 {
            wait_ns
        } else {
            0
        };
        let previous_wait = core::mem::replace(&mut self.wait_ns, wait);
        let target = shortest(limits);
        if self.target != limits.target
            || self.exact != limits.exact
            || self.whole != whole.is_some()
        {
            self.whole = whole.is_some();
            (self.target, self.exact) = (limits.target, limits.exact);
            return self.restart(now, target);
        }
        let elapsed = match self.latest() {
            Some(previous) => now.since(previous),
            None => 0,
        };
        // A few intervals say little about a source that arrives in bursts.
        let short = usize::from(self.rules[Rule::Short]);
        let factor = u64::from(self.rules[Rule::Hitch]);
        let usual = self
            .mean(short)
            .filter(|_| short != 0 && self.count > short && factor != 0);
        let longest = usual.map_or(PAUSE, |mean| (factor * mean).clamp(HITCH, PAUSE));
        if !(1..=longest).contains(&elapsed) {
            return self.restart(now, target);
        }
        self.arrive(now);
        if let Some(divisor) = whole {
            return self.whole(elapsed, target, limits, previous_wait, divisor);
        }
        let (step, even) = self.spacing(elapsed, limits);
        let capacity = limits.capacity.min(MAX);
        let (span, near) = (elapsed as i64, step as i64 / 8);
        let first = self.last + step as i64;
        // Grid points in reach, where the last may stand for the source.
        let points = if span + near < first {
            0
        } else {
            steps(span + near - first, step as i64) as usize + 1
        };
        let end = first + step as i64 * (points as i64 - 1);
        let meets = points > 0 && (span - end).abs() <= near;
        let mut batch = Batch {
            real: meets,
            step_ns: step,
            span_ns: elapsed,
            exact: limits.exact,
            ..Batch::default()
        };
        let mut samples = [0.0; MAX];
        let mut count = 0;
        let mut add = |at: i64| {
            // The previous source was already on screen by then.
            if at > near && count < capacity {
                samples[count] = part(at, span);
                count += 1;
            }
        };
        if even || points - usize::from(meets) > capacity {
            // End on the source and divide what is left evenly.
            let left = span - self.last;
            let parts = steps(left + step as i64 / 2, step as i64).clamp(1, capacity as i64 + 1);
            (1..parts).for_each(|i| add(self.last + left * i / parts));
            batch.real = true;
            self.last = 0;
        } else {
            let generated = (points - usize::from(meets)) as i64;
            (0..generated).for_each(|i| add(first + step as i64 * i));
            self.met = if meets { self.met + 1 } else { 0 };
            // Sources on the grid always begin a batch one step after it.
            if !limits.exact || self.met < STEADY {
                batch.early_ns = first.clamp(0, step as i64);
            }
            self.last = if points > 0 { end } else { self.last } - span;
        }
        batch.samples = planned(&samples[..count]);
        batch
    }
}

pub(crate) fn recovery_per_slot(step: u64, rules: &Rules) -> u64 {
    let limit = u64::from(rules[Rule::RecoveryLimit]);
    step * limit / (1000 + limit)
}

/// Batches to observe before spending spare delay.
const WINDOW: u8 = 16;
/// Up to 128 batches with exact source times.
const CALM: u8 = 3;
/// After a hitch.
const BRIEF: u8 = 4;
/// The longest window. What happens again within it is no hitch.
const RECUR: u8 = WINDOW << CALM;

/// Readiness of G2 and later images relative to their own slots. Only a
/// completed wait dates an image. An already signalled image has no sample.
#[derive(Default)]
pub struct Tail {
    spare: Option<u64>,
    late: u64,
}

impl Tail {
    pub fn observe(&mut self, slot: Time, ready: Time) {
        let spare = slot.since(ready);
        self.spare = Some(self.spare.map_or(spare, |old| old.min(spare)));
        // Several late images can have the same cause. Count the largest
        // shortfall once, even when every image in this batch missed.
        self.late = self.late.max(ready.since(slot));
    }
}

/// Display times on the output worker.
#[derive(Default)]
pub struct Display {
    rules: Rules,
    source_hold: u64,
    slot: Option<Time>,
    spare: Option<u64>,
    seen: u8,
    /// Doublings of the window.
    calm: u8,
    excess: u64,
    /// How far a hitch moved the slots.
    raised: u64,
    /// Batches until a late one counts as a hitch again.
    rest: u8,
    /// What hitches added and what is still there.
    added: u64,
    /// The doublings before a hitch, while a window measures it.
    hitch: Option<u8>,
    /// From the arrival of a source to its finished batch.
    work: Option<u64>,
    /// One missed later image needs confirmation from a different batch.
    /// Remaining source intervals and the size of the miss.
    pending: Option<(u8, u64)>,
}

/// One batch as the worker finds it.
#[derive(Clone, Copy, Debug)]
pub struct Ready {
    pub arrival: Time,
    pub now: Time,
    /// When the images finished. None is some time before `now`.
    pub finished: Option<Time>,
    /// Every output is shown, so only smaller distances take back delay.
    pub fifo: bool,
}

impl Display {
    /// Consumed once with the worker's completion for this batch.
    pub fn take_source_hold(&mut self) -> u64 {
        core::mem::take(&mut self.source_hold)
    }

    pub fn configured(rules: Rules) -> Self {
        Self {
            rules,
            ..Self::default()
        }
    }

    pub fn times(&mut self, ready: Ready, batch: &Batch) -> [Time; MAX + 1] {
        self.source_hold = 0;
        let step = batch.step_ns;
        let work = ready.finished.unwrap_or(ready.now).since(ready.arrival);
        let work = match self.work {
            Some(old) if ready.finished.is_none() => old.min(work),
            _ => work,
        };
        let finished = ready.arrival + work;
        let (fifo, ready) = (ready.fifo, ready.now);
        let mut times = [ready; MAX + 1];
        let planned = match self.slot {
            Some(slot) if !batch.restart => slot + step,
            _ => {
                *self = Self::configured(self.rules);
                ready
            }
        };
        self.work = Some(work);
        self.pending = self
            .pending
            .and_then(|(left, late)| left.checked_sub(1).map(|left| (left, late)));
        self.rest = self.rest.saturating_sub(1);
        if planned < ready {
            self.excess = 0;
            let by = ready.since(planned);
            // A slightly slower source can move G1 every batch. It can
            // still leave the same later image short of time each time.
            if by > step / 2 {
                self.pending = None;
            }
            self.moved(by);
        }
        // The delay must cover the least favourable batch. Shorten it only
        // by what a whole window had to spare.
        let spare = planned.since(finished.offset(batch.early_ns).unwrap_or_default());
        // It finished more than a source and a step ahead of its slot, so the
        // batches wait in a row.
        if fifo && !batch.restart && spare >= batch.span_ns.saturating_add(step) {
            self.hitched();
        }
        self.spare = Some(self.spare.map_or(spare, |old| old.min(spare)));
        self.seen += 1;
        // A longer memory keeps the delay that an occasional long interval
        // needs. Finding it again would cost an uneven output each time.
        if self.seen >= WINDOW << self.calm {
            self.excess = self.spare.take().unwrap_or(0).saturating_sub(
                ((u128::from(step) * u128::from(self.rules[Rule::Reserve])) / 64) as u64,
            );
            self.seen = 0;
            // The delay from before a hitch was needed. The long memory
            // goes on deciding about that part.
            if let Some(calm) = self.hitch.take() {
                self.excess = self.excess.min(self.added);
                self.calm = calm;
            }
            self.calm = if batch.exact {
                (self.calm + 1).min(self.rules[Rule::Calm])
            } else {
                0
            };
        }
        // A stall cannot contribute spare time. Start a full measurement
        // with the next batch instead of counting this stall twice.
        if batch.min_step_ns != 0 && self.rest == RECUR && ready.since(planned) > step {
            self.seen = 0;
            self.spare = None;
            self.excess = 0;
            self.calm = 0;
        }
        let mut next = planned;
        // Outputs with a display time leave early, so the last one can still
        // lie ahead. A long cut must not put the next one before it. The rest
        // of such a cut is left for the following ones.
        let mut least = planned - step;
        let max_cut = step.saturating_sub(batch.min_step_ns);
        for time in &mut times[..batch.outputs()] {
            // A hitch can leave much of it. Take that back sooner.
            let cut = (self.excess / u64::from(self.rules[Rule::Decay]))
                .max(step / 32)
                .min(max_cut)
                .min(self.excess);
            let shift = if fifo && batch.recover_on_source {
                self.source_hold += cut;
                0
            } else {
                cut
            };
            let due = (next - shift).max(ready);
            *time = due.max(least);
            let cut = cut - time.since(due);
            self.excess -= cut;
            self.added = self.added.saturating_sub(cut);
            least = *time;
            next = *time + step;
        }
        if batch.outputs() > 0 {
            self.slot = Some(next - step);
        }
        times
    }

    /// Real frames alone are catching up. Measure what is left at once.
    pub fn catch_up(&mut self) {
        self.pending = None;
        self.seen = WINDOW - BRIEF;
        self.calm = 0;
        self.spare = None;
    }

    /// A late batch, or an output that was held up, moved the slots. A hitch
    /// can do so several times in a row. What comes back within the longest
    /// window is part of the load, and the delay has to cover it.
    fn moved(&mut self, by: u64) {
        if self.rest == 0 {
            (self.raised, self.rest) = (by, RECUR);
        } else if self.rest > RECUR - WINDOW {
            self.raised = self.raised.saturating_add(by);
        } else {
            (self.raised, self.added, self.rest) = (0, 0, RECUR - WINDOW);
        }
    }

    /// Take back what a hitch added, as far as one window can spare it. That
    /// belongs to the hitch only while its batches are still being shown.
    fn hitched(&mut self) {
        let raised = core::mem::take(&mut self.raised);
        let raised = if self.rest > RECUR - WINDOW {
            raised
        } else {
            0
        };
        self.added = self.added.saturating_add(raised);
        if raised > 0 || self.added > 0 && self.hitch.is_none() {
            self.hitch = self.hitch.or(Some(self.calm));
            (self.seen, self.calm, self.spare) = (0, 0, None);
        }
    }

    /// The source was shown at `at` without the planned outputs.
    pub fn shown(&mut self, at: Time) {
        *self = Self {
            slot: Some(at),
            rules: self.rules,
            ..Self::default()
        };
    }

    /// When the last output really left. Blocked output moves the grid.
    pub fn sent(&mut self, at: Time, step: u64) {
        self.sent_with_tail(at, step, Tail::default());
    }

    /// A later generated image can miss its slot even when the real frame
    /// leaves on time. Keep that image's margin in the same window as G1's.
    pub fn sent_with_tail(&mut self, at: Time, step: u64, tail: Tail) {
        let Some(slot) = self.slot else { return };
        if at.since(slot) > step / 2 {
            self.pending = None;
            self.slot = Some(at);
            self.moved(at.since(slot));
            return;
        }
        let Some(spare) = tail.spare else { return };
        self.spare = Some(self.spare.map_or(spare, |old| old.min(spare)));
        self.excess = self.excess.min(spare);
        if self.rules[Rule::Tail] == 0 || tail.late == 0 {
            return;
        }
        if let Some((_, previous)) = self.pending.take() {
            // Shift only subsequent batches. A single outlier cannot set
            // the delay, and large stalls already move the real above.
            let by = previous.min(tail.late).min(step / 2);
            self.slot = Some(slot + by);
            self.moved(by);
        } else {
            self.pending = Some((WINDOW, tail.late));
        }
    }
}

#[cfg(kani)]
mod proofs;
