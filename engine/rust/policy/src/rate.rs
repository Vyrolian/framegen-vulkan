// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! The producer selects a source cap before waiting and plans its outputs
//! afterwards. The grid retains the divisor selected before the refresh query.
use crate::{
    beat::{source_period, supports_cap, Pace},
    lowest::{whole_divisor, Lowest},
    pacing::Pacer,
    profile::{Multiplier, Profile},
    refresh::{AutoCap, Cap, Output},
    resample::{recovery_per_slot, Batch, Grid, Limits, Spacing},
    source::Deadline,
    tuning::{Rule, Rules},
    Time,
};

/// Whether this present can leave output selection to the grid.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Route {
    /// A mode change must reach the driver with this frame.
    Fixed,
    /// Use the beat when a marker is available, whole outputs otherwise.
    Whole,
    /// Explicit grid override, independent of the game's rate.
    Free,
}

/// The application's start markers and the schedule for its next start.
/// The caller owns synchronization and supplies the recorded start times.
pub trait Limiter {
    fn started(&self, marker: u64) -> Option<Time>;
    fn follow(&self, pace: Option<Pace>, learn: bool);
    fn follow_source(&self, period: u64);
    fn follow_fifo(&self, pace: Pace, start: Time, present: Time) -> Option<Time>;
}

/// Source timestamps taken before any catch-up sleep.
#[derive(Clone, Copy, Default)]
pub struct Source {
    /// Entry into present, before waiting for a set of output images.
    pub at: Time,
    pub admitted: Time,
    /// Removable cap wait, bounded by idle time on the game queue.
    /// Missing telemetry is distinct from a fully occupied queue.
    pub spare_ns: Option<u64>,
    /// Last slot on the set that became available, if admission blocked.
    pub waited_for: Option<Time>,
    pub fifo: bool,
    pub marker: u64,
}

impl Source {
    /// The source already existed before admission could block.
    fn source_time(&self, started: Option<Time>) -> Time {
        started.unwrap_or(self.at)
    }

    /// Counting the wait before the slot can hide GPU-limited frames.
    fn overdue(&self) -> u64 {
        self.waited_for
            .map_or(0, |slot| self.admitted.since(slot.max(self.at)))
    }
}

/// Period of the effective cap, or zero when uncapped.
pub fn interval(fps: f64) -> u64 {
    if fps > 0.0 {
        (1e9 / fps) as u64
    } else {
        0
    }
}

/// One source's decision, consumed when its batch is planned.
#[must_use]
pub struct Goal {
    pub cap: Cap,
    pub started: Option<Time>,
    headroom: u8,
    rules: Rules,
    source: Source,
    limits: Option<Limits>,
    user: u32,
    steady: bool,
    recover_on_source: bool,
    hold: u64,
}

impl Goal {
    /// The previous worker reply can ask for one slightly longer source
    /// period. Keep the nominal cap for the predictor and the output grid.
    pub fn schedule(&mut self, pacer: &mut Pacer, requested: u64, owns_wait: bool) -> Deadline {
        self.recover_on_source &= owns_wait || self.steady;
        let now = self.source.admitted.ns();
        let mut fps = self.cap.fps;
        if self.recover_on_source && requested != 0 && self.can_delay_release() {
            if self.steady {
                // Reflex takes the correction on the next beat, after the
                // grid has determined how many slots this source covers.
                self.hold = requested;
            } else {
                let period = interval(fps);
                self.hold = requested.min(recovery_per_slot(period, &self.rules));
                if self.hold > 0 {
                    fps = 1e9 / (period + self.hold) as f64;
                }
            }
        }
        let deadline = pacer.cap(now, fps, self.cap.change);
        if !self.steady {
            self.hold = self.hold.min(deadline.return_ns.saturating_sub(now));
        }
        deadline
    }

    /// Once every output image is needed to meet the target, delaying
    /// the game beyond the cap cannot be covered by another output.
    pub fn can_delay_release(&self) -> bool {
        self.limits
            .is_none_or(|l| !l.whole || l.exact || l.multiplier <= l.capacity)
    }

    /// The driver must wake the game before the beat.
    pub fn driver_cap(&self) -> f64 {
        if self.started.is_some() && self.rules[Rule::ReflexLimit] == 0 {
            0.0
        } else if self.started.is_some() {
            self.cap.fps * (1.0 + f64::from(self.headroom) / 100.0)
        } else {
            self.cap.fps
        }
    }

    /// The slowest source that can still meet the target.
    pub fn prediction_interval(&self, delayed: bool, interval: u64) -> u64 {
        match self.limits {
            _ if !delayed => 0,
            Some(limits) if !limits.whole => interval * limits.multiplier as u64,
            _ => interval,
        }
    }
}

/// The cap, multiplier search and output grid of one swapchain.
pub struct Rate {
    auto: AutoCap,
    lowest: Lowest,
    grid: Grid,
    fixed: usize,
}

impl Rate {
    pub fn new(multiplier: Multiplier) -> Self {
        Self {
            auto: AutoCap::default(),
            lowest: Lowest::default(),
            grid: Grid::default(),
            fixed: multiplier as usize,
        }
    }

    pub fn fixed(&self) -> usize {
        self.fixed
    }

    pub fn needs_feedback(&self) -> bool {
        self.fixed > 2 || self.lowest.variable()
    }

    pub fn refresh(&self) -> Option<f64> {
        self.auto.refresh()
    }

    /// A live cap edit can invalidate the minimum divisor and the measured load.
    pub fn reset_search(&mut self) {
        self.lowest = Lowest::default();
    }

    /// Recovery or warm-up displayed the source in place of its plan.
    pub fn shown(&mut self) {
        self.grid.shown();
    }

    /// The marker lookup and refresh query stay lazy. Report a multiplier
    /// change before the refresh query so the caller can reset output pacing.
    pub fn limit(
        &mut self,
        profile: Profile<'_>,
        route: Route,
        source: Source,
        link: Option<&impl Limiter>,
        changed: impl FnOnce(f64, usize, usize),
        refresh: impl FnOnce() -> Option<f64>,
    ) -> Goal {
        let user = profile.effective_cap();
        let target = (profile.resources.target > 0).then(|| f64::from(profile.resources.target));
        let free = route == Route::Free && target.is_some();
        let shown = target
            .filter(|_| profile.active())
            .map(|t| self.auto.refresh().map_or(t, |hz| hz.min(t)));
        let grid = shown.filter(|_| route != Route::Fixed);
        let started = grid
            .filter(|_| !free && supports_cap(user))
            .and(link)
            .and_then(|r| r.started(source.marker));
        let exact = started.is_some();
        let divisor = grid
            .filter(|_| exact)
            .and_then(|hz| whole_divisor(hz, user));

        self.fixed = if let Some(hz) = shown.filter(|_| !free && !exact) {
            let old = self.lowest.get();
            let new = self.lowest.after_hold(
                source.admitted,
                hz,
                user,
                source.spare_ns,
                self.grid.source_hold(),
                &profile.startup.tuning.rules,
            );
            if new != old {
                changed(hz, old, new);
            }
            new
        } else {
            self.reset_search();
            if exact {
                self.lowest.get()
            } else {
                profile.resources.multiplier as usize
            }
        };
        let (multiplier, per_source) = if exact || free {
            (profile.resources.multiplier as usize, divisor.unwrap_or(1))
        } else {
            (self.fixed, self.fixed)
        };
        let output = Output { per_source, target };
        let cap = self.auto.step(user, output, profile.active(), refresh);
        Goal {
            headroom: profile.startup.tuning.headroom,
            rules: profile.startup.tuning.rules,
            cap,
            source,
            limits: grid.map(|target| Limits {
                target,
                multiplier,
                capacity: profile.demand(),
                whole: !free,
                exact,
            }),
            user,
            started,
            steady: divisor.is_some(),
            recover_on_source: source.fifo
                && route == Route::Whole
                && (!exact || divisor.is_some())
                && cap.automatic
                && grid
                    .zip(self.auto.refresh())
                    .is_some_and(|(fps, hz)| fps >= hz),
            hold: 0,
        }
    }

    /// Publish the beat for future starts at the same point in planning as
    /// the corresponding grid update. FIFO can rebase only the next interval.
    pub fn resample(&mut self, goal: Goal, link: Option<&impl Limiter>) -> Option<Batch> {
        let Some(limits) = goal.limits else {
            self.grid = Grid::default();
            if let Some(link) = link {
                link.follow(None, false);
            }
            return None;
        };
        self.grid.configure(goal.rules);
        let frame = goal.source;
        let source = frame.source_time(goal.started);
        if let Some(period) =
            source_period(limits.target, goal.user).filter(|_| limits.exact && !goal.steady)
        {
            if let Some(link) = link {
                link.follow_source(period);
            }
            return Some(self.grid.capped_source(source, &limits));
        }
        let mut batch = self.grid.present(source, frame.overdue(), &limits);
        if goal.recover_on_source && !batch.restart && batch.outputs() > 0 {
            batch.recover_on_source = true;
            let per_slot = recovery_per_slot(interval(limits.target), &goal.rules);
            if batch.outputs() > limits.capacity {
                // There is no sixth image to make up for a slower source.
                batch.min_step_ns = batch.step_ns;
            } else if goal.steady {
                batch.min_step_ns = batch.step_ns.saturating_sub(per_slot);
            }
            if goal.steady {
                let allowed = (batch.step_ns - batch.min_step_ns) * batch.outputs() as u64;
                self.grid.move_beat(goal.hold.min(allowed));
            } else {
                self.grid.hold_next(goal.hold);
            }
        }
        let even = goal.steady && !frame.fifo && goal.user == 0;
        if let Some(link) = link.filter(|_| limits.whole) {
            if !supports_cap(goal.user) {
                // A single interval exceeds the beat's 250 ms budget.
                link.follow(None, false);
                return Some(batch);
            }
            let pace = self.grid.beat().map(|origin| Pace {
                origin,
                step_ns: (1e9 / limits.target) as u64,
                least: (limits.target / goal.cap.fps.max(1.0) + 0.95) as u64,
            });
            if let Some(pace) = pace.filter(|_| frame.fifo && goal.steady && !batch.restart) {
                if let Some(origin) = link.follow_fifo(pace, source, frame.at) {
                    self.grid.resume_at(origin);
                }
            } else {
                link.follow(pace, even && !batch.restart);
            }
        }
        Some(if goal.steady {
            batch.ending_on_real(if even && goal.rules[Rule::EvenSamples] != 0 {
                Spacing::Even
            } else {
                Spacing::Grid
            })
        } else {
            batch
        })
    }
}

#[cfg(test)]
mod tests;

#[cfg(kani)]
mod proofs;
