// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
use fgvk_policy::*;

const TIGHT: Pool = Pool {
    minimum: 3,
    returned: 2,
};
const ROOM: Pool = Pool {
    minimum: 3,
    returned: 8,
};

fn full() -> Plan {
    Plan::fixed(4).unwrap()
}

#[test]
fn timestamps_are_validated_before_admission() {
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
    assert_eq!(full().admit(5), Err(PlanError::ExcessAdmission));
    let custom = Plan::explicit(&[0.1, 0.5, 0.6, 0.7]).unwrap();
    assert_eq!(custom.admit(4).unwrap(), custom);
    assert_eq!(custom.admit(2).unwrap().samples(), &[1.0 / 3.0, 2.0 / 3.0]);
    assert_eq!(custom.admit(0).unwrap(), Plan::default());
}

#[derive(Debug, PartialEq)]
struct Lease(usize);

#[test]
fn partial_admission_preserves_ownership_and_pressure() {
    let mut state = Ordered::default();
    for admitted in 0..=4 {
        let Decision::Acquire(token) = state.begin(0, full(), TIGHT, None) else {
            panic!()
        };
        let mut calls = 0;
        let outcome = token
            .acquire(|slot, timeout| {
                calls += 1;
                assert_eq!(timeout, 0);
                Ok::<_, ()>(if slot == admitted {
                    Attempt::Unavailable { at_ns: 1 }
                } else {
                    Attempt::Acquired(Lease(slot))
                })
            })
            .unwrap();
        assert_eq!(calls, (admitted + 1).min(4));
        assert_eq!(state.can_prepare(ROOM, full()), admitted == 4);
        match outcome {
            Admitted::History => assert_eq!(admitted, 0),
            Admitted::Generate(batch) => {
                assert_ne!(admitted, 0);
                let (_, images) = batch
                    .schedule(Wait::Application(()), |samples| {
                        assert_eq!(samples, Plan::fixed(admitted).unwrap().samples());
                        Ok::<_, ()>(())
                    })
                    .unwrap();
                assert!(images.into_images().eq((0..admitted).map(Lease)));
            }
            Admitted::Native => panic!("ordinary pressure must not drain"),
        }
    }
}

#[test]
fn error_returns_prior_leases() {
    let mut state = Ordered::default();
    let Decision::Acquire(token) = state.begin(0, full(), TIGHT, None) else {
        panic!()
    };
    let error = token
        .acquire(|i, _| match i {
            2 => Err("lost"),
            _ => Ok(Attempt::Acquired(Lease(i))),
        })
        .unwrap_err();
    assert_eq!(error.cause, "lost");
    assert!(error.retire.into_images().eq([Lease(0), Lease(1)]));
}

#[test]
fn failure_preserves_the_remaining_wait_and_retirement_obligation() {
    for attached in [true, false] {
        let mut state = Ordered::default();
        let wait = || {
            if attached {
                Wait::PostCopy(Lease(8))
            } else {
                Wait::Application(Lease(7))
            }
        };
        let Decision::Acquire(token) = state.begin(0, full(), TIGHT, None) else {
            panic!()
        };
        let Admitted::Generate(batch) = token
            .acquire(|i, _| Ok::<_, ()>(Attempt::Acquired(Lease(i))))
            .unwrap()
        else {
            panic!()
        };
        let error = batch.schedule(wait(), |_| Err("backend")).unwrap_err();
        assert_eq!(error.wait, wait());
        assert!(error.destination.into_images().eq((0..4).map(Lease)));
        let Decision::Deliver(batch) = state.begin(1, full(), ROOM, None) else {
            panic!()
        };
        let error = batch.schedule(wait(), |_| Err("backend")).unwrap_err();
        assert_eq!(error.wait, wait());
        assert_eq!(error.cause, "backend");
    }
}

#[test]
fn retry_deadlines_are_inclusive_and_restart_at_probe_completion() {
    let mut state = Ordered::default();
    let mut failure = 4;
    state.transport_failed(failure);
    for ms in [250, 500, 1000, 2000, 5000, 15000, 30000, 30000] {
        let deadline = failure + ms * 1_000_000;
        assert!(matches!(
            state.begin(deadline - 1, full(), ROOM, None),
            Decision::Native
        ));
        for _ in 0..3 {
            assert!(matches!(
                state.begin(deadline, full(), ROOM, None),
                Decision::History
            ));
            state.history_submitted();
        }
        assert!(matches!(
            state.begin(deadline, Plan::default(), ROOM, None),
            Decision::History
        ));
        let Decision::Acquire(probe) = state.begin(deadline, full(), ROOM, Some(55)) else {
            panic!()
        };
        assert_eq!(probe.request().samples(), &[0.5]);
        failure = deadline + 55;
        let outcome = probe
            .acquire(|i, timeout| {
                assert_eq!((i, timeout), (0, 55));
                Ok::<Attempt<Lease>, ()>(Attempt::Unavailable { at_ns: failure })
            })
            .unwrap();
        assert!(matches!(outcome, Admitted::Native));
    }
}

#[test]
fn warmup_counts_completed_history_and_restarts_only_on_interruption() {
    let mut state = Ordered::default();
    state.request_warmup(false);
    state.history_submitted();
    state.request_warmup(true);
    for _ in 0..3 {
        state.request_warmup(false);
        for _ in 0..2 {
            assert!(matches!(
                state.begin(0, full(), ROOM, None),
                Decision::History
            ));
        }
        state.history_submitted();
    }
    assert!(matches!(
        state.begin(0, full(), ROOM, None),
        Decision::Deliver(_)
    ));
}

#[test]
fn recreation_permission_is_spent_for_the_swapchain_lifetime() {
    let mut state = Ordered::default();
    state.arm_recreation();
    state.transport_succeeded();
    state.transport_failed(0);
    assert!(!state.take_recreation());
    state.reset_recovery();
    for expected in [true, false] {
        state.arm_recreation();
        assert!(!state.take_recreation());
        state.transport_failed(1);
        assert_eq!(state.take_recreation(), expected);
        assert!(!state.take_recreation());
        state.reset_recovery();
    }
}

#[test]
fn acquiring_a_probe_does_not_end_recovery() {
    let mut state = Ordered::default();
    state.transport_failed(0);
    let deadline = 250_000_000;
    for _ in 0..3 {
        assert!(matches!(
            state.begin(deadline, full(), ROOM, None),
            Decision::History
        ));
        state.history_submitted();
    }
    let Decision::Acquire(token) = state.begin(deadline, full(), ROOM, None) else {
        panic!()
    };
    let Admitted::Generate(batch) = token
        .acquire(|_, _| Ok::<_, ()>(Attempt::Acquired(Lease(1))))
        .unwrap()
    else {
        panic!()
    };
    let fallback = batch
        .schedule(Wait::PostCopy(Lease(2)), |_| Err("backend"))
        .unwrap_err();
    assert!(fallback.destination.into_images().eq([Lease(1)]));
    let Decision::Acquire(retry) = state.begin(deadline + 1, full(), ROOM, None) else {
        panic!()
    };
    assert_eq!(retry.request().samples(), &[0.5]);
}
