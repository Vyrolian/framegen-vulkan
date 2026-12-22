// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! Starts the application's frames on the beat of the output. What a frame
//! shows is as old as its start, so a frame that starts on a beat can be shown
//! on one without any motion error. See "Output at a target rate" in
//! RUST-RENDERER.md.

/// Longest hold of one frame.
const MOST: u64 = 250_000_000;

#[derive(Clone, Copy, Debug, Default)]
pub struct Beat {
    /// Any time on the beat.
    origin: u64,
    /// Zero holds nothing.
    step: u64,
    least: u64,
    last: Option<u64>,
}

impl Beat {
    pub fn follow(&mut self, origin: u64, step: u64, least: u64) {
        (self.origin, self.step, self.least) = (origin, step, least.max(1));
    }

    pub fn stop(&mut self) {
        *self = Self::default();
    }

    pub fn running(&self) -> bool {
        self.step > 0
    }

    /// When a frame that could start now has to start: on the next beat, at
    /// least `least` beats after the last one. A wake shortly after a beat
    /// still belongs to it. Taking the first beat every time shows the most
    /// frames, because starting later never lets a following frame start
    /// earlier.
    pub fn start(&mut self, now: u64) -> u64 {
        let step = self.step;
        if step == 0 {
            return now;
        }
        let due = self
            .last
            .map_or(0, |last| last + self.least * step - step / 2)
            .max(now.saturating_sub(step / 16));
        // The next beat at or after `due`, on either side of the origin.
        let phase = self.origin % step;
        let at = due + (phase + step - due % step) % step;
        if at > now + MOST {
            self.last = None;
            return now;
        }
        self.last = Some(at);
        at.max(now)
    }
}
