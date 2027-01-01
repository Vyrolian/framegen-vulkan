// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
use crate::{hold::Hold, release};

use fgvk_policy::{
    resample::{Batch, Display, Ready},
    steady::Steady,
    Time,
};

use super::{
    vk, Duration, Instant, Last, Ordering, Plan, Result, Slots, Status, Trace, Watched, MAX,
};

pub(in super::super) enum Outcome {
    /// If present, the deadline for the rest after the first output.
    Show(Slots, Option<Instant>),
    /// The next batch is finished too. Skip the generated outputs of this one.
    CatchUp(Slots, Batch),
    RealOnly,
}

/// How far generation got before the next copy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in super::super) enum Progress {
    Next,
    Complete,
    Timeout,
}

/// An already completed batch has no new timing observation. In particular,
/// a wait for an intermediate value cannot date the end for the predictor.
fn progress(
    reached: u64,
    value: u64,
    end: u64,
    wait: impl FnOnce() -> Result<bool>,
    observed: impl FnOnce(bool),
) -> Result<Progress> {
    if reached >= end {
        return Ok(Progress::Complete);
    }
    if reached < value {
        if !wait()? {
            return Ok(Progress::Timeout);
        }
        observed(value == end);
    }
    if value == end {
        Ok(Progress::Complete)
    } else {
        Ok(Progress::Next)
    }
}

/// For the generated outputs, once the real frame is drawn.
const MAX_WAIT: Duration = Duration::from_millis(50);
/// For the real frame, and in FIFO for every output, however late. Only a
/// stuck GPU ends this wait.
const PATIENCE: Duration = Duration::from_secs(2);
/// Leaves the exact output time to the ordinary wait.
const EARLY: Duration = Duration::from_micros(500);
/// Between two looks at the GPU, where the driver would wait for too long.
const LOOK: Duration = Duration::from_micros(200);
/// Longest look away, in nanoseconds, that still dates the end of a batch.
const BLIND: u64 = 2_000_000;

/// A blocked FIFO present must not consume the next image's GPU wait.
fn remaining(fifo: bool, deadline: Instant, now: Instant) -> Duration {
    if fifo {
        PATIENCE
    } else {
        deadline.saturating_duration_since(now)
    }
}

impl Watched {
    /// The counter proves completion even if we looked away too long to
    /// date it. Only a dated end can train the predictor or time an output.
    fn finished(&mut self, gpu: &Hold, source: u64, at: Time, waited: bool, rate: bool) {
        let (last, seen) = self.running;
        if waited || last == source && at.since(seen) < BLIND {
            self.ends[source as usize % self.ends.len()] = (source, at);
            gpu.batch_end(source, at);
        } else if rate {
            gpu.completed_by(source, at);
        } else {
            return;
        }
        self.source = source;
    }
}

/// What the GPU finishes of a batch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    Drawn,
    Generated,
}

/// What was observed before scheduling the batch.
#[derive(Default)]
struct Finish {
    /// When the requested timeline value was reached, if observed.
    seen: Option<Time>,
    /// When its real frame was drawn, if the worker had to wait for that.
    drawn: Option<Instant>,
    /// Check the following images. Only non-FIFO modes share this deadline.
    tail: Option<Instant>,
}

/// Whether the batch finishes in time. Nothing of it can be shown before its
/// real frame is drawn, so the generated outputs are late only from then on.
fn observe(
    patience: Duration,
    mut wait: impl FnMut(Step, Duration) -> Result<bool>,
) -> Result<bool> {
    Ok(wait(Step::Drawn, PATIENCE)? && wait(Step::Generated, patience)?)
}

/// Whether the GPU gets there while `left` lasts. The driver can end its wait
/// `lateness` after the time it was given. It gets that much less, and short
/// sleeps with a look at the GPU after each fill the rest.
fn reaches(
    left: impl Fn() -> Duration,
    lateness: Duration,
    mut wait: impl FnMut(Duration) -> Result<bool>,
    mut look: impl FnMut(Duration) -> Result<bool>,
) -> Result<bool> {
    let safe = left().saturating_sub(lateness);
    if !safe.is_zero() && wait(safe)? {
        return Ok(true);
    }
    loop {
        let left = left();
        if left.is_zero() {
            return Ok(false);
        }
        if look(left.min(LOOK))? {
            return Ok(true);
        }
    }
}

/// At full refresh, FIFO itself separates the images. Give the driver one
/// refresh to deliver each image. A late first image need not move the rest.
fn fifo_slots(times: [Instant; MAX], step: Duration, now: Instant) -> Slots {
    Slots::fifo(times.map(|at| at.checked_sub(step).unwrap_or(now).max(now)))
}

impl Plan {
    /// An already signalled final value gives an upper bound for rate
    /// selection, even though we cannot date the end for the predictor.
    fn note_complete(&self, reached: u64, end: u64) {
        if reached >= end && self.resampled.is_some_and(|batch| !batch.exact) {
            self.token.gpu.completed_by(self.source, release::now());
        }
    }

    /// Whether its outputs spread over the usual gap between frames.
    pub(super) fn released(&self) -> bool {
        self.count > 0 && self.capped.is_none() && self.resampled.is_none()
    }

    /// The step between two outputs, or zero.
    fn step(&self, steady: &Steady) -> Duration {
        match (&self.resampled, &self.capped) {
            (Some(batch), _) => Duration::from_nanos(batch.step_ns),
            (_, Some(times)) => times[1].saturating_duration_since(times[0]),
            _ => Duration::from_nanos(steady.step(self.least, self.count + 1).unwrap_or(0)),
        }
    }

    /// The step between outputs and the usual length of a batch, in FIFO.
    pub(in super::super) fn pace(&self, steady: &Steady) -> Option<(Duration, Duration)> {
        let outputs = match &self.resampled {
            Some(batch) => batch.outputs(),
            None => self.count + 1,
        };
        let step = self.step(steady);
        (self.fifo && !step.is_zero()).then(|| (step, step * outputs as u32))
    }

    pub(in super::super) fn prepare(
        &self,
        device: &ash::Device,
        previous: Option<Last>,
        display: &mut Display,
        steady: &mut Steady,
        watched: &Watched,
        trace: Option<&Trace>,
    ) -> Result<Outcome> {
        if let Some(batch) = &self.resampled {
            steady.reset();
            return self.resample(device, batch, display, watched, trace);
        }
        let outputs = self.count + 1;
        let finish = if self.count > 0 {
            let period = self.step(steady) * outputs as u32;
            let patience = match self.capped {
                Some(_) => period,
                None if period.is_zero() => PATIENCE,
                None => period * 4,
            };
            let Some(finish) = self.wait(device, patience)? else {
                steady.interrupt();
                return Ok(Outcome::RealOnly);
            };
            // Never the time at which the worker got to this batch. That one
            // follows the outputs, and they would then follow themselves.
            let end = watched.end(self.source);
            let seen = if self.per_image {
                finish.seen
            } else {
                finish.seen.or(end)
            };
            if let Some(tick) = self.generated.first_tick(device, trace)? {
                tick.observe(steady, seen);
            } else if self.per_image {
                steady.observe_first(seen, end);
            } else {
                match seen {
                    Some(at) if self.generated.timed_pair() => steady.first_finished(at),
                    Some(at) => steady.finished(at),
                    None => steady.interrupt(),
                }
            }
            finish
        } else {
            steady.reset();
            Finish::default()
        };
        let (step, now) = (self.step(steady), Instant::now());
        let times = match self.capped {
            Some(times) if self.refresh_paced => {
                return Ok(Outcome::Show(fifo_slots(times, step, now), finish.tail));
            }
            Some(times) => {
                let late = now.saturating_duration_since(times[0]);
                times.map(|at| at + late)
            }
            None => std::array::from_fn(|i| now + step * i as u32),
        };
        let released = self.released();
        let slots = Slots::tuned(
            times,
            outputs,
            released,
            previous,
            self.per_image,
            steady.rules(),
        );
        let slots = if self.window && released && self.least > 0 {
            slots.cap_floor(
                previous,
                outputs,
                Duration::from_nanos(self.least / outputs as u64),
            )
        } else {
            slots
        };
        let since = finish.drawn.unwrap_or(self.arrival);
        let limit = released && !step.is_zero();
        let limit = limit.then(|| since + step * outputs as u32 * 3 + step / 8);
        Ok(Outcome::Show(slots.within(limit), finish.tail))
    }

    /// None if the images needed to start the batch did not finish in time.
    fn wait(&self, device: &ash::Device, patience: Duration) -> Result<Option<Finish>> {
        let drawn = self.generated.drawn();
        let end = self.generated.ready()?;
        let ready = if self.per_image {
            self.generated.output(0)?
        } else {
            end
        };
        // SAFETY: the exchange owns this live timeline.
        let reached = unsafe { device.get_semaphore_counter_value(self.generated.timeline)? };
        self.note_complete(reached, end);
        let mut finish = Finish::default();
        let patience = if self.fifo {
            PATIENCE
        } else {
            patience.min(MAX_WAIT)
        };
        let complete = observe(patience, |step, time| {
            let value = match step {
                Step::Drawn => drawn,
                Step::Generated => {
                    if self.per_image && reached < end {
                        finish.tail = Some(Instant::now() + time);
                    }
                    ready
                }
            };
            if reached >= value {
                return Ok(true);
            }
            if !self.wait_value(device, value, time)? {
                return Ok(false);
            }
            if step == Step::Drawn {
                finish.drawn = Some(Instant::now());
            }
            Ok(true)
        })?;
        if complete && reached < ready {
            let at = release::now();
            if !self.per_image {
                self.token.gpu.batch_end(self.source, at);
            }
            finish.seen = Some(at);
        }
        Ok(complete.then_some(finish))
    }

    fn wait_value(&self, device: &ash::Device, value: u64, time: Duration) -> Result<bool> {
        let wait = vk::SemaphoreWaitInfo::default()
            .semaphores(std::slice::from_ref(&self.generated.timeline))
            .values(std::slice::from_ref(&value));
        // SAFETY: submitted by the caller before publication. No exchange
        // can retire while a packet is outstanding.
        match unsafe { device.wait_semaphores(&wait, time.as_nanos() as u64) } {
            Ok(()) => Ok(true),
            Err(Status::TIMEOUT) => Ok(false),
            Err(error) => Err(error),
        }
    }

    /// The first image has left. Wait only for the image about to be copied.
    pub(in super::super) fn next_image(
        &self,
        device: &ash::Device,
        watched: &Watched,
        index: usize,
        deadline: Instant,
    ) -> Result<(Progress, Option<Time>)> {
        if watched.source >= self.source {
            return Ok((Progress::Complete, None));
        }
        let end = self.generated.ready()?;
        let value = self.generated.output(index)?;
        // SAFETY: the packet keeps the submitted generator timeline alive.
        let reached = unsafe { device.get_semaphore_counter_value(self.generated.timeline)? };
        self.note_complete(reached, end);
        let mut seen = None;
        let status = progress(
            reached,
            value,
            end,
            || {
                let left = remaining(self.fifo, deadline, Instant::now());
                self.wait_value(device, value, left)
            },
            |last| {
                if last || self.resampled.is_some() {
                    let at = release::now();
                    if last {
                        self.token.gpu.batch_end(self.source, at);
                    }
                    if self.resampled.is_some() {
                        seen = Some(at);
                    }
                }
            },
        )?;
        Ok((status, seen))
    }

    /// Whether the next batch has finished as well.
    fn followed(&self, device: &ash::Device) -> Result<bool> {
        let ready = self.generated.ready()?;
        let next = self.published[(self.set + 1) % self.sets].replacement();
        // SAFETY: a pending successor uses the same live timeline.
        Ok(next > ready
            && unsafe { device.get_semaphore_counter_value(self.generated.timeline)? } >= next)
    }

    /// Note which of the next batches have finished by now.
    pub(in super::super) fn look(&self, device: &ash::Device, watched: &mut Watched) -> Result<()> {
        self.watch(device, Instant::now(), Duration::ZERO, watched)
    }

    /// Until just before `until`, note when this and the next batches finish.
    /// The release controller follows the GPU by these times.
    pub(in super::super) fn watch(
        &self,
        device: &ash::Device,
        until: Instant,
        lateness: Duration,
        watched: &mut Watched,
    ) -> Result<()> {
        for ahead in 0..self.sets {
            let (slot, source) = (
                &self.published[(self.set + ahead) % self.sets],
                self.source + ahead as u64,
            );
            if watched.source >= source {
                continue;
            }
            let left = || (until - EARLY).saturating_duration_since(Instant::now());
            let mut value = match ahead {
                0 => self.generated.finished(),
                _ => slot.end.load(Ordering::Acquire),
            };
            while value == 0 {
                watched.running = (source, release::now());
                let left = left();
                if left.is_zero() {
                    return Ok(());
                }
                // Each submission to this worker wakes it.
                std::thread::park_timeout(left);
                value = slot.end.load(Ordering::Acquire);
            }
            let wait = vk::SemaphoreWaitInfo::default()
                .semaphores(std::slice::from_ref(&self.generated.timeline))
                .values(std::slice::from_ref(&value));
            let timeline = self.generated.timeline;
            // SAFETY: a published batch uses the same live timeline. Its
            // packet is still queued.
            let look = || Ok(unsafe { device.get_semaphore_counter_value(timeline)? } >= value);
            let done = look()?;
            if !done {
                let ended = reaches(
                    left,
                    lateness,
                    // SAFETY: as above.
                    |time| match unsafe { device.wait_semaphores(&wait, time.as_nanos() as u64) } {
                        Ok(()) => Ok(true),
                        Err(Status::TIMEOUT) => Ok(false),
                        Err(error) => Err(error),
                    },
                    |time| {
                        std::thread::sleep(time);
                        look()
                    },
                )?;
                if !ended {
                    watched.running = (source, release::now());
                    return Ok(());
                }
            }
            // It can finish while the worker copies an output. The time of
            // the look before that is close enough.
            let at = release::now();
            watched.finished(
                &self.token.gpu,
                source,
                at,
                !done,
                self.resampled.is_some_and(|batch| !batch.exact),
            );
        }
        Ok(())
    }

    fn resample(
        &self,
        device: &ash::Device,
        batch: &Batch,
        display: &mut Display,
        watched: &Watched,
        trace: Option<&Trace>,
    ) -> Result<Outcome> {
        let span = Duration::from_nanos(batch.span_ns);
        let (finish, tick) = if self.count > 0 {
            let Some(finish) = self.wait(device, span * 4)? else {
                return Ok(Outcome::RealOnly);
            };
            (
                finish,
                self.generated.target_tick(device, trace, self.per_image)?,
            )
        } else {
            (Finish::default(), None)
        };
        // A finished successor means that a hitch left whole batches of delay
        // behind. Real frames alone take them back one step each.
        let real = Batch {
            samples: Default::default(),
            step_ns: batch
                .step_ns
                .min(batch.span_ns / batch.outputs().max(1) as u64),
            ..*batch
        };
        // FIFO shows every output, so there only the delay shrinks.
        let behind = !self.fifo
            && self.count > 0
            && batch.real
            && !batch.restart
            && self.followed(device)?;
        if behind && !batch.exact {
            // The catch-up check also saw the successor's final signal.
            self.token.gpu.completed_by(self.source + 1, release::now());
        }
        let batch = if behind { &real } else { batch };
        let arrival = release::time(self.arrival);
        let now = release::now();
        let seen = finish.seen.or_else(|| watched.end(self.source));
        let gpu = tick.and_then(|t| t.target_time(arrival, seen.unwrap_or(now)));
        let ready = Ready {
            arrival,
            now,
            finished: gpu.or(seen),
            fifo: self.fifo,
        };
        let times = display.times(ready, batch).map(release::instant);
        let slots = Slots::exact(times);
        Ok(if behind {
            display.catch_up();
            Outcome::CatchUp(slots, real)
        } else {
            Outcome::Show(slots, finish.tail)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_late_look_preserves_the_bound_without_dating_the_finish() {
        let gpu = Hold::default();
        let mut watched = Watched::default();
        let at = Time::from_ns(BLIND + 1);
        watched.finished(&gpu, 1, at, false, true);
        assert_eq!(watched.source, 1);
        assert_eq!(watched.end(1), None);
        assert_eq!(gpu.rate_timing(1), (None, Some(at)));
        watched.finished(&gpu, 2, at + 1, true, true);
        assert_eq!(watched.end(2), Some(at + 1));
        assert_eq!(gpu.rate_timing(2), (Some((2, (at + 1).ns() as i64)), None));
    }

    #[test]
    fn a_blocked_fifo_present_does_not_skip_the_next_image() {
        let started = Instant::now();
        let deadline = started + PATIENCE;
        let after_present = deadline + Duration::from_millis(1);
        for fifo in [true, false] {
            let left = remaining(fifo, deadline, after_present);
            let result = progress(
                11,
                12,
                13,
                || Ok(left >= Duration::from_millis(1)),
                |last| assert!(!last),
            );
            if fifo {
                assert_eq!(left, PATIENCE);
                assert_eq!(result, Ok(Progress::Next));
            } else {
                assert_eq!(result, Ok(Progress::Timeout));
            }
        }
    }

    #[test]
    fn full_fifo_advances_each_submission_by_at_most_one_refresh() {
        let origin = Instant::now();
        let ms = |n| origin + Duration::from_millis(n);
        let times = std::array::from_fn(|i| ms(8 * (i as u64 + 1)));
        let mut slots = fifo_slots(times, Duration::from_millis(8), origin);
        assert_eq!(slots.target(0, None), origin);
        assert_eq!(slots.target(1, Some(ms(5))), ms(8));
        for ready in [0, 7, 18, 30] {
            let times = std::array::from_fn(|i| ms(6 * (i as u64 + 1)));
            let mut slots = fifo_slots(times, Duration::from_millis(6), ms(ready));
            let mut previous = None;
            for i in 0..MAX {
                let at = slots.target(i, previous);
                assert_eq!(at, ms(ready.max(i as u64 * 6)));
                // Even a departure over half a refresh late must leave the
                // next deadline on its original refresh through output five.
                previous = Some(at + Duration::from_millis(4));
            }
        }
    }

    #[test]
    fn a_five_way_batch_can_send_three_images_while_the_fourth_is_stuck() {
        let mut reached = 11;
        let mut ends = 0;
        for value in 12..=14 {
            let result = progress(
                reached,
                value,
                14,
                || {
                    if value == 14 {
                        return Ok(false);
                    }
                    reached = value;
                    Ok(true)
                },
                |last| ends += usize::from(last),
            );
            let expected = if value == 14 {
                Progress::Timeout
            } else {
                Progress::Next
            };
            assert_eq!(result, Ok(expected));
        }
        assert_eq!(reached, 13);
        assert_eq!(ends, 0);
    }

    #[test]
    fn only_a_wait_for_the_final_image_reports_a_batch_end() {
        let mut ends = 0;
        // The middle image is ready before the batch ends. It can be copied
        // regardless of whether the worker waited for its signal.
        for reached in [11, 12] {
            let result = progress(
                reached,
                12,
                13,
                || {
                    assert_eq!(reached, 11);
                    Ok(true)
                },
                |last| {
                    assert_eq!(reached, 11);
                    ends += usize::from(last);
                },
            );
            assert_eq!(result, Ok(Progress::Next));
        }
        for value in [12, 13] {
            assert_eq!(
                progress(13, value, 13, || unreachable!(), |_| unreachable!()),
                Ok(Progress::Complete)
            );
            assert_eq!(
                progress(11, value, 13, || Ok(false), |_| unreachable!()),
                Ok(Progress::Timeout)
            );
            let lost = || Err(Status::ERROR_DEVICE_LOST);
            assert_eq!(
                progress(11, value, 13, lost, |_| unreachable!()),
                Err(Status::ERROR_DEVICE_LOST)
            );
        }
        assert_eq!(ends, 0);
        assert_eq!(
            progress(12, 13, 13, || Ok(true), |last| ends += usize::from(last)),
            Ok(Progress::Complete)
        );
        assert_eq!(ends, 1);
    }

    /// Drawn and generated after so many milliseconds.
    fn finishes(gpu: [u64; 2], patience: u64) -> bool {
        let mut now = Duration::ZERO;
        observe(Duration::from_millis(patience), |step, time| {
            let end = Duration::from_millis(gpu[step as usize]);
            let done = end <= now + time;
            now = now.max(end.min(now + time));
            Ok(done)
        })
        .unwrap()
    }

    /// When a wait until 10 ms ends, in microseconds, and whether the GPU was
    /// done, for a driver that ends its waits this late.
    fn watch(gpu: u64, late: u64, lateness: u64) -> (u64, bool) {
        let now = std::cell::Cell::new(0);
        let ended = reaches(
            || Duration::from_micros(10_000u64.saturating_sub(now.get())),
            Duration::from_micros(lateness),
            |time| {
                // The GPU wakes it until it really gives up.
                let end = now.get() + time.as_micros() as u64 + late;
                now.set(gpu.min(end));
                Ok(gpu <= end)
            },
            |time| {
                now.set(now.get() + time.as_micros() as u64);
                Ok(gpu <= now.get())
            },
        );
        (now.get(), ended.unwrap())
    }

    #[test]
    fn a_driver_that_ends_its_waits_late_does_not_delay_the_output() {
        // An exact driver is asked once, and nothing looks after it.
        assert_eq!(watch(4_000, 0, 0), (4_000, true));
        assert_eq!(watch(20_000, 0, 0), (10_000, false));
        for late in [0, 700, 1_500, 2_000] {
            assert_eq!(watch(20_000, late, 2_000), (10_000, false));
            // It still sees the end of a batch, at most one look late.
            assert_eq!(watch(4_000, late, 2_000), (4_000, true));
            let (at, done) = watch(9_100, late, 2_000);
            assert!(done && (9_100..=9_300).contains(&at), "{at}");
        }
        // Less time than the driver could be late by: it is not asked.
        assert_eq!(watch(20_000, 30_000, 10_000), (10_000, false));
    }

    #[test]
    fn a_slow_real_frame_does_not_make_the_generated_one_late() {
        assert!(finishes([5, 6], 33));
        // The game's own frame takes longer than all the patience.
        assert!(finishes([200, 201], 33));
        assert!(finishes([200, 233], 33));
        assert!(!finishes([200, 234], 33));
        assert!(!finishes([5, 39], 33));
        // The GPU is stuck.
        assert!(!finishes([2001, 2002], 33));
        let lost = observe(PATIENCE, |_, _| Err(Status::ERROR_DEVICE_LOST));
        assert_eq!(lost, Err(Status::ERROR_DEVICE_LOST));
    }
}
