// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! Proofs with Kani, run by `scripts/dev.sh check-rust-proofs`.
use super::*;
use crate::proofs::{any_time, any_up_to};

fn any_required(_: f64, _: usize, _: u8, _: bool) -> usize {
    any_multiplier()
}

fn any_multiplier() -> usize {
    LEAST + any_up_to((MOST - LEAST) as u64) as usize
}

impl Lowest {
    pub(crate) fn at_divisor(target: f64, multiplier: usize) -> Self {
        Self {
            multiplier,
            target,
            previous: Some(Time::ZERO),
            ..Self::default()
        }
    }
}

fn fine(l: &Lowest) -> bool {
    (LEAST..=MOST).contains(&l.multiplier)
        && (LEAST..=MOST).contains(&l.candidate)
        && l.window.count < WINDOW
        && l.window.work <= l.window.count as u64 * PAUSE
        && l.window.measured <= l.window.count
        && l.window.measured_work <= l.window.work
        && l.recovery.count < WINDOW
        && l.recovery.divisor <= MOST
        && l.consecutive < Rule::Confirm.spec().2
        && l.missing < Rule::Confirm.spec().2
        && l.change.is_none_or(|c| (LEAST..=MOST).contains(&c.from))
}

/// Even unknown measurements cannot exceed capacity or defeat the user's cap.
#[kani::proof]
#[kani::solver(kissat)]
#[kani::unwind(7)]
#[kani::stub(required, any_required)]
fn the_multiplier_stays_between_two_and_five() {
    let count = any_up_to(WINDOW as u64 - 1) as usize;
    let work = any_up_to(count as u64 * PAUSE);
    let mut lowest = Lowest {
        multiplier: any_multiplier(),
        target: any_up_to(1000) as f64,
        previous: kani::any::<bool>().then(any_time),
        window: Window {
            count,
            work,
            measured: any_up_to(count as u64) as usize,
            measured_work: any_up_to(work),
        },
        recovery: Recovery {
            count: any_up_to(WINDOW as u64 - 1) as usize,
            divisor: any_multiplier(),
        },
        variable: kani::any(),
        missing: any_up_to(u64::from(Rule::Confirm.spec().2 - 1)) as u8,
        candidate: any_multiplier(),
        consecutive: any_up_to(u64::from(Rule::Confirm.spec().2 - 1)) as u8,
        change: kani::any::<bool>().then(|| Change {
            from: any_multiplier(),
            deficit: kani::any(),
        }),
        rejected: kani::any::<bool>().then(any_multiplier),
    };
    let target = 1.0 + any_up_to(999) as f64;
    let user = any_up_to(1000) as u32;
    let mut rules = Rules::DEFAULT;
    rules.set(Rule::Confirm, kani::any());
    rules.set(Rule::Multiplier, kani::any());
    let got = lowest.measured(any_time(), target, user, kani::any(), &rules);
    assert!(fine(&lowest) && got == lowest.multiplier);
    let minimum = whole_divisor(target, user).unwrap_or(MOST).max(LEAST);
    assert!(got >= minimum);
}
