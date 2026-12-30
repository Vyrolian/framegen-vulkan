// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Refresh sources for the automatic cap. They bound output, never GPU load.
use crate::source::RateChange;

/// Every source passes this range. Anything outside it is unknown.
pub fn in_range(hz: f64) -> Option<f64> {
    (20.0..=1000.0).contains(&hz).then_some(hz)
}

/// wp_presentation reports zero for an unknown or variable refresh.
pub fn from_period_ns(ns: u32) -> Option<f64> {
    if ns == 0 {
        return None;
    }
    in_range(1e9 / f64::from(ns))
}

/// wl_output reports its current mode in mHz, with zero for unknown.
pub fn from_millihertz(mhz: u32) -> Option<f64> {
    in_range(f64::from(mhz) / 1000.0)
}

/// Dot clock over total pixels. Interlaced modes scan two fields per frame
/// and doublescan repeats each line.
pub fn from_mode(clock_hz: u32, htotal: u16, vtotal: u16, interlaced: bool, double: bool) -> f64 {
    if clock_hz == 0 || htotal == 0 || vtotal == 0 {
        return 0.0;
    }
    let hz = f64::from(clock_hz) / (f64::from(htotal) * f64::from(vtotal));
    hz * if interlaced { 2.0 } else { 1.0 } / if double { 2.0 } else { 1.0 }
}

/// Whether this present asks the compositor for feedback.
pub fn feedback_due(presents: u64, known: bool) -> bool {
    presents.is_multiple_of(if known { 240 } else { 8 })
}

/// Whether this present reads the refresh again.
pub fn query_due(presents: u64, known: bool) -> bool {
    if known {
        presents >= 64 && presents.is_multiple_of(240)
    } else {
        presents < 64 || presents.is_multiple_of(8)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Cap {
    pub fps: f64,
    pub automatic: bool,
    /// Moving between automatic values keeps the source boundary. A restart
    /// would grant a free frame and deepen the GPU queue.
    pub change: RateChange,
}

/// What bounds the source.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Output {
    /// The least outputs that every source brings.
    pub per_source: usize,
    /// Outputs per second, in addition to the refresh.
    pub target: Option<f64>,
}

/// The effective source cap and whether the last one was automatic.
#[derive(Default)]
pub struct AutoCap {
    presents: u64,
    refresh: Option<f64>,
    applied: bool,
    target_user: Option<u32>,
}

impl AutoCap {
    /// `eligible` requires active generation on the output worker. A user
    /// cap at or below refresh / multiplier wins.
    pub fn step(
        &mut self,
        user: u32,
        output: Output,
        eligible: bool,
        refresh: impl FnOnce() -> Option<f64>,
    ) -> Cap {
        if query_due(self.presents, self.refresh.is_some()) {
            let next = refresh();
            // A rounded period can alternate by a nanosecond. Keep the
            // slower of the two so the target and its history stay stable.
            let period = |hz: f64| (1e9 / hz + 0.5) as u64;
            self.refresh = match (self.refresh, next) {
                (Some(old), Some(new))
                    if output.target.is_some()
                        && old != new
                        && period(old).abs_diff(period(new)) <= 1 =>
                {
                    Some(old.min(new))
                }
                _ => next,
            };
        }
        self.presents += 1;
        let same_target_cap = eligible && output.target.is_some() && self.target_user == Some(user);
        self.target_user = (eligible && output.target.is_some()).then_some(user);
        let user = f64::from(user);
        let shown = match (self.refresh, output.target) {
            (Some(hz), Some(target)) => Some(hz.min(target)),
            (Some(hz), None) => (output.per_source >= 2).then_some(hz),
            (None, target) => target,
        };
        let ceiling = shown.map(|fps| fps / output.per_source as f64);
        let ceiling = ceiling
            .filter(|_| eligible)
            .filter(|&ceiling| user <= 0.0 || user > ceiling);
        let automatic = ceiling.is_some();
        // A trial can cross the unchanged user limit in either direction.
        // Restarting the source clock there grants an extra early frame.
        let change = if automatic && self.applied || same_target_cap && automatic != self.applied {
            RateChange::PreservePhase
        } else {
            RateChange::Restart
        };
        self.applied = automatic;
        Cap {
            fps: ceiling.unwrap_or(user),
            automatic,
            change,
        }
    }

    pub fn refresh(&self) -> Option<f64> {
        self.refresh
    }
}

#[cfg(kani)]
mod proofs;

#[cfg(test)]
mod tests {
    use super::*;

    fn fixed(per_source: usize) -> Output {
        Output {
            per_source,
            target: None,
        }
    }

    fn target(fps: f64) -> Output {
        Output {
            per_source: 1,
            target: Some(fps),
        }
    }

    #[test]
    fn adjacent_nanosecond_reports_settle_without_masking_a_mode_change() {
        let mut cap = AutoCap::default();
        let mut step = |ns| cap.step(0, target(180.), true, || from_period_ns(ns)).fps;
        for i in 0..1200 {
            let result = step(5_882_352 + (i / 240) % 2);
            if i >= 240 {
                assert_eq!(result, from_period_ns(5_882_353).unwrap());
            }
        }
        assert_eq!(step(6_944_444), from_period_ns(6_944_444).unwrap());
    }

    #[test]
    fn sources_reject_unknown_and_implausible_rates() {
        assert_eq!(from_period_ns(0), None);
        assert_eq!(from_period_ns(1), None);
        assert_eq!(from_period_ns(4_000_000), Some(250.0));
        assert_eq!(from_millihertz(165_000), Some(165.0));
        assert_eq!(from_millihertz(19_999), None);
        assert_eq!(from_mode(148_500_000, 2200, 1125, false, false), 60.0);
        assert_eq!(from_mode(148_500_000, 2200, 1125, true, false), 120.0);
        assert_eq!(from_mode(148_500_000, 2200, 1125, false, true), 30.0);
        assert_eq!(from_mode(0, 2200, 1125, false, false), 0.0);
    }

    #[test]
    fn a_binding_user_cap_wins_and_a_loose_one_does_not() {
        let mut cap = AutoCap::default();
        let hz = || Some(240.0);
        assert_eq!(cap.step(0, fixed(2), true, hz).fps, 120.0);
        assert_eq!(cap.step(60, fixed(2), true, hz).fps, 60.0);
        assert_eq!(cap.step(120, fixed(2), true, hz).fps, 120.0);
        assert!(!cap.step(120, fixed(2), true, hz).automatic);
        assert_eq!(cap.step(200, fixed(2), true, hz).fps, 120.0);
        assert_eq!(cap.step(0, fixed(4), true, hz).fps, 60.0);
        // Generation off, or no output worker, leaves the user's value.
        assert_eq!(cap.step(200, fixed(2), false, hz).fps, 200.0);
        assert_eq!(cap.step(0, fixed(2), false, hz).fps, 0.0);
        assert_eq!(AutoCap::default().step(0, fixed(2), true, || None).fps, 0.0);
    }

    #[test]
    fn only_consecutive_automatic_caps_preserve_the_source_phase() {
        let mut cap = AutoCap::default();
        let hz = || Some(240.0);
        assert_eq!(cap.step(0, fixed(2), true, hz).change, RateChange::Restart);
        assert_eq!(
            cap.step(0, fixed(3), true, hz).change,
            RateChange::PreservePhase
        );
        assert_eq!(cap.step(30, fixed(3), true, hz).change, RateChange::Restart);
        assert_eq!(cap.step(0, fixed(3), true, hz).change, RateChange::Restart);
    }

    #[test]
    fn a_known_rate_is_read_rarely_and_can_become_unknown() {
        let mut cap = AutoCap::default();
        let mut reads = 0;
        for present in 0..481u64 {
            let _ = cap.step(0, fixed(2), true, || {
                reads += 1;
                (present < 480).then_some(240.0)
            });
        }
        assert_eq!(reads, 3);
        assert_eq!(cap.refresh(), None);
    }

    #[test]
    fn a_target_caps_the_source_at_the_shown_rate() {
        let mut cap = AutoCap::default();
        let hz = || Some(165.0);
        assert_eq!(cap.step(0, target(144.0), true, hz).fps, 144.0);
        assert_eq!(cap.step(0, target(240.0), true, hz).fps, 165.0);
        assert_eq!(cap.step(72, target(144.0), true, hz).fps, 72.0);
        assert_eq!(cap.step(0, target(144.0), false, hz).fps, 0.0);
        // A fixed multiplier stays below the target as well.
        let both = Output {
            per_source: 2,
            target: Some(144.0),
        };
        assert_eq!(cap.step(0, both, true, hz).fps, 72.0);
        let unknown = AutoCap::default().step(0, target(144.0), true, || None);
        assert_eq!(unknown.fps, 144.0);
    }
}
