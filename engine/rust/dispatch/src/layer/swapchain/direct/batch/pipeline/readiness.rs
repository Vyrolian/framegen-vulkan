// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
use crate::release;

use super::{vk, Duration, Instant, Ordering, Plan, Result, Slots, Status, SLOTS};

pub(in super::super) enum Delivery {
    Show(Slots),
    RealOnly,
    Replace,
}

const MAX_WAIT: Duration = Duration::from_millis(50);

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
    ) -> Result<Delivery> {
        let mut times = self.times;
        let outputs = self.count + 1;
        let released = self.released();
        if self.count > 0 && !self.interval().is_zero() {
            let period = self.budget();
            let deadline = self.arrival + if released { period * 3 } else { period };
            let extension = if released { period } else { Duration::ZERO };
            let ready = self.generated.ready()?;
            let wait = vk::SemaphoreWaitInfo::default()
                .semaphores(std::slice::from_ref(&self.generated.timeline))
                .values(std::slice::from_ref(&ready));
            // SAFETY: the exchange owns this live timeline.
            let running =
                unsafe { device.get_semaphore_counter_value(self.generated.timeline)? } < ready;
            let complete = observe(deadline, extension, Instant::now, |budget| {
                // SAFETY: submitted by the caller before publication. No
                // exchange can retire while a packet is outstanding.
                unsafe { device.wait_semaphores(&wait, budget.as_nanos() as u64) }
            })?;
            if !complete {
                return Ok(Delivery::RealOnly);
            }
            if running {
                self.finished.set(self.source, release::now());
            }

            if released && self.replaceable {
                // One check at batch start. A later source cannot replace
                // a partially displayed batch. The worker consumes in order.
                let next = self.published[(self.set + 1) % SLOTS].load(Ordering::Acquire);
                // SAFETY: a pending successor uses the same live timeline.
                if next > ready
                    && unsafe { device.get_semaphore_counter_value(self.generated.timeline)? }
                        >= next
                {
                    return Ok(Delivery::Replace);
                }
            }

            let shift = Instant::now().saturating_duration_since(times[0]);
            for target in &mut times[..outputs] {
                *target += shift;
            }
        }
        Ok(Delivery::Show(Slots::new(
            times, outputs, released, previous,
        )))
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
