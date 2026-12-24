// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! Proofs with Kani, run by `scripts/dev.sh check-rust-proofs`.
use super::*;

fn ordered(samples: &[f32]) -> bool {
    let mut before = 0.0;
    let mut fine = true;
    for &sample in samples {
        fine &= before < sample && sample < 1.0;
        before = sample;
    }
    fine
}

#[kani::proof]
#[kani::unwind(7)]
fn a_plan_is_ordered_between_the_frames() {
    let samples: [f32; MAX + 1] = kani::any();
    let len: usize = kani::any();
    kani::assume(len <= samples.len());
    match Plan::explicit(&samples[..len]) {
        Ok(plan) => assert!(plan.len() == len && ordered(plan.samples())),
        Err(PlanError::Capacity) => assert!(len > MAX),
        Err(PlanError::InvalidTimestamp) => assert!(!ordered(&samples[..len])),
    }
    let count = kani::any();
    match Plan::fixed(count) {
        Ok(plan) => assert!(plan.len() == count && ordered(plan.samples())),
        Err(_) => assert!(count > MAX),
    }
}
