// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
use fgvk_policy::*;
mod common;

const FULL: usize = 4;

/// The empty plan submits history only. None is a bypassed source.
fn warm_up(state: &mut Ordered, now: u64, request: Plan) {
    for _ in 0..3 {
        assert_eq!(state.streaming_plan(now, request), Some(Plan::default()));
        state.history_submitted();
    }
}

#[test]
fn cpp_policy_parity() {
    let output = common::reference("reference").output().unwrap();
    assert!(output.status.success());
    let rows = String::from_utf8(output.stdout).unwrap();
    let mut recovery = Ordered::default();
    let mut now = 0;
    let mut counts = [0; 2];
    for row in rows.lines() {
        let (case, data) = row.split_once(' ').unwrap();
        let fields: Vec<i64> = data
            .split_whitespace()
            .map(|s| s.parse().unwrap())
            .collect();
        match (case, fields.as_slice()) {
            ("plan", &[count, explicit, ref expected @ ..]) => {
                counts[0] += 1;
                let plan = if explicit == 1 {
                    Plan::explicit(&[0.03, 0.2, 0.76, 0.91][..count as usize])
                } else {
                    Plan::fixed(count as usize)
                }
                .unwrap();
                assert!(
                    plan.samples()
                        .iter()
                        .map(|t| i64::from(t.to_bits()))
                        .eq(expected.iter().copied()),
                    "{row}"
                );
            }
            ("retry", &[delay, bypass, warm, pending]) => {
                let request = Plan::fixed(FULL).unwrap();
                // Every other attempt fails its probe. The tenth follows a
                // probe that succeeded, so it starts from the first delay.
                if counts[1] == 9 {
                    recovery.transport_succeeded();
                    assert_eq!(recovery.streaming_plan(now, request), Some(request));
                }
                recovery.transport_failed(now);
                counts[1] += 1;
                now += delay as u64;
                assert_eq!((bypass, warm, pending), (1, 1, 1), "{row}");
                assert_eq!(recovery.streaming_plan(now - 1, request), None, "{row}");
                warm_up(&mut recovery, now, request);
                let probe = recovery.streaming_plan(now, request).unwrap();
                assert_eq!(probe.samples(), &[0.5], "{row}");
            }
            _ => panic!("unexpected reference output {row}"),
        }
    }
    assert_eq!(counts, [10, 10]);
}

#[test]
fn timestamps_are_validated() {
    for sample in [
        0.0,
        -0.0,
        -0.1,
        1.0,
        f32::NAN,
        f32::INFINITY,
        f32::NEG_INFINITY,
    ] {
        assert_eq!(Plan::explicit(&[sample]), Err(PlanError::InvalidTimestamp));
    }
    for pair in [[0.4, 0.4], [0.7, 0.6]] {
        assert_eq!(Plan::explicit(&pair), Err(PlanError::InvalidTimestamp));
    }
    assert_eq!(Plan::fixed(usize::MAX), Err(PlanError::Capacity));
    assert_eq!(Plan::explicit(&[0.1; 5]), Err(PlanError::Capacity));
}

#[test]
fn retry_deadlines_are_inclusive_and_restart_at_probe_completion() {
    let full = Plan::fixed(FULL).unwrap();
    let mut state = Ordered::default();
    let mut failure = 4;
    state.transport_failed(failure);
    for ms in [250, 500, 1000, 2000, 5000, 15000, 30000, 30000] {
        let deadline = failure + ms * 1_000_000;
        assert_eq!(state.streaming_plan(deadline - 1, full), None);
        warm_up(&mut state, deadline, full);
        // A request for nothing leaves the probe pending.
        assert_eq!(
            state.streaming_plan(deadline, Plan::default()),
            Some(Plan::default())
        );
        let probe = state.streaming_plan(deadline, full).unwrap();
        assert_eq!(probe.samples(), &[0.5]);
        failure = deadline + 55;
        state.transport_failed(failure);
    }
}

#[test]
fn warmup_counts_completed_history_and_restarts_only_on_interruption() {
    let full = Plan::fixed(FULL).unwrap();
    let mut state = Ordered::default();
    state.request_warmup(false);
    state.history_submitted();
    state.request_warmup(true);
    for _ in 0..3 {
        state.request_warmup(false);
        for _ in 0..2 {
            assert_eq!(state.streaming_plan(0, full), Some(Plan::default()));
        }
        state.history_submitted();
    }
    assert_eq!(state.streaming_plan(0, full), Some(full));
}
