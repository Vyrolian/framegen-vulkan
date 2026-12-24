// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! Proofs with Kani, run by `scripts/dev.sh check-rust-proofs`.
//! What the inputs of every policy have in common.
use crate::Time;

/// The clock starts with the system and does not run for a century.
pub const LATEST: u64 = 1 << 61;

pub fn any_up_to(most: u64) -> u64 {
    let value = kani::any();
    kani::assume(value <= most);
    value
}

pub fn any_between(least: i64, most: i64) -> i64 {
    let value = kani::any();
    kani::assume(least <= value && value <= most);
    value
}

pub fn any_time() -> Time {
    Time::from_ns(any_up_to(LATEST))
}

/// Rates that the configuration, a display or a multiplier can give.
pub fn any_rate(least: f64, most: f64) -> f64 {
    let hz = kani::any();
    kani::assume(least <= hz && hz <= most);
    hz
}
