// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
use crate::release;

use fgvk_policy::resample::{Batch, Display, Ready};

use super::{vk, Duration, Instant, Ordering, Plan, Result, Slots, Status, Watched};

pub(in super::super) enum Outcome {
    Show(Slots),
    /// The next batch is finished too. Skip the generated outputs of this one.
    CatchUp(Slots),
    RealOnly,
    Replace,
}

const MAX_WAIT: Duration = Duration::from_millis(50);
/// FIFO shows every output, however late. Only a stuck GPU ends this wait.
const PATIENCE: Duration = Duration::from_secs(2);
/// Leaves the exact output time to the ordinary wait.
const EARLY: Duration = Duration::from_micros(500);
/// Longest look away, in nanoseconds, that still dates the end of a batch.
const BLIND: u64 = 2_000_000;

fn observe(
    deadline: Instant,
    extension: Duration,
    mut clock: impl FnMut() -> Instant,
    mut wait: impl FnMut(Duration) -> Result<()>,
) -> Result<bool> {
    let start = clock();
    let budget = deadline.saturating_duration_since(start).min(MAX_WAIT);
    let mut result = wait(budget);
    if result == Err(Status::TIMEOUT) && !extension.is_zero() {
        let left = MAX_WAIT.saturating_sub(clock().duration_since(start));
        if !left.is_zero() {
            result = wait(extension.min(left));
        }
    }
    match result {
        Ok(()) => Ok(true),
        Err(Status::TIMEOUT) => Ok(false),
        Err(error) => Err(error),
    }
}

impl Plan {
    fn interval(&self) -> Duration {
        self.times[1].saturating_duration_since(self.times[0])
    }
    pub(super) fn released(&self) -> bool {
        !self.capped && self.count > 0 && !self.interval().is_zero()
    }

    /// When FIFO shows the output that is sent at this time. Every output has
    /// the step to the next one as its way to the display, so all are equally
    /// far apart whatever happens on that way.
    pub(in super::super) fn shown(&self, sent: Instant) -> Option<Instant> {
        let step = match &self.resampled {
            Some(batch) => Duration::from_nanos(batch.step_ns),
            None => self.interval(),
        };
        (self.fifo && !step.is_zero()).then(|| sent + step)
    }

    fn budget(&self) -> Duration {
        self.interval() * (self.count as u32 + 1)
    }

    pub(in super::super) fn clamp(&self, target: Instant, previous: Option<Instant>) -> Instant {
        if !self.released() {
            return target;
        }
        let latest = self.arrival + self.budget() * 3 + self.interval() / 8;
        target.min(previous.map_or(latest, |p| latest.max(p + self.interval() / 4)))
    }

    pub(in super::super) fn prepare(
        &self,
        device: &ash::Device,
        previous: Option<Instant>,
        display: &mut Display,
        watched: &Watched,
    ) -> Result<Outcome> {
        if let Some(batch) = &self.resampled {
            return self.resample(device, batch, display, watched);
        }
        let mut times = self.times;
        let outputs = self.count + 1;
        let released = self.released();
        if self.count > 0 && !self.interval().is_zero() {
            let period = self.budget();
            let budget = if released { period * 3 } else { period };
            let extension = if released { period } else { Duration::ZERO };
            if self.wait(device, budget, extension)?.is_none() {
                return Ok(Outcome::RealOnly);
            }
            if released && self.superseded(device)? {
                return Ok(Outcome::Replace);
            }

            let shift = Instant::now().saturating_duration_since(times[0]);
            for target in &mut times[..outputs] {
                *target += shift;
            }
        }
        Ok(Outcome::Show(Slots::new(
            times, outputs, released, previous,
        )))
    }

    /// Whether the worker saw the batch finish, or None if it did not
    /// finish in time.
    fn wait(
        &self,
        device: &ash::Device,
        budget: Duration,
        extension: Duration,
    ) -> Result<Option<bool>> {
        let ready = self.generated.ready()?;
        let wait = vk::SemaphoreWaitInfo::default()
            .semaphores(std::slice::from_ref(&self.generated.timeline))
            .values(std::slice::from_ref(&ready));
        // SAFETY: the exchange owns this live timeline.
        let running =
            unsafe { device.get_semaphore_counter_value(self.generated.timeline)? } < ready;
        // SAFETY: submitted by the caller before publication. No exchange can
        // retire while a packet is outstanding.
        let finish =
            |time: Duration| unsafe { device.wait_semaphores(&wait, time.as_nanos() as u64) };
        let complete = if self.fifo {
            match finish(PATIENCE) {
                Ok(()) => true,
                Err(Status::TIMEOUT) => false,
                Err(error) => return Err(error),
            }
        } else {
            observe(self.arrival + budget, extension, Instant::now, finish)?
        };
        if complete && running {
            self.finished.set(self.source, release::now());
        }
        Ok(complete.then_some(running))
    }

    /// One check at batch start. A later source cannot replace a partially
    /// displayed batch. The worker consumes in order.
    fn superseded(&self, device: &ash::Device) -> Result<bool> {
        Ok(self.replaceable && self.followed(device)?)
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
                (watched.source, watched.at) = (source, at);
                self.finished.set(source, at);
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
            match self.wait(device, span * 3, span)? {
                Some(true) => finished = Some(release::now()),
                Some(false) => {}
                None => return Ok(Outcome::RealOnly),
            }
            // Queued batches are normal here. Drop one only when it is late
            // by more than it would show.
            let now = release::now();
            if !batch.restart
                && display.late_ns(now, batch.step_ns) > batch.span_ns
                && self.superseded(device)?
            {
                return Ok(Outcome::Replace);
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

    #[test]
    fn released_readiness_spends_remaining_budget_then_one_bounded_extension() {
        let start = Instant::now();
        let ms = Duration::from_millis;
        for (elapsed, expected) in [(0, 12), (45, 5), (50, 0)] {
            let mut times = [start, start + ms(elapsed)].into_iter();
            let mut budgets = vec![];
            let ready = observe(
                start + ms(36),
                ms(12),
                || times.next().unwrap(),
                |budget| {
                    budgets.push(budget);
                    Err(Status::TIMEOUT)
                },
            )
            .unwrap();
            assert!(!ready);
            assert_eq!(budgets[0], ms(36));
            assert_eq!(budgets.get(1).copied().unwrap_or_default(), ms(expected));
        }
        let mut calls = 0;
        assert!(observe(
            start,
            ms(12),
            || start,
            |budget| {
                calls += 1;
                if budget.is_zero() {
                    Err(Status::TIMEOUT)
                } else {
                    Ok(())
                }
            }
        )
        .unwrap());
        assert_eq!(calls, 2);
        assert_eq!(
            observe(start, ms(12), || start, |_| Err(Status::ERROR_DEVICE_LOST)),
            Err(Status::ERROR_DEVICE_LOST)
        );
    }
}
