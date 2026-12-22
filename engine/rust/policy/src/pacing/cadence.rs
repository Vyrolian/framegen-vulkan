// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
use super::{Observation, Phase, MAX_OUTPUTS};
use core::mem::take;

pub(super) const WINDOW: usize = 8;

#[derive(Default)]
pub(super) struct Waits {
    pub total: u64,
    pub acquire: u64,
    pub completion: bool,
}

#[derive(Default)]
struct Window {
    elapsed: [u64; WINDOW],
    work: [u64; WINDOW],
    count: usize,
    detached: usize,
}

fn median(mut times: [u64; WINDOW]) -> u64 {
    times.sort_unstable();
    (times[WINDOW / 2 - 1] + times[WINDOW / 2]) / 2
}

#[derive(Default)]
struct Baseline {
    work: u64,
    elapsed: u64,
}

#[derive(Default)]
pub(super) struct Cap {
    pub owns: bool,
    used: bool,
    run: usize,
}

impl Cap {
    fn advance(&mut self) {
        self.run = if take(&mut self.used) {
            (self.run + 1).min(WINDOW)
        } else {
            0
        };
    }
}

#[derive(Default)]
pub(super) struct Cadence {
    pub at: Option<u64>,
    pub waits: Waits,
    pub detached: bool,
    pub period: u64,
    pub cap: Cap,
    pub interrupted: bool,
    pub qualified: bool,
    released: bool,
    slower_mean: Option<u64>,
    baseline: Baseline,
    window: Window,
    faster: usize,
    slower: usize,
}

impl Cadence {
    pub fn used_cap(&mut self) {
        if self.at.is_some() {
            self.cap.used = true;
            if !self.qualified || self.cap.run + 1 >= WINDOW {
                self.cap.owns = true;
            }
        }
    }

    pub fn observe(
        &mut self,
        now: u64,
        observation: Observation,
        cap_period: Option<u64>,
        phase: &mut Phase,
    ) {
        if observation == Observation::Inactive {
            *self = Self::default();
            if matches!(phase, Phase::Detached(_)) {
                *phase = Phase::Idle;
            }
            return;
        }
        let released = observation == Observation::Released;
        if released != self.released {
            *self = Self {
                released,
                ..Self::default()
            };
        }
        let waits = take(&mut self.waits);
        self.cap.advance();
        self.interrupted = false;
        let Some(previous) = self.at.replace(now) else {
            return;
        };
        let elapsed = now.saturating_sub(previous);
        if !(1..=250_000_000).contains(&elapsed) {
            self.interrupted = true;
            self.reset_measurements();
            self.cap.run = 0;
            if released {
                self.period = 0;
                self.slower_mean = None;
                self.qualified = false;
            }
            return;
        }
        match observation {
            Observation::Released => self.released_interval(elapsed),
            Observation::Direct { outputs } => {
                self.direct_interval(elapsed, waits, outputs, cap_period, phase)
            }
            Observation::Inactive => unreachable!(),
        }
    }

    fn reset_measurements(&mut self) {
        self.baseline = Baseline::default();
        self.window.count = 0;
        self.window.detached = 0;
        self.slower = 0;
        self.faster = 0;
    }

    fn released_interval(&mut self, elapsed: u64) {
        self.window.elapsed[self.window.count] = elapsed;
        self.window.count += 1;
        if self.window.count < WINDOW {
            return;
        }
        self.window.count = 0;
        let mean = self.window.elapsed.iter().sum::<u64>() / WINDOW as u64;
        if self.qualified && self.period > 0 && mean > self.period + self.period / 16 {
            if let Some(earlier) = self.slower_mean.replace(mean) {
                self.period = earlier.min(mean);
            }
        } else {
            self.period = mean;
            self.slower_mean = None;
        }
        self.qualified = true;
    }

    fn direct_interval(
        &mut self,
        elapsed: u64,
        waits: Waits,
        outputs: usize,
        cap_period: Option<u64>,
        phase: &mut Phase,
    ) {
        let work = elapsed.saturating_sub(waits.total);
        let detached = self.detached && !waits.completion;
        if self.period > 0 && !self.retain_estimate(elapsed, &waits, outputs, cap_period, phase) {
            return;
        }
        self.window.work[self.window.count] = if waits.total > 0 { work } else { 0 };
        self.window.elapsed[self.window.count] = elapsed;
        self.window.detached += usize::from(detached);
        self.window.count += 1;
        if self.window.count == WINDOW {
            let measured = median(self.window.elapsed);
            self.period = if self.window.detached == WINDOW || self.period == 0 {
                measured
            } else {
                self.period.min(measured)
            };
            self.qualified = true;
            if self.faster == 0 && self.slower == 0 {
                self.baseline = if self.window.work.contains(&0) {
                    Baseline::default()
                } else {
                    Baseline {
                        work: median(self.window.work),
                        elapsed: measured,
                    }
                };
            }
            self.window.count = 0;
            self.window.detached = 0;
        }
    }

    /// Return false when this interval interrupted the stream or exhausted
    /// the old estimate. That interval cannot seed the next training window.
    fn retain_estimate(
        &mut self,
        elapsed: u64,
        waits: &Waits,
        outputs: usize,
        cap_period: Option<u64>,
        phase: &mut Phase,
    ) -> bool {
        let work = elapsed.saturating_sub(waits.total);
        let detached = self.detached && !waits.completion;
        if elapsed > 2 * self.period {
            let slow = self.slower + 1;
            self.interrupted = true;
            self.reset_measurements();
            self.cap.run = 0;
            if slow >= WINDOW {
                self.period = 0;
                self.cap.owns = false;
            } else {
                self.slower = slow;
            }
            return false;
        }
        let margin = self.period / (8 * outputs.clamp(2, MAX_OUTPUTS)) as u64;
        // Measured host joins can hide accelerating work behind our own phase.
        let blocked = matches!(phase, Phase::Detached(p) if p.hold > margin)
            && waits.acquire > margin
            && self.baseline.work > margin
            && elapsed <= self.baseline.elapsed + margin
            && work + margin <= self.baseline.work;
        let faster_work = waits.total > 0
            && self.baseline.work > margin
            && elapsed + margin <= self.baseline.elapsed
            && work + margin <= self.baseline.work;
        if elapsed + margin <= self.period || faster_work || blocked {
            self.faster += 1;
            let threshold = if detached && !blocked && elapsed > self.period - self.period / 4 {
                4
            } else {
                2
            };
            if self.faster >= threshold {
                if !detached {
                    self.period = 0;
                    self.reset_measurements();
                    return false;
                }
                if blocked {
                    if let Phase::Detached(p) = phase {
                        p.suppress = WINDOW * 2;
                    }
                }
                self.period = self.period.min(elapsed);
                self.faster = 0;
            }
        } else {
            self.faster = 0;
        }
        // A nonbinding cap can be faster than the current game estimate.
        let reference = if self.cap.owns {
            self.period.min(cap_period.unwrap_or(self.period))
        } else {
            self.period
        };
        let slow = if detached {
            self.cap.owns && self.cap.run == 0 && elapsed > reference + margin
        } else {
            work > reference
                || (waits.total > 0
                    && self.baseline.work > 0
                    && elapsed >= self.baseline.elapsed + margin
                    && work >= self.baseline.work + margin)
        };
        if slow {
            self.slower += 1;
            if self.slower == WINDOW {
                self.cap.owns = false;
                self.slower = 0;
                if !detached {
                    self.period = 0;
                    self.reset_measurements();
                    return false;
                }
            }
        } else {
            self.slower = 0;
        }

        true
    }
}
