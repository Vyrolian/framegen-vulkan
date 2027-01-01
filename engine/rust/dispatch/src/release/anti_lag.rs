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
    // Input-only callers (including VKD3D) supply a rate but no frame ID.
    // These times never enter the output grid as source timestamps.
    unmarked: Option<(Time, u32)>,
    estimates: VecDeque<Time>,
    clock: Beat,
    cap: u32,
    delay: MarkerDelay,
}

impl Inputs {
    pub(super) fn running(&self) -> bool {
        self.clock.running()
    }

    pub(super) fn note(&mut self, frame: Option<u64>, at: Time, cap: u32) {
        if frame.is_none() != self.unmarked.is_some() {
            *self = Self::default();
        }
        let Some(frame) = frame else {
            self.unmarked = Some((at, cap));
            // On overflow leave at least two candidates so a burst is never
            // mistaken for a unique sample.
            if self.estimates.len() == STARTS {
                self.estimates.pop_front();
            }
            self.estimates.push_back(at);
            return;
        };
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

    /// A delayed admission can contain an input that actually followed
    /// present entry. Keep it for the next source. Queue lead is unrelated.
    pub(super) fn estimate(&mut self, entry: Time) -> Time {
        let mut sample = None;
        while self.estimates.front().is_some_and(|&t| t <= entry) {
            let at = self.estimates.pop_front().unwrap();
            sample = Some(if sample.is_none() && entry.since(at) <= MAX_AGE {
                at
            } else {
                Time::ZERO
            });
        }
        sample.unwrap_or_default()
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

    fn take(&mut self, at: Time) -> Option<Schedule> {
        let start = self.present.take();
        if std::mem::take(&mut self.ambiguous) {
            return None;
        }
        let (start, cap) = if let Some((latest, cap)) = self.unmarked {
            if at.since(latest) > MAX_AGE {
                return None;
            }
            (None, cap)
        } else {
            let s = start.filter(|s| s.at <= at && at.since(s.at) <= MAX_AGE)?;
            (Some(s.at), s.cap)
        };
        Some(Schedule {
            start,
            cap,
            beat: Cell::new(self.clock),
            pace: Cell::new(None),
        })
    }

    pub(super) fn publish(&mut self, matched: Option<&Schedule>, tuning: Tuning) {
        let Some(schedule) = matched else {
            self.clock.stop();
            return;
        };
        self.cap = schedule.cap;
        self.delay.configure(tuning);
        match (schedule.start, self.unmarked, schedule.pace.get()) {
            (None, Some((last, cap)), Some(pace)) if cap == schedule.cap => {
                if pace.least > fgvk_policy::lowest::MOST as u64 && cap > 0 {
                    self.clock
                        .follow_source(1_000_000_000u64.div_ceil(u64::from(cap)));
                } else {
                    self.clock.follow_input(pace, last);
                }
            }
            (Some(_), None, _) => self.clock = schedule.beat.get(),
            _ => self.clock.stop(),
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
            let ready = Time::from_ns(ready as u64);
            let predicted = if self.unmarked.is_some() {
                beat.start_near_input_prediction(sample.at, ready, &self.delay)
            } else {
                beat.start_near_prediction(sample.at, ready, &self.delay)
            };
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

/// A paired source can advance the sampling grid. With only input calls
/// the planner publishes the next rate and keeps using actual present times.
pub(crate) struct Schedule {
    start: Option<Time>,
    cap: u32,
    beat: Cell<Beat>,
    pace: Cell<Option<Pace>>,
}

impl Schedule {
    pub(crate) fn matched_time(&self) -> Option<Time> {
        self.start
    }
}

impl Limiter for Schedule {
    fn started(&self, _: u64) -> Option<Time> {
        self.start
    }

    fn max_fps(&self) -> u32 {
        self.cap
    }

    fn follow(&self, pace: Option<Pace>, _: bool) {
        if self.start.is_none() {
            self.pace.set(pace);
            return;
        }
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

    pub(crate) fn anti_start(&self, at: Time) -> Option<Schedule> {
        lock(&self.input).starts.take(at)
    }

    pub(crate) fn anti_off(&self) {
        let mut input = lock(&self.input);
        input.untold = None;
        input.open = 0;
        input.starts = Inputs::default();
    }

    pub(super) fn on_beat(
        &self,
        point: Point,
        limit: Time,
        cap: u32,
        unmarked: bool,
    ) -> Option<Returned> {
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
            if !input.starts.clock.running()
                || input.starts.cap != cap
                || input.starts.unmarked.is_some() != unmarked
                || input.next.is_none()
                || (!unmarked && (input.next?.source != point.source || input.open != 0))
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
    fn unmarked_cadence_keeps_the_input_reservation_across_a_present() {
        let mut input = Inputs::default();
        input.note(None, at(1), 0);
        let pace = Some(Pace {
            origin: at(1) + STEP / 2,
            step_ns: STEP,
            least: 5,
        });
        let initial = input.take(at(2)).unwrap();
        assert_eq!(initial.started(0), None);
        initial.follow(pace, false);
        input.publish(Some(&initial), Tuning::DEFAULT);
        let in_flight = input.take(at(4)).unwrap();
        assert_eq!(input.clock.start(at(5)), at(6));
        in_flight.follow(pace, false);
        input.publish(Some(&in_flight), Tuning::DEFAULT);
        assert_eq!(input.clock.start(at(7)), at(11));
        input.note(Some(0), at(11), 0);
        assert!(!input.running());
        assert_eq!(input.estimate(at(12)), Time::ZERO);
    }

    #[test]
    fn a_cap_below_one_fifth_keeps_its_own_period() {
        let mut input = Inputs::default();
        input.note(None, at(1), 30);
        let schedule = input.take(at(2)).unwrap();
        assert_eq!(schedule.max_fps(), 30);
        schedule.follow(
            Some(Pace {
                origin: at(1),
                step_ns: STEP,
                least: 6,
            }),
            false,
        );
        input.publish(Some(&schedule), Tuning::DEFAULT);
        let first = input.clock.start(at(7));
        assert_eq!(input.clock.start(at(8)).since(first), 33_333_334);
        assert!(input.take(at(1) + MAX_AGE + 1).is_none());
    }

    #[test]
    fn unmarked_estimates_use_entry_even_when_admission_is_delayed() {
        let mut input = Inputs::default();
        input.note(None, at(1), 0);
        input.note(None, at(3), 0);
        assert_eq!(input.estimate(at(2)), at(1));
        assert_eq!(input.estimate(at(4)), at(3));
        assert_eq!(input.estimate(at(5)), Time::ZERO);
        input.note(None, at(6), 0);
        input.note(None, at(7), 0);
        assert_eq!(input.estimate(at(8)), Time::ZERO);
        input.note(None, at(9), 0);
        assert_eq!(input.estimate(at(9) + MAX_AGE + 1), Time::ZERO);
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
