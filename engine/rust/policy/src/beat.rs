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
}

impl Beat {
    pub fn follow(&mut self, pace: Pace) {
        self.pace = (pace.step_ns > 0).then_some(Rhythm::Grid(pace));
    }

    pub fn follow_source(&mut self, period: u64) {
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
            .max(now - step / 16);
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
