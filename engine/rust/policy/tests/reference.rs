// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
use fgvk_policy::*;
use std::{path::Path, process::Command};

#[test]
fn cpp_policy_parity() {
    let exe = Path::new(env!("CARGO_TARGET_TMPDIR")).join("reference");
    let status = Command::new(std::env::var_os("CXX").unwrap_or_else(|| "c++".into()))
        .args([
            "-std=c++20",
            "-I../../fgvk-render/src",
            "tests/reference.cpp",
            "-o",
        ])
        .arg(&exe)
        .status()
        .unwrap();
    assert!(status.success());
    let output = Command::new(exe).output().unwrap();
    assert!(output.status.success());
    let rows = String::from_utf8(output.stdout).unwrap();
    let mut recovery = Ordered::default();
    let mut now = 0;
    let mut counts = [0; 3];
    for row in rows.lines() {
        let (case, data) = row.split_once(' ').unwrap();
        let fields: Vec<i64> = data
            .split_whitespace()
            .map(|s| s.parse().unwrap())
            .collect();
        match (case, fields.as_slice()) {
            ("plan", &[count, explicit, admitted, ref expected @ ..]) => {
                counts[0] += 1;
                let plan = if explicit == 1 {
                    Plan::explicit(&[0.03, 0.2, 0.76, 0.91][..count as usize])
                } else {
                    Plan::fixed(count as usize)
                }
                .unwrap();
                let actual = plan.admit(admitted as usize).unwrap();
                assert!(
                    actual
                        .samples()
                        .iter()
                        .map(|t| i64::from(t.to_bits()))
                        .eq(expected.iter().copied()),
                    "{row}"
                );
            }
            (
                "pool",
                &[minimum, returned, count, configured, elapsed, early, poll, timeout, probe],
            ) => {
                counts[1] += 1;
                let pool = Pool {
                    minimum: minimum as u32,
                    returned: returned as u32,
                };
                let request = Plan::fixed(count as usize).unwrap();
                let budget = u64::try_from(configured).ok();
                let mut state = Ordered::default();
                assert_eq!(state.can_prepare(pool, request), early == 1, "{row}");
                match state.begin(0, request, pool, budget) {
                    Decision::Acquire(token) => {
                        assert_eq!(poll, 1, "{row}");
                        assert_eq!(token.timeout_ns(), 0, "{row}");
                    }
                    Decision::Deliver(batch) => {
                        assert_eq!(poll, 0, "{row}");
                        let (_, limit) = batch
                            .schedule(Wait::Application(()), |_| Ok::<_, ()>(()))
                            .unwrap();
                        let expected = u64::try_from(timeout).ok();
                        assert_eq!(
                            limit.next_timeout_ns(elapsed as u64, false),
                            expected,
                            "{row}"
                        );
                        assert_eq!(
                            limit.next_timeout_ns(elapsed as u64, true),
                            expected.map(|_| 0),
                            "{row}"
                        );
                    }
                    _ => panic!("{row}"),
                }
                state.transport_failed(0);
                warmup(&mut state, 250_000_000, request, pool);
                let Decision::Acquire(token) = state.begin(250_000_000, request, pool, budget)
                else {
                    panic!("{row}")
                };
                assert_eq!(token.timeout_ns(), probe as u64, "{row}");
                assert_eq!(token.request().samples(), &[0.5]);
            }
            ("retry", &[delay, bypass, warm, pending]) => {
                let request = Plan::fixed(4).unwrap();
                let pool = Pool {
                    minimum: 2,
                    returned: 8,
                };
                if counts[2] == 0 || counts[2] == 9 {
                    recovery.transport_failed(now);
                }
                counts[2] += 1;
                now += delay as u64;
                assert_eq!(bypass, 1);
                assert!(
                    matches!(
                        recovery.begin(now - 1, request, pool, None),
                        Decision::Native
                    ),
                    "{row}"
                );
                assert_eq!(warm, 1);
                warmup(&mut recovery, now, request, pool);
                assert_eq!(pending, 1);
                let Decision::Acquire(token) = recovery.begin(now, request, pool, None) else {
                    panic!("{row}")
                };
                if counts[2] == 9 {
                    let Admitted::Generate(batch) = token
                        .acquire(|_, _| Ok::<_, ()>(Attempt::Acquired(1)))
                        .unwrap()
                    else {
                        panic!()
                    };
                    let (_, images) = batch
                        .schedule(Wait::PostCopy(()), |_| Ok::<_, ()>(()))
                        .unwrap();
                    assert!(images.into_images().eq([1]));
                    recovery.transport_succeeded();
                    assert!(matches!(
                        recovery.begin(now, request, pool, None),
                        Decision::Deliver(_)
                    ));
                } else {
                    let result = token
                        .acquire(|_, _| Ok::<Attempt<()>, ()>(Attempt::Unavailable { at_ns: now }))
                        .unwrap();
                    assert!(matches!(result, Admitted::Native));
                }
            }
            _ => panic!("unexpected reference output {row}"),
        }
    }
    assert_eq!(counts, [30, 3960, 10]);
}

fn warmup(state: &mut Ordered, now: u64, request: Plan, pool: Pool) {
    for _ in 0..3 {
        assert!(matches!(
            state.begin(now, request, pool, None),
            Decision::History
        ));
        state.history_submitted();
    }
}
