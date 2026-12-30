// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! Starts the application's frames on the beat of the output. What a frame
//! shows is as old as its start, so a frame that starts on a beat can be shown
//! on one without any motion error. See "Output at a target rate" in
//! RUST-RENDERER.md.

use crate::Time;

/// Longest hold of one frame.
const MOST: u64 = 250_000_000;

/// Which moments are on the beat, and how far apart frames have to start.
#[derive(Clone, Copy, Debug)]
pub struct Pace {
    /// Any moment on the beat.
    pub origin: Time,
    pub step_ns: u64,
    /// Beats from one frame to the next.
    pub least: u64,
}

/// Longer periods belong to the ordinary limiter. Zero means no user cap.
pub fn supports_cap(cap: u32) -> bool {
    cap == 0 || 1_000_000_000u64.div_ceil(u64::from(cap)) <= MOST
}

/// When the user cap falls between whole divisors of the output rate, a
/// fixed number of beats would either exceed the cap or lose real frames.
pub fn source_period(target: f64, cap: u32) -> Option<u64> {
    let hz = f64::from(cap);
    (cap > 0 && supports_cap(cap) && hz < target && target % hz != 0.0)
        .then(|| 1_000_000_000u64.div_ceil(u64::from(cap)))
}

#[derive(Clone, Copy, Debug)]
enum Rhythm {
    Grid(Pace),
    Source(u64),
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Beat {
    pace: Option<Rhythm>,
    last: Option<Time>,
    fifo_age: Option<u64>,
}

/// Time between the planned release and the game's simulation marker.
/// Zeros keep the ordinary cutoff until a full window has been observed.
#[derive(Default)]
pub struct MarkerDelay {
    step: u64,
    recent: [u64; 8],
    next: usize,
}

impl MarkerDelay {
    /// Only an uncapped, non-FIFO source following the same grid can learn.
    pub fn follow(&mut self, step: u64) {
        if self.step != step {
            *self = Self {
                step,
                ..Self::default()
            };
        }
    }

    pub fn observe(&mut self, release: Time, marker: Time) {
        if self.step != 0 {
            self.recent[self.next] = marker.since(release);
            self.next = (self.next + 1) % self.recent.len();
        }
    }

    fn extra(&self, step: u64) -> u64 {
        if self.step != step {
            return 0;
        }
        let (shortest, longest) = self
            .recent
            .iter()
            .fold((u64::MAX, 0), |(lo, hi), &ns| (lo.min(ns), hi.max(ns)));
        // Grid accepts markers up to step/8 late. The ordinary cutoff uses
        // half that budget. Keep room for the slowest observed handoff and
        // use at most half the smaller of the remaining room and common delay.
        shortest.min((step / 16).saturating_sub(longest)) / 2
    }
}

impl Beat {
    pub fn follow(&mut self, pace: Pace) {
        self.fifo_age = None;
        self.pace = (pace.step_ns > 0).then_some(Rhythm::Grid(pace));
    }

    /// A frame that stalls after simulation started can reach present just
    /// before the next start. FIFO cannot drain a burst at full refresh.
    /// Move the next start and the sampling grid together, after planning the
    /// current batch. Never move a start already handed to the game.
    pub fn follow_fifo(&mut self, pace: Pace, start: Time, present: Time) -> Option<Time> {
        let previous = self.fifo_age;
        let same = matches!(self.pace, Some(Rhythm::Grid(old))
            if old.step_ns == pace.step_ns && old.least == pace.least);
        self.follow(pace);
        if self.last.is_none_or(|last| last > start) || present < start {
            return None;
        }
        let age = present.since(start);
        self.fifo_age = Some(age);
        let period = pace.step_ns.saturating_mul(pace.least.max(1));
        let previous = previous?;
        if !same || period == 0 || age.saturating_sub(previous) < period {
            return None;
        }
        let origin = present - previous;
        self.last = Some(origin);
        self.pace = Some(Rhythm::Grid(Pace { origin, ..pace }));
        Some(origin)
    }

    pub fn follow_source(&mut self, period: u64) {
        self.fifo_age = None;
        self.pace = (1..=MOST)
            .contains(&period)
            .then_some(Rhythm::Source(period));
    }

    pub fn stop(&mut self) {
        *self = Self::default();
    }

    pub fn running(&self) -> bool {
        self.pace.is_some()
    }

    /// When a frame that could start now has to start: on the next beat, at
    /// least `least` beats after the last one. A wake shortly after a beat
    /// still belongs to it. Taking the first beat every time shows the most
    /// frames, because starting later never lets a following frame start
    /// earlier.
    pub fn start(&mut self, now: Time) -> Time {
        self.start_with_extra(now, 0)
    }

    /// A near miss may still fit the current slot. Never advance an on-time
    /// start or change the ideal grid point saved for the following frame.
    pub fn start_with_markers(&mut self, now: Time, markers: &MarkerDelay) -> Time {
        let extra = match self.pace {
            Some(Rhythm::Grid(p)) if p.least == 1 => markers.extra(p.step_ns),
            _ => 0,
        };
        self.start_with_extra(now, extra)
    }

    fn start_with_extra(&mut self, now: Time, extra: u64) -> Time {
        let pace = match self.pace {
            None => return now,
            Some(Rhythm::Grid(pace)) => pace,
            Some(Rhythm::Source(period)) => {
                // Rebase a slow frame on its actual start. A small miss
                // must not cost a second source interval.
                let at = self.last.map_or(now, |last| {
                    Time::from_ns(last.ns().saturating_add(period)).max(now)
                });
                if at > now + MOST {
                    self.last = None;
                    return now;
                }
                self.last = Some(at);
                return at;
            }
        };
        let step = pace.step_ns;
        let due = self
            .last
            .map_or(Time::ZERO, |last| {
                last + pace.least.max(1) * step - step / 2
            })
            .max(now - step / 16 - extra);
        // The next beat at or after `due`, on either side of the origin.
        let phase = pace.origin.ns() % step;
        let at = due + (phase + step - due.ns() % step) % step;
        if at > now + MOST {
            self.last = None;
            return now;
        }
        self.last = Some(at);
        at.max(now)
    }
}

#[cfg(kani)]
mod proofs;
