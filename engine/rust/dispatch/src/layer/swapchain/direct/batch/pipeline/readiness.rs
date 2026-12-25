// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
use crate::release;

use fgvk_policy::{
    resample::{Batch, Display, Ready},
    steady::Steady,
    Time,
};

use super::{vk, Duration, Instant, Last, Ordering, Plan, Result, Slots, Status, Watched};

pub(in super::super) enum Outcome {
    Show(Slots),
    /// The next batch is finished too. Skip the generated outputs of this one.
    CatchUp(Slots),
    RealOnly,
}

/// For the generated outputs, once the real frame is drawn.
const MAX_WAIT: Duration = Duration::from_millis(50);
/// For the real frame, and in FIFO for every output, however late. Only a
/// stuck GPU ends this wait.
const PATIENCE: Duration = Duration::from_secs(2);
/// Leaves the exact output time to the ordinary wait.
const EARLY: Duration = Duration::from_micros(500);
/// Longest look away, in nanoseconds, that still dates the end of a batch.
const BLIND: u64 = 2_000_000;

/// What the GPU finishes of a batch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    Drawn,
    Generated,
}

/// How a batch finished.
#[derive(Default)]
struct Finish {
    /// When, if the worker was waiting for it.
    seen: Option<Time>,
    /// When its real frame was drawn, if the worker had to wait for that.
    drawn: Option<Instant>,
}

/// Whether the batch finishes in time. Nothing of it can be shown before its
/// real frame is drawn, so the generated outputs are late only from then on.
fn observe(
    patience: Duration,
    mut wait: impl FnMut(Step, Duration) -> Result<bool>,
) -> Result<bool> {
    Ok(wait(Step::Drawn, PATIENCE)? && wait(Step::Generated, patience)?)
}

impl Plan {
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
    ) -> Result<Outcome> {
        if let Some(batch) = &self.resampled {
            *steady = Steady::default();
            return self.resample(device, batch, display, watched);
        }
        let outputs = self.count + 1;
        let mut drawn = None;
        if self.count > 0 {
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
            drawn = finish.drawn;
            // Never the time at which the worker got to this batch. That one
            // follows the outputs, and they would then follow themselves.
            match finish.seen.or_else(|| watched.end(self.source)) {
                Some(at) => steady.finished(at),
                None => steady.interrupt(),
            }
        } else {
            *steady = Steady::default();
        }
        let (step, now) = (self.step(steady), Instant::now());
        let times = match self.capped {
            Some(times) => {
                let late = now.saturating_duration_since(times[0]);
                times.map(|at| at + late)
            }
            None => std::array::from_fn(|i| now + step * i as u32),
        };
        let slots = Slots::new(times, outputs, self.released(), previous);
        let since = drawn.unwrap_or(self.arrival);
        let limit = self.released() && !step.is_zero();
        let limit = limit.then(|| since + step * outputs as u32 * 3 + step / 8);
        Ok(Outcome::Show(slots.within(limit)))
    }

    /// None if the batch did not finish in time.
    fn wait(&self, device: &ash::Device, patience: Duration) -> Result<Option<Finish>> {
        let (drawn, ready) = (self.generated.drawn(), self.generated.ready()?);
        // SAFETY: the exchange owns this live timeline.
        let reached = unsafe { device.get_semaphore_counter_value(self.generated.timeline)? };
        let mut finish = Finish::default();
        let patience = if self.fifo {
            PATIENCE
        } else {
            patience.min(MAX_WAIT)
        };
        let complete = observe(patience, |step, time| {
            let value = match step {
                Step::Drawn => drawn,
                Step::Generated => ready,
            };
            if reached >= value {
                return Ok(true);
            }
            let wait = vk::SemaphoreWaitInfo::default()
                .semaphores(std::slice::from_ref(&self.generated.timeline))
                .values(std::slice::from_ref(&value));
            // SAFETY: submitted by the caller before publication. No exchange
            // can retire while a packet is outstanding.
            match unsafe { device.wait_semaphores(&wait, time.as_nanos() as u64) } {
                Ok(()) => {}
                Err(Status::TIMEOUT) => return Ok(false),
                Err(error) => return Err(error),
            }
            if step == Step::Drawn {
                finish.drawn = Some(Instant::now());
            }
            Ok(true)
        })?;
        if complete && reached < ready {
            let at = release::now();
            self.token.gpu.batch_end(self.source, at);
            finish.seen = Some(at);
        }
        Ok(complete.then_some(finish))
    }

    /// Whether the next batch has finished as well.
    fn followed(&self, device: &ash::Device) -> Result<bool> {
        let ready = self.generated.ready()?;
        let next = self.published[(self.set + 1) % self.sets].load(Ordering::Acquire);
        // SAFETY: a pending successor uses the same live timeline.
        Ok(next > ready
            && unsafe { device.get_semaphore_counter_value(self.generated.timeline)? } >= next)
    }

    /// Until just before `until`, note when this and the next batches finish.
    /// The release controller follows the GPU by these times.
    pub(in super::super) fn watch(
        &self,
        device: &ash::Device,
        until: Instant,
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
                _ => slot.load(Ordering::Acquire),
            };
            while value == 0 {
                watched.running = (source, release::now());
                let left = left();
                if left.is_zero() {
                    return Ok(());
                }
                // Each submission to this worker wakes it.
                std::thread::park_timeout(left);
                value = slot.load(Ordering::Acquire);
            }
            let wait = vk::SemaphoreWaitInfo::default()
                .semaphores(std::slice::from_ref(&self.generated.timeline))
                .values(std::slice::from_ref(&value));
            // SAFETY: a published batch uses the same live timeline. Its
            // packet is still queued.
            let done =
                unsafe { device.get_semaphore_counter_value(self.generated.timeline)? } >= value;
            if !done {
                // SAFETY: as above.
                match unsafe { device.wait_semaphores(&wait, left().as_nanos() as u64) } {
                    Ok(()) => {}
                    Err(Status::TIMEOUT) => {
                        watched.running = (source, release::now());
                        return Ok(());
                    }
                    Err(error) => return Err(error),
                }
            }
            // It can finish while the worker copies an output. The time of
            // the look before that is close enough.
            let at = release::now();
            let (last, seen) = watched.running;
            if !done || last == source && at.since(seen) < BLIND {
                watched.finished(source, at);
                self.token.gpu.batch_end(source, at);
            }
        }
        Ok(())
    }

    fn resample(
        &self,
        device: &ash::Device,
        batch: &Batch,
        display: &mut Display,
        watched: &Watched,
    ) -> Result<Outcome> {
        let span = Duration::from_nanos(batch.span_ns);
        let mut finished = (watched.source == self.source).then_some(watched.at);
        if self.count > 0 {
            match self.wait(device, span * 4)? {
                Some(finish) => finished = finish.seen.or(finished),
                None => return Ok(Outcome::RealOnly),
            }
        }
        // A finished successor means that a hitch left whole batches of delay
        // behind. Real frames alone take them back one step each.
        let real = Batch {
            samples: Default::default(),
            step_ns: batch
                .step_ns
                .min(batch.span_ns / batch.outputs().max(1) as u64),
            ..*batch
        };
        let behind = !self.fifo
            && self.count > 0
            && batch.real
            && !batch.restart
            && self.followed(device)?;
        let batch = if behind { &real } else { batch };
        let ready = Ready {
            arrival: release::time(self.arrival),
            now: release::now(),
            finished,
        };
        let times = display.times(ready, batch).map(release::instant);
        let slots = Slots::exact(times);
        Ok(if behind {
            display.catch_up();
            Outcome::CatchUp(slots)
        } else {
            Outcome::Show(slots)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
