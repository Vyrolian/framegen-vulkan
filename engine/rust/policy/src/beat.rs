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

#[derive(Clone, Copy, Debug, Default)]
pub struct Beat {
    pace: Option<Pace>,
    last: Option<Time>,
}

impl Beat {
    pub fn follow(&mut self, pace: Pace) {
        self.pace = Some(pace).filter(|pace| pace.step_ns > 0);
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
        let Some(pace) = self.pace else {
            return now;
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
