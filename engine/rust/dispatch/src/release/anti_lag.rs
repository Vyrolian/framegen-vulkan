// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2027 Vyrolian
//! Match the input return to a present before using it as a source clock.
//! Anti-Lag has no separate simulation marker. Do not apply a Reflex marker lead.
use super::{lock, now, sleep_until, Owner, Point, Returned, Slept, Time, MAX_AGE};
use fgvk_policy::{
    beat::{Beat, MarkerDelay, Pace},
    rate::Limiter,
    tuning::Tuning,
};
use std::{cell::Cell, collections::VecDeque};

const STARTS: usize = 16;

#[derive(Clone, Copy)]
struct Start {
    frame: u64,
    at: Time,
    cap: u32,
}

#[derive(Default)]
pub(super) struct Inputs {
    pending: VecDeque<Start>,
    present: Option<Start>,
    ambiguous: bool,
    clock: Beat,
    cap: u32,
    delay: MarkerDelay,
}

impl Inputs {
    pub(super) fn note(&mut self, frame: Option<u64>, at: Time, cap: u32) {
        let Some(frame) = frame else { return };
        if self.pending.iter().any(|s| s.frame == frame)
            || self.present.is_some_and(|s| s.frame == frame)
        {
            self.pending.retain(|s| s.frame != frame);
            self.present = None;
            self.ambiguous = true;
            return;
        }
        if self.pending.len() == STARTS {
            self.pending.pop_front();
        }
        self.pending.push_back(Start { frame, at, cap });
    }

    fn presented(&mut self, frame: u64) {
        let start = self
            .pending
            .iter()
            .position(|s| s.frame == frame)
            .and_then(|i| self.pending.remove(i));
        self.ambiguous |= self.present.is_some() || start.is_none();
        self.present = start;
    }

    fn take(&mut self, at: Time) -> Option<Matched> {
        let start = self.present.take();
        if std::mem::take(&mut self.ambiguous) {
            return None;
        }
        let start = start.filter(|s| s.at <= at && at.since(s.at) <= MAX_AGE)?;
        Some(Matched {
            start,
            beat: Cell::new(self.clock),
        })
    }

    pub(super) fn publish(&mut self, matched: Option<&Matched>, tuning: Tuning) {
        self.clock = matched.map_or_else(Beat::default, |m| m.beat.get());
        if let Some(m) = matched {
            self.cap = m.start.cap;
            self.delay.configure(tuning);
        }
    }

    fn choose(&mut self, sample: &mut Returned, limit: Time) -> Time {
        let ready = sample.prediction.map_or(0, |p| p.release.max(0));
        let mut beat = self.clock;
        let ordinary = self.clock.start_with_markers(sample.at, &self.delay);
        let at = ordinary.max(limit);
        sample.slept = if at > sample.at {
            Slept::Deadline
        } else {
            Slept::Not
        };
        sample.cap_ns = at.since(sample.at);
        if ready > 0 {
            // The prediction chooses a slot on the same grid as Reflex.
            let predicted =
                beat.start_near_prediction(sample.at, Time::from_ns(ready as u64), &self.delay);
            if predicted > at {
                self.clock = beat;
                sample.slept = Slept::Prediction;
                sample.cap_ns = 0;
                return predicted;
            }
        }
        at
    }
}

/// A present owns its match and publishes the new grid with the next release
/// point. The producer never needs to hold the input lock while planning.
pub(crate) struct Matched {
    start: Start,
    beat: Cell<Beat>,
}

impl Limiter for Matched {
    fn started(&self, _: u64) -> Option<Time> {
        Some(self.start.at)
    }

    fn max_fps(&self) -> u32 {
        self.start.cap
    }

    fn follow(&self, pace: Option<Pace>, _: bool) {
        let mut beat = self.beat.get();
        if let Some(p) = pace {
            beat.follow(p);
        } else {
            beat.stop();
        }
        self.beat.set(beat);
    }

    fn follow_source(&self, period: u64) {
        let mut beat = self.beat.get();
        beat.follow_source(period);
        self.beat.set(beat);
    }

    fn follow_fifo(&self, pace: Pace, start: Time, present: Time) -> Option<Time> {
        let mut beat = self.beat.get();
        let origin = beat.follow_fifo(pace, start, present);
        self.beat.set(beat);
        origin
    }
}

impl Owner {
    pub(crate) fn anti_present(&self, frame: u64) {
        lock(&self.input).starts.presented(frame);
    }

    pub(crate) fn anti_start(&self, at: Time) -> Option<Matched> {
        lock(&self.input).starts.take(at)
    }

    pub(crate) fn anti_off(&self) {
        let mut input = lock(&self.input);
        input.untold = None;
        input.open = 0;
        input.anti_lag = Time::ZERO;
        input.starts = Inputs::default();
    }

    pub(super) fn on_beat(&self, limit: Time, cap: u32) -> Option<Returned> {
        let point = {
            let input = lock(&self.input);
            if !input.starts.clock.running() || input.starts.cap != cap || input.open != 0 {
                return None;
            }
            input.next?
        };
        // Hold::follow takes the GPU lock before the input lock.
        let mut sample = self.gpu.returned(
            Point {
                deadline: Time::ZERO,
                ..point
            },
            false,
        );
        if !self.predicting_input() {
            sample.prediction = None;
        }
        let at = {
            let mut input = lock(&self.input);
            if input.next?.source != point.source
                || !input.starts.clock.running()
                || input.open != 0
            {
                return None;
            }
            input.starts.choose(&mut sample, limit)
        };
        sleep_until(at);
        sample.at = now();
        Some(sample)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const STEP: u64 = 6_250_000;
    fn at(n: u64) -> Time {
        Time::from_ns(n * STEP)
    }

    #[test]
    fn starts_are_matched_by_id_including_zero_and_consumed_once() {
        let mut input = Inputs::default();
        for index in 0..3 {
            input.note(Some(index * STARTS as u64), at(index + 1), 80);
        }
        for index in 0..3 {
            input.presented(index * STARTS as u64);
            let matched = input.take(at(5)).unwrap();
            assert_eq!(matched.started(0), Some(at(index + 1)));
            assert_eq!(matched.max_fps(), 80);
            assert!(input.take(at(5)).is_none());
        }
    }

    #[test]
    fn refuse_ambiguous_stale_future_or_evicted_input() {
        let mut input = Inputs::default();
        input.note(None, at(1), 0);
        input.presented(0);
        assert!(input.take(at(2)).is_none());
        input.note(Some(4), at(2), 0);
        input.note(Some(4), at(3), 0);
        input.presented(4);
        assert!(input.take(at(4)).is_none());
        input.note(Some(5), at(4), 0);
        input.presented(5);
        assert!(input.take(at(3)).is_none());
        input.note(Some(6), at(4), 0);
        input.presented(6);
        assert!(input.take(at(4) + MAX_AGE + 1).is_none());
        for frame in 0..=STARTS {
            input.note(Some(frame as u64), at(1), 0);
        }
        input.presented(0);
        assert!(input.take(at(2)).is_none());
        input.presented(1);
        input.presented(2);
        assert!(input.take(at(3)).is_none());
    }

    #[test]
    fn the_application_limit_is_a_floor_on_the_wake_not_an_extra_sleep() {
        let mut input = Inputs::default();
        input.note(Some(7), at(1), 80);
        input.presented(7);
        let matched = input.take(at(2)).unwrap();
        matched.follow(
            Some(Pace {
                origin: at(1),
                step_ns: STEP,
                least: 2,
            }),
            false,
        );
        input.publish(Some(&matched), Tuning::DEFAULT);
        let mut sample = Returned {
            at: at(2) + STEP / 2,
            cap_ns: 0,
            slept: Slept::Not,
            prediction: None,
        };
        let limit = at(3) + 120;
        assert_eq!(input.choose(&mut sample, limit), limit);
        assert_eq!(sample.cap_ns, STEP / 2 + 120);
        assert_eq!(sample.slept, Slept::Deadline);
        sample.at = at(4);
        assert_eq!(input.choose(&mut sample, Time::ZERO), at(5));
        input.publish(None, Tuning::DEFAULT);
        assert!(!input.clock.running());
    }
}
