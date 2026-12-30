// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! Startup settings shared by the profile reader and the settings window.
//! Only the selected profile supplies values. No clocks or driver calls here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Tuning {
    pub cadence_history: u8,
    /// Zero disables midpoint correction.
    pub midpoint_history: u8,
    pub early_wake: bool,
    pub late_grace: bool,
    pub history: u8,
    pub headroom: u8,
}

impl Tuning {
    pub const DEFAULT: Self = Self {
        cadence_history: Self::MAX_SAMPLES,
        midpoint_history: Self::MAX_SAMPLES,
        early_wake: true,
        late_grace: true,
        history: 8,
        headroom: 8,
    };
    pub const MAX_SAMPLES: u8 = 4;
    pub const MAX_HISTORY: u8 = 8;
    pub const MAX_HEADROOM: u8 = 20;

    pub fn read(flag: impl Fn(&str) -> Option<bool>, number: impl Fn(&str) -> Option<i64>) -> Self {
        let defaults = Self::DEFAULT;
        let bounded = |key: &str, min: u8, max: u8, default: u8| {
            number(key)
                .and_then(|n| u8::try_from(n).ok())
                .filter(|n| (min..=max).contains(n))
                .unwrap_or(default)
        };
        Self {
            cadence_history: bounded(
                "cadence_history",
                1,
                Self::MAX_SAMPLES,
                defaults.cadence_history,
            ),
            midpoint_history: bounded(
                "midpoint_history",
                0,
                Self::MAX_SAMPLES,
                defaults.midpoint_history,
            ),
            early_wake: flag("target_early_wake").unwrap_or(defaults.early_wake),
            late_grace: flag("target_late_grace").unwrap_or(defaults.late_grace),
            history: bounded(
                "target_wake_history",
                1,
                Self::MAX_HISTORY,
                defaults.history,
            ),
            headroom: bounded(
                "target_reflex_headroom",
                0,
                Self::MAX_HEADROOM,
                defaults.headroom,
            ),
        }
    }
}

impl Default for Tuning {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// Match a profile or GPU without putting its name in live diagnostics.
pub fn name_id(name: &str) -> u64 {
    name.bytes().fold(0xcbf29ce484222325, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x100000001b3)
    })
}
