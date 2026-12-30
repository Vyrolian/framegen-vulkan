// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! Holds the game until its next frame should start. The thread that presents
//! tells when work arrived, the output worker tells when it finished, and a
//! thread of the game sleeps here in between. Every batch that finishes while
//! it sleeps corrects the time at which it wakes up.
use crate::release::now;
use fgvk_policy::{
    predictor::{Arrival, Prediction, Predictor, Slept},
    Time,
};
use std::{
    sync::{Condvar, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

/// Bounds teardown and stale handle reuse.
pub const MAX_DELAY: u64 = 250_000_000;

/// The start of the game's next frame after a present.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Point {
    /// Not before this, for the cap.
    pub deadline: Time,
    /// The present. The GPU's work can hold the source after it for longer.
    pub source: u64,
}

impl Point {
    /// What a sleep until `at` is for.
    pub fn reason(&self, at: Time) -> Slept {
        if at > self.deadline {
            Slept::Prediction
        } else {
            Slept::Deadline
        }
    }
}

/// How the game went on after a wait.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Returned {
    pub at: Time,
    /// Time actually held for the cap. Excludes GPU holds and oversleep.
    pub cap_ns: u64,
    /// What the hold knew then. None without a prediction.
    pub prediction: Option<Prediction>,
    pub slept: Slept,
}

#[derive(Default)]
struct State {
    /// None while the release controller is off.
    predictor: Option<Predictor>,
    /// Rate selection still needs a completion with GPU prediction disabled.
    observed: Option<(u64, i64)>,
    /// Already complete at a timeline check. Never a predictor sample.
    completed_by: Option<(u64, Time)>,
    /// The shortest time between two sources, in ns.
    frame: i64,
}

impl State {
    fn predict(&self, point: Point) -> Option<Prediction> {
        self.predictor.as_ref()?.release(point.source + 1)
    }

    /// The deadline, or the predicted release if that is later.
    fn at(&self, point: Point) -> Time {
        let release = self.predict(point).map_or(0, |p| p.release.max(0));
        point.deadline.max(Time::from_ns(release as u64))
    }
}

#[derive(Default)]
pub struct Hold {
    state: Mutex<State>,
    changed: Condvar,
}

impl Hold {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The game presented a source. `frame` is the shortest time between two.
    #[cfg(test)]
    pub fn arrival(&self, arrival: Arrival, frame: u64) {
        self.arrival_with(arrival, frame, &fgvk_policy::tuning::Rules::DEFAULT);
    }

    pub(crate) fn arrival_with(
        &self,
        arrival: Arrival,
        frame: u64,
        rules: &fgvk_policy::tuning::Rules,
    ) {
        let mut state = self.lock();
        state.frame = frame as i64;
        let frame = state.frame;
        state
            .predictor
            .get_or_insert_with(|| Predictor::configured(frame, *rules))
            .arrival(arrival, frame);
    }

    /// The batch of this source finished.
    pub fn batch_end(&self, source: u64, at: Time) {
        let mut state = self.lock();
        if state.observed.is_none_or(|(last, _)| source > last) {
            state.observed = Some((source, at.ns() as i64));
        }
        let frame = state.frame;
        if let Some(predictor) = &mut state.predictor {
            predictor.batch_end(source, at.ns() as i64, frame);
            drop(state);
            self.changed.notify_all();
        }
    }

    /// The newest batch whose end is known.
    pub fn last(&self) -> Option<(u64, i64)> {
        self.lock().predictor.as_ref()?.last()
    }

    pub(crate) fn completed_by(&self, source: u64, at: Time) {
        let mut state = self.lock();
        if state.completed_by.is_none_or(|(last, _)| source > last) {
            state.completed_by = Some((source, at));
        }
    }

    pub(crate) fn rate_timing(&self, source: u64) -> (Option<(u64, i64)>, Option<Time>) {
        let state = self.lock();
        let bound = state
            .completed_by
            .filter(|&(id, _)| id == source)
            .map(|(_, at)| at);
        (state.observed, bound)
    }

    /// From now on only deadlines count, also for a thread that sleeps.
    pub fn stop(&self) {
        self.lock().predictor = None;
        self.changed.notify_all();
    }

    /// The point of a thread that sleeps here moved.
    pub fn wake(&self) {
        // Without the lock it could have read the old one and not sleep yet.
        drop(self.lock());
        self.changed.notify_all();
    }

    /// When a wait that begins now would end, from what is known now.
    pub fn at(&self, point: Point, now: Time) -> Time {
        self.lock().at(point).min(now + MAX_DELAY)
    }

    /// The game goes on now, after a wait of its own.
    pub fn returned(&self, point: Point, held: bool) -> Returned {
        let state = self.lock();
        let slept = if held {
            point.reason(state.at(point))
        } else {
            Slept::Not
        };
        Returned {
            at: now(),
            cap_ns: 0,
            prediction: state.predict(point),
            slept,
        }
    }

    /// Sleep until the point, at most until `limit`.
    pub fn sleep(&self, point: Point, limit: Time) -> Returned {
        self.follow(|| Some(point), limit)
    }

    /// The same for a point that can move while the game sleeps. `wake` tells
    /// that it did, and without one the sleep ends. `point` must not use this
    /// hold.
    pub fn follow(&self, point: impl Fn() -> Option<Point>, limit: Time) -> Returned {
        let started = now();
        let limit = limit.min(started + MAX_DELAY);
        let mut slept = Slept::Not;
        let mut state = self.lock();
        loop {
            let (now, point) = (now(), point());
            let at = point.map_or(Time::ZERO, |p| state.at(p).min(limit));
            let Some(point) = point.filter(|_| at > now) else {
                return Returned {
                    at: now,
                    cap_ns: point
                        .filter(|_| slept == Slept::Deadline)
                        .map_or(0, |p| p.deadline.min(now).since(started)),
                    prediction: point.and_then(|p| state.predict(p)),
                    slept,
                };
            };
            slept = point.reason(at);
            let left = Duration::from_nanos(at.since(now));
            let woken = self.changed.wait_timeout(state, left);
            state = woken.unwrap_or_else(PoisonError::into_inner).0;
        }
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::time::Instant;

    const MS: u64 = 1_000_000;

    /// A hold whose GPU is busy until `end` with the work of `source`.
    pub fn busy(hold: &Hold, source: u64, end: Time) {
        let arrival = Arrival {
            source,
            ready: 0,
            first: 0,
            dry: 0,
            after: None,
            slept: Slept::Not,
        };
        hold.arrival(arrival, 10 * MS);
        hold.batch_end(source, end);
    }

    fn point(deadline: Time, source: u64) -> Point {
        Point { deadline, source }
    }

    #[test]
    fn observing_a_completion_does_not_enable_gpu_prediction() {
        let hold = Hold::default();
        hold.batch_end(2, Time::from_ns(50));
        hold.batch_end(1, Time::from_ns(60));
        assert_eq!(hold.rate_timing(2), (Some((2, 50)), None));
        assert_eq!(hold.last(), None);
    }

    #[test]
    fn an_already_finished_batch_bound_is_only_for_the_matching_rate_sample() {
        let hold = Hold::default();
        busy(&hold, 1, Time::from_ns(30));
        hold.completed_by(2, Time::from_ns(50));
        hold.completed_by(2, Time::from_ns(70));
        hold.completed_by(1, Time::from_ns(90));
        assert_eq!(
            hold.rate_timing(2),
            (Some((1, 30)), Some(Time::from_ns(50)))
        );
        assert_eq!(hold.rate_timing(3).1, None);
        assert_eq!(hold.last(), Some((1, 30)));
    }

    #[test]
    fn the_later_of_the_deadline_and_the_prediction_counts() {
        let hold = Hold::default();
        let start = now();
        let (early, late) = (start + 2 * MS, start + 6 * MS);
        // Without a prediction only the deadline.
        assert_eq!(hold.at(point(early, 1), start), early);
        busy(&hold, 1, late);
        assert_eq!(hold.at(point(early, 1), start), late);
        assert_eq!(hold.at(point(late + 1, 1), start), late + 1);
        // One source further ahead takes one more batch.
        assert_eq!(hold.at(point(early, 2), start), late + 10 * MS);
        let returned = hold.sleep(point(early, 1), Time::NEVER);
        assert_eq!(returned.cap_ns, 0);
        assert!(returned.at >= late && returned.slept == Slept::Prediction);
        assert_eq!(returned.prediction.unwrap().release, late.ns() as i64);
        // Nothing left to sleep for.
        let again = hold.sleep(point(early, 1), Time::NEVER);
        assert_eq!(again.slept, Slept::Not);
        // The deadline decided.
        let deadline = now() + 2 * MS;
        let returned = hold.sleep(point(deadline, 1), Time::NEVER);
        assert!(returned.at >= deadline && returned.slept == Slept::Deadline);
        assert!((1..=2 * MS).contains(&returned.cap_ns));
    }

    #[test]
    fn a_batch_that_finishes_wakes_the_game_earlier_or_later() {
        for (first, second) in [(200, 5), (5, 40)] {
            let hold = Hold::default();
            let start = now();
            busy(&hold, 1, start + first * MS);
            std::thread::scope(|threads| {
                let game = threads.spawn(|| hold.sleep(point(start, 2), Time::NEVER));
                std::thread::sleep(Duration::from_millis(2));
                hold.batch_end(2, start + second * MS);
                let returned = game.join().unwrap();
                assert_eq!(returned.slept, Slept::Prediction);
                assert!(returned.at >= start + second * MS);
                assert!(returned.at < start + (second + 100) * MS);
            });
        }
    }

    #[test]
    fn every_sleep_ends() {
        let hold = Hold::default();
        let far = now() + 3_600_000 * MS;
        busy(&hold, 1, far);
        let started = Instant::now();
        let limit = now() + 3 * MS;
        assert!(hold.sleep(point(Time::ZERO, 1), limit).at >= limit);
        assert!(started.elapsed() < Duration::from_millis(100));
        // Long predictions end on their own.
        hold.sleep(point(Time::ZERO, 1), Time::NEVER);
        assert!((250..400).contains(&started.elapsed().as_millis()));
        // The end of the swapchain wakes the game.
        std::thread::scope(|threads| {
            let game = threads.spawn(|| hold.sleep(point(Time::ZERO, 1), Time::NEVER));
            std::thread::sleep(Duration::from_millis(5));
            hold.stop();
            assert_eq!(game.join().unwrap().prediction, None);
        });
        assert!(started.elapsed() < Duration::from_millis(400));
    }
}
