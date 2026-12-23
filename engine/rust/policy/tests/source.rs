// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
use fgvk_policy::source::{RateChange, SourceClock};

const MS: u64 = 1_000_000;
const START: u64 = 10_000 * MS;

#[test]
fn late_source_rebases_without_a_catch_up_burst() {
    let mut clock = SourceClock::default();
    for (arrival, expected, late) in [
        (0, 0, 0),
        (3, 10, 0),
        (20, 20, 0),
        (200, 200, 170),
        (201, 210, 0),
    ] {
        let deadline = clock.schedule(START + arrival * MS, 100., RateChange::Restart);
        assert_eq!(
            (deadline.return_ns, deadline.late_ns),
            (START + expected * MS, late * MS)
        );
    }
    let deadline = clock.schedule(START + 202 * MS, 50., RateChange::PreservePhase);
    assert_eq!(deadline.return_ns, START + 230 * MS);
    let disabled = clock.schedule(START + 203 * MS, 0., RateChange::Restart);
    assert_eq!(disabled.return_ns, START + 203 * MS);
}
