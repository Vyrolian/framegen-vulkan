// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! Startup settings shared by the profile reader and the settings window.
//! Only the selected profile supplies values. No clocks or driver calls here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Tuning {
    pub early_wake: bool,
    pub late_grace: bool,
    pub history: u8,
    pub headroom: u8,
}

impl Tuning {
    pub const DEFAULT: Self = Self {
        early_wake: true,
        late_grace: true,
        history: 8,
        headroom: 8,
    };
    pub const MAX_HISTORY: u8 = 8;
    pub const MAX_HEADROOM: u8 = 20;

    pub fn read(flag: impl Fn(&str) -> Option<bool>, number: impl Fn(&str) -> Option<i64>) -> Self {
        let defaults = Self::DEFAULT;
        Self {
            early_wake: flag("target_early_wake").unwrap_or(defaults.early_wake),
            late_grace: flag("target_late_grace").unwrap_or(defaults.late_grace),
            history: number("target_wake_history")
                .filter(|n| (1..=i64::from(Self::MAX_HISTORY)).contains(n))
                .map_or(defaults.history, |n| n as u8),
            headroom: number("target_reflex_headroom")
                .filter(|n| (0..=i64::from(Self::MAX_HEADROOM)).contains(n))
                .map_or(defaults.headroom, |n| n as u8),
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
