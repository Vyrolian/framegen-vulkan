// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! A saturated FIFO with one replacement per flip, in virtual nanoseconds.
//! No output intervals from the comparison window enter the clock.
use std::collections::VecDeque;

#[derive(Clone, Copy)]
pub(super) struct Clock {
    pub hz: f64,
    pub depth: usize,
    pub dispatch: u64,
    pub initial: u64,
    pub floor: u64,
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Case {
    Timed,
    EarlyCommit,
    NoCorrection,
    NoTimer,
    Smooth,
}

#[derive(Default)]
struct Request {
    target: u64,
    correction: u64,
}

impl Request {
    fn timer(&self) -> u64 {
        self.target.saturating_sub(500_000)
    }
}

impl Clock {
    pub fn period(self) -> u64 {
        (1e9 / self.hz).round() as u64
    }

    /// Fit a constant update cost and the starting estimate to an earlier
    /// smooth segment. Keep the decay rate fixed by the selected refresh.
    pub fn fit(&mut self, training: &[u64]) -> Result<(), String> {
        if training.len() < 3 {
            return Err("at least two training intervals are required".into());
        }
        let decay = 1.0 - 1.0 / (4.0 * self.hz);
        let (mut x, mut sx, mut sy, mut xx, mut xy) = (1., 0., 0., 0., 0.);
        for w in training.windows(2) {
            let y = (w[1] - w[0]) as f64;
            sx += x;
            sy += y;
            xx += x * x;
            xy += x * y;
            x *= decay;
        }
        let n = (training.len() - 1) as f64;
        let scale = (n * xy - sx * sy) / (n * xx - sx * sx);
        let floor = (sy - scale * sx) / n;
        let initial = floor + scale;
        if !(0.0..=initial).contains(&floor) || initial > 3. * self.period() as f64 {
            return Err("training did not fit a decreasing update estimate; select a smooth ramp or use --fit 0".into());
        }
        self.initial = initial.round() as u64;
        self.floor = floor.round() as u64;
        Ok(())
    }

    pub fn run(self, case: Case, count: usize) -> Vec<u64> {
        let tick = self.period();
        let mut pending = VecDeque::new();
        let mut target = 0;
        for _ in 0..self.depth {
            target += tick;
            pending.push_back(Request {
                target,
                correction: 0,
            });
        }
        let mut outstanding = 0;
        let mut estimate = self.initial;
        let mut shown = vec![0];
        for _ in 1..count {
            let previous = *shown.last().unwrap();
            let earliest = previous + tick;
            let expected = earliest.max(previous + estimate);
            let now = previous + self.dispatch;

            // A timed transaction becoming eligible before an update can
            // turn its estimated presentation time into a KMS target. The
            // latest replacement may arrive just after this check.
            let visible = self.depth - usize::from(case != Case::EarlyCommit);
            let promoted = pending.iter().take(visible).any(|p| {
                let at = p.timer();
                at > now && at <= expected
            });
            let retired = pending.pop_front().unwrap();
            let next = match case {
                Case::Smooth => expected,
                Case::NoTimer => earliest,
                _ => retired
                    .timer()
                    .max(if promoted { expected } else { earliest }),
            };
            shown.push(next);

            // Phase the next FIFO request against the last flip. Only
            // compensate whole missed refreshes that are not in flight.
            outstanding -= retired.correction;
            let late = next.saturating_sub(retired.target);
            let correction = match case {
                Case::NoCorrection => 0,
                _ => late.saturating_sub(outstanding) / tick * tick,
            };
            outstanding += correction;
            let lead = (target + correction).saturating_sub(next);
            target = next + (1 + (lead + tick / 4) / tick) * tick;
            pending.push_back(Request { target, correction });

            // Approximate the falling part of Mutter's update estimator,
            // rounded to whole microseconds once per displayed output.
            let delta_us = (estimate - self.floor) as f64 / 1000.;
            let change = (delta_us / (4. * self.hz)).round() as u64;
            estimate = estimate.saturating_sub(change * 1000).max(self.floor);
        }
        shown
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pattern::detect;

    fn steady(gap: u64) -> Clock {
        Clock {
            hz: 170.,
            depth: 4,
            dispatch: 150_000,
            initial: gap,
            floor: gap,
        }
    }

    #[test]
    fn feedback_generates_distinct_cycles_without_a_trace() {
        for (budget, cycle) in [(8_250_000, "7x"), (7_600_000, "8x")] {
            let c = steady(budget);
            let times = c.run(Case::Timed, 240);
            assert!(detect(&times[100..], c.period()).starts_with(cycle));
            for case in [
                Case::Smooth,
                Case::NoTimer,
                Case::EarlyCommit,
                Case::NoCorrection,
            ] {
                assert_eq!(detect(&c.run(case, 240)[100..], c.period()), "-");
            }
        }
    }

    #[test]
    fn a_smooth_prefix_predicts_two_cycles_without_any_future_intervals() {
        let reference = Clock {
            floor: 3_900_000,
            ..steady(11_400_000)
        };
        let training = reference.run(Case::Smooth, 201);
        let mut clock = steady(6_000_000);
        assert!(clock.fit(&training[..1]).is_err());
        clock.fit(&training).unwrap();
        let prediction = clock.run(Case::Timed, 880);
        let cycles = detect(&prediction[200..], clock.period());
        assert!(
            cycles.starts_with("7x") && cycles.contains(", 8x"),
            "{cycles}"
        );
    }

    #[test]
    fn feedback_never_outruns_scanout() {
        for depth in 1..=12 {
            let c = Clock {
                depth,
                floor: 3_900_000,
                ..steady(11_400_000)
            };
            for case in [Case::EarlyCommit, Case::Timed] {
                let times = c.run(case, 1200);
                assert!(times.windows(2).all(|w| w[1] - w[0] >= c.period()));
            }
        }
    }
}
