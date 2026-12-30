// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! Candidate cutoffs and releases. Only completed handoffs may influence this wake.
const WINDOWS: [usize; 9] = [2, 3, 4, 6, 8, 12, 16, 24, 32];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Estimate {
    Peak,
    Second,
    Mean,
    Filtered,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rule {
    Plain,
    GraceOnly,
    Taper(LongHold),
    NoGrace,
    Current,
    Four,
    Fixed100,
    Fraction(u64),
    Floor128,
    Previous(u64),
    Budget {
        window: usize,
        estimate: Estimate,
        reserve: u64,
        share: u64,
        cap: u64,
        previous: u64,
    },
}

/// How much of the existing advance to retain after a missed slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LongHold {
    None,
    Half,
    Full,
}

pub const RELEASES: [Rule; 7] = [
    Rule::Current,
    Rule::Plain,
    Rule::GraceOnly,
    Rule::NoGrace,
    Rule::Taper(LongHold::None),
    Rule::Taper(LongHold::Half),
    Rule::Taper(LongHold::Full),
];

pub fn candidates() -> Vec<Rule> {
    let mut rules = Vec::new();
    for window in 0..WINDOWS.len() {
        for estimate in [
            Estimate::Peak,
            Estimate::Second,
            Estimate::Mean,
            Estimate::Filtered,
        ] {
            for reserve in 8..=15 {
                for share in 1..=8 {
                    // Above this limit the share alone is always tighter.
                    for cap in (2..=16.min(8 * share)).step_by(2) {
                        for previous in [0, 2, 4, 8] {
                            rules.push(Rule::Budget {
                                window,
                                estimate,
                                reserve,
                                share,
                                cap,
                                previous,
                            });
                        }
                    }
                }
            }
        }
    }
    rules
}

#[derive(Default)]
pub struct History {
    shortest: u64,
    typical: u64,
    current: u64,
    four: u64,
    estimates: [[u32; 4]; WINDOWS.len()],
}

impl History {
    pub fn new(past: &[u64], step: u64) -> Self {
        let mut h = Self::default();
        for (i, n) in WINDOWS.into_iter().enumerate() {
            if n > past.len() {
                break;
            }
            let mut sorted = [0; 32];
            let a = &mut sorted[..n];
            a.copy_from_slice(&past[past.len() - n..]);
            a.sort_unstable();
            let limit = a[(n - 1) / 2] + a[n / 2];
            let filtered = &a[..a.partition_point(|v| *v <= limit)];
            let mean = |s: &[u64]| s.iter().sum::<u64>() / s.len() as u64;
            h.estimates[i] = [a[n - 1], a[n - 2], mean(a), mean(filtered)].map(|v| v as u32);
            let extra = a[0].min((step / 16).saturating_sub(a[n - 1])) / 2;
            if n == 4 {
                h.four = extra;
            }
            if n == 8 {
                h.shortest = a[0];
                h.typical = mean(&a[..7]);
                h.current = extra;
            }
        }
        h
    }
}

impl Rule {
    pub fn extra(self, step: u64, count: usize, history: &History, late: u64) -> u64 {
        match self {
            Self::Plain | Self::NoGrace => 0,
            Self::Four if count >= 4 => history.four,
            Self::Four => 0,
            Self::Budget {
                window,
                estimate,
                reserve,
                share,
                cap,
                previous,
            } => {
                if count < WINDOWS[window] {
                    return 0;
                }
                let predicted = u64::from(history.estimates[window][estimate as usize]);
                let room = (step / 16).saturating_sub(predicted * reserve / 8);
                let extra = (room * share / 8).min(step * cap / 1024);
                // A late previous simulation can absorb some of this
                // wake's lateness without stretching motion as much.
                late.checked_div(previous)
                    .map_or(extra, |limit| extra.min(limit))
            }
            Self::Previous(divisor) => (late / divisor).min(step / 64),
            _ if count < 8 => 0,
            Self::Current | Self::GraceOnly | Self::Taper(_) => history.current,
            Self::Fixed100 => 100_000,
            Self::Fraction(divisor) => step / divisor,
            Self::Floor128 => history.current.max(step / 128),
        }
    }

    /// Once the slot is chosen, leave room for the game to reach its
    /// marker. The amount is always bounded by the remaining wait.
    pub fn lead(self, step: u64, h: &History, late: u64, missed: bool, wait: u64) -> u64 {
        let limit = h.shortest.min((step / 16).saturating_sub(late));
        let current = if missed {
            limit.min(wait.saturating_sub(step / 2))
        } else {
            0
        };
        match self {
            Self::Plain | Self::GraceOnly => 0,
            Self::Taper(keep) => {
                if !missed && wait > step / 2 {
                    return 0;
                }
                // Aim for three quarters of the preceding marker's offset.
                // This also permits a partial advance on short waits.
                let by = h.typical.saturating_sub(3 * late / 4).min(limit).min(wait);
                by.max(match keep {
                    LongHold::None => 0,
                    LongHold::Half => current / 2,
                    LongHold::Full => current,
                })
            }
            _ => current,
        }
    }
}

impl std::fmt::Display for Rule {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Budget {
                window,
                estimate,
                reserve,
                share,
                cap,
                previous,
            } => write!(
                f,
                "{estimate:?} n={} reserve={reserve}/8 share={share}/8 cap={cap}/1024 previous_divisor={previous}",
                WINDOWS[*window]
            ),
            other => write!(f, "{other:?}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn release_changes_keep_the_cutoff_and_cannot_spend_the_next_wait() {
        let step = 6_250_000;
        let mut samples = [200_000; 8];
        samples[0] = 2_000_000;
        let h = History::new(&samples, step);
        let keep = Rule::Taper(LongHold::Half);
        assert_eq!(h.typical, 200_000);
        assert_eq!(keep.lead(step, &h, 0, false, step), 0);
        assert_eq!(keep.lead(step, &h, 0, true, 17_000), 17_000);
        assert_eq!(keep.lead(step, &h, 160_000, true, step), 100_000);
        assert_eq!(Rule::Current.lead(step, &h, 160_000, false, 500_000), 0);
        assert_eq!(keep.lead(step, &h, 160_000, false, 500_000), 80_000);
        assert_eq!(Rule::Plain.lead(step, &h, 0, true, step), 0);
        assert_eq!(Rule::GraceOnly.lead(step, &h, 0, true, step), 0);
        for hold in [LongHold::None, LongHold::Half, LongHold::Full] {
            let r = Rule::Taper(hold);
            for h in [&h, &History::new(&[200_000; 8], step)] {
                assert_eq!(r.extra(step, 8, h, 0), Rule::Current.extra(step, 8, h, 0));
                for late in [0, 90_000, step / 16, step] {
                    for wait in [0, 100, step / 2, step] {
                        let by = r.lead(step, h, late, true, wait);
                        assert!(
                            by <= wait
                                && by <= h.shortest
                                && by <= (step / 16).saturating_sub(late)
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn a_near_miss_uses_only_previous_observations() {
        let step = 6_250_000;
        let h = History::new(
            &[
                142_594, 244_721, 141_006, 260_857, 243_847, 160_692, 230_577, 236_643,
            ],
            step,
        );
        assert_eq!(Rule::Current.extra(step, 7, &h, 0), 0);
        assert_eq!(Rule::Current.extra(step, 8, &h, 0), 64_884);
        assert_eq!(Rule::Previous(4).extra(step, 8, &h, 80_000), 20_000);
    }

    #[test]
    fn one_spike_changes_only_the_estimators_that_count_it() {
        let step = 6_250_000;
        let h = History::new(&[200_000, 200_000, 200_000, 900_000], step);
        assert_eq!(h.estimates[2], [900_000, 200_000, 375_000, 200_000]);
        assert_eq!(Rule::Four.extra(step, 4, &h, step), 0);
        let h = History::new(&[200_000; 32], step);
        for rule in candidates() {
            assert_eq!(rule.extra(step, 0, &h, step), 0);
            assert!(rule.extra(step, 32, &h, step) <= step / 64);
        }
    }
}
