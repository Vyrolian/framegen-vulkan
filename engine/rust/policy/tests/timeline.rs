// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
use fgvk_policy::source::{RateChange, SourceClock};
use fgvk_policy::timeline::{OutputId, Slot, Timeline, Timing};
use std::{fmt::Write, fs, path::Path};
mod common;

const MS: u64 = 1_000_000;
const START: u64 = 10_000 * MS;
const BASE: Timing = Timing {
    output_hz: 100.0,
    refresh_hz: 100.0,
    outputs: 2,
    generation: true,
    source_deadline_ns: None,
};

#[test]
fn source_cap_changes_submission_only() {
    let mut t = Timeline::default();
    for n in 0..4 {
        let slot = t
            .schedule(
                START,
                Timing {
                    source_deadline_ns: Some(START + 3 * MS),
                    ..BASE
                },
            )
            .unwrap();
        assert_eq!(slot.present_ns(), START + (2 + n) * 10 * MS);
        assert_eq!(slot.submit_ns(), START + if n < 2 { 0 } else { 3 * MS });
    }
    t.disconnect();
    let off = t
        .schedule(
            START,
            Timing {
                generation: false,
                outputs: 1,
                ..BASE
            },
        )
        .unwrap();
    assert_eq!(
        (off.submit_ns(), off.present_ns()),
        (START + 50 * MS, START + 60 * MS)
    );
}

#[test]
fn drops_and_duplicates_acknowledge_without_inventing_work() {
    let mut t = Timeline::default();
    t.observe_source(START, 1);
    for serial in 0..2 {
        let slot = t.schedule(START, BASE).unwrap();
        t.submitted(slot, OutputId::Staged(serial), START);
    }
    t.staged_feedback(0, 0, START + MS);
    t.staged_feedback(0, START + 90 * MS, START + 90 * MS);
    t.staged_feedback(1, START + 17 * MS, START + 19 * MS);
    let now = START + 200 * MS;
    t.observe_source(now, 2);
    assert_eq!(t.schedule(now, BASE).unwrap().present_ns(), now + 17 * MS);
}

#[test]
fn legacy_target_and_namespace_must_match_across_wrap() {
    let mut t = Timeline::default();
    t.observe_source(START, 1);
    for id in [u32::MAX, 0] {
        let slot = t.schedule(START, BASE).unwrap();
        t.submitted(slot, OutputId::Legacy(id), START);
    }
    t.staged_feedback(0, START + MS, START + 2 * MS);
    t.legacy_feedback(0, START + 49 * MS, START + MS, 0);
    t.legacy_feedback(0, START + 50 * MS, START + 21 * MS, 2_000_000);
    let now = START + 200 * MS;
    t.observe_source(now, 2);
    assert_eq!(t.schedule(now, BASE).unwrap().present_ns(), now + 20 * MS);
}

#[test]
fn pause_primes_generated_work_once_after_history() {
    let mut t = Timeline::default();
    t.observe_source(START, 1);
    let first = t.schedule(START, BASE).unwrap();
    t.submitted(first, OutputId::Staged(1), START);
    t.staged_feedback(1, START + MS, START + 2 * MS);
    let now = START + 2000 * MS;
    t.observe_source(now, 2);
    let history = t.schedule(now, Timing { outputs: 1, ..BASE }).unwrap();
    assert_eq!(history.present_ns(), now + 10 * MS);
    t.observe_source(now + 100 * MS, 3);
    assert_eq!(
        t.schedule(now + 100 * MS, BASE).unwrap().present_ns(),
        now + 120 * MS
    );
}

#[test]
fn invalid_requests_leave_existing_deadlines_and_work_untouched() {
    let mut t = Timeline::default();
    let _ = t.schedule(START, BASE).unwrap();
    for rate in [0.0, 0.999, 1000.1, f64::INFINITY, f64::NAN] {
        assert!(t
            .schedule(
                START + 500 * MS,
                Timing {
                    refresh_hz: rate,
                    ..BASE
                }
            )
            .is_none());
        assert!(t
            .schedule(
                START + 500 * MS,
                Timing {
                    output_hz: rate,
                    ..BASE
                }
            )
            .is_none());
    }
    for outputs in [0, 6, usize::MAX] {
        assert!(t
            .schedule(START + 500 * MS, Timing { outputs, ..BASE })
            .is_none());
    }
    assert_eq!(
        t.schedule(START, BASE).unwrap().present_ns(),
        START + 30 * MS
    );
}

/// Send identical events to both policies, including actual submission
/// timestamps and feedback. Compare every slot, even between source batches.
#[derive(Default)]
struct Replay {
    timeline: Timeline,
    clock: SourceClock,
    events: String,
    results: Vec<(usize, String)>,
}

impl Replay {
    fn reset(&mut self) {
        self.timeline = Timeline::default();
        self.clock = SourceClock::default();
        self.events.push_str("reset\n");
    }

    fn source(&mut self, now: u64, serial: u64) {
        self.timeline.observe_source(now, serial);
        writeln!(self.events, "source {now} {serial}").unwrap();
    }

    fn schedule(&mut self, now: u64, timing: Timing) -> Option<Slot> {
        let start = self.events.len();
        writeln!(
            self.events,
            "schedule {now} {} {} {} {} {}",
            timing.output_hz,
            timing.refresh_hz,
            timing.outputs,
            u8::from(timing.generation),
            timing.source_deadline_ns.map_or(-1, |v| v as i64)
        )
        .unwrap();
        let slot = self.timeline.schedule(now, timing);
        self.results.push((
            start,
            slot.as_ref().map_or_else(
                || "invalid".into(),
                |s| format!("{} {}", s.submit_ns(), s.present_ns()),
            ),
        ));
        slot
    }

    fn submit(&mut self, slot: Slot, id: OutputId, at: u64) {
        match id {
            OutputId::Legacy(n) => writeln!(self.events, "legacy {n} {at}"),
            OutputId::Staged(n) => writeln!(self.events, "staged {n} {at}"),
        }
        .unwrap();
        self.timeline.submitted(slot, id, at);
    }

    fn queue(&mut self, id: u64, end: u64, receipt: u64) {
        writeln!(self.events, "queue {id} {end} {receipt}").unwrap();
        self.timeline.staged_feedback(id, end, receipt);
    }

    fn latch(&mut self, id: u32, target: u64, earliest: u64, margin: i64) {
        writeln!(self.events, "latch {id} {target} {earliest} {margin}").unwrap();
        self.timeline.legacy_feedback(id, target, earliest, margin);
    }

    fn cap(&mut self, now: u64, hz: f64, change: RateChange) -> u64 {
        let start = self.events.len();
        writeln!(
            self.events,
            "cap {now} {hz} {}",
            u8::from(change == RateChange::PreservePhase)
        )
        .unwrap();
        let deadline = self.clock.schedule(now, hz, change);
        self.results.push((
            start,
            format!("{} {}", deadline.return_ns, deadline.late_ns),
        ));
        deadline.return_ns
    }

    fn check(self) {
        let input = Path::new(env!("CARGO_TARGET_TMPDIR")).join("timeline.trace");
        fs::write(&input, &self.events).unwrap();
        let output = common::reference("timeline")
            .stdin(fs::File::open(&input).unwrap())
            .output()
            .unwrap();
        assert!(output.status.success());
        let rows = String::from_utf8(output.stdout).unwrap();
        assert_eq!(rows.lines().count(), self.results.len());
        for (index, ((offset, actual), expected)) in
            self.results.iter().zip(rows.lines()).enumerate()
        {
            assert_eq!(
                actual,
                expected,
                "slot {index} at byte {offset} of {}: {}",
                input.display(),
                self.events[*offset..].lines().next().unwrap()
            );
        }
    }
}

#[test]
fn replay_cpp_timeline() {
    let mut r = Replay::default();
    for hz in [1., 30., 59.94, 60., 90., 120., 144., 240., 1000.] {
        for outputs in 1..=5 {
            r.reset();
            let timing = Timing {
                outputs,
                output_hz: hz,
                refresh_hz: hz,
                ..BASE
            };
            let mut now = START;
            for turn in 0..12 {
                for _ in 0..outputs {
                    let s = r.schedule(now, timing).unwrap();
                    now = if turn % 3 == 0 {
                        s.present_ns()
                    } else {
                        s.submit_ns()
                    };
                }
            }
        }
    }
    for staged in [false, true] {
        r.reset();
        let mut now = START;
        let mut serial = u64::from(u32::MAX) - 1;
        for batch in 0..240 {
            now += match batch {
                15 | 129 => 1_000_000_001,
                16 => 1_000_000_000,
                61 => 0,
                _ => (batch * 17 % 47 + 4) * MS,
            };
            if batch == 81 {
                now -= 80 * MS;
            }
            if batch == 97 {
                r.timeline.invalidate_readiness();
                r.events.push_str("invalidate\n");
            }
            if batch == 187 {
                r.timeline.disconnect();
                r.events.push_str("disconnect\n");
            } else {
                r.source(now, batch);
                r.source(now, batch);
            }
            let outputs = match batch {
                15..=17 => 1,
                24..=57 => 3,
                _ => 1 + (batch as usize + 2) % 5,
            };
            if batch % 12 == 0 {
                for rate in [0., 1001., f64::INFINITY, f64::NAN] {
                    assert!(r
                        .schedule(
                            now,
                            Timing {
                                output_hz: rate,
                                ..BASE
                            }
                        )
                        .is_none());
                }
                for count in [0, 6] {
                    assert!(r
                        .schedule(
                            now,
                            Timing {
                                outputs: count,
                                ..BASE
                            }
                        )
                        .is_none());
                }
            }
            let timing = Timing {
                outputs,
                output_hz: if batch % 3 == 0 { 59.94 } else { 144.0 },
                refresh_hz: if batch % 7 == 0 { 120.0 } else { 144.0 },
                generation: batch % 67 != 11,
                source_deadline_ns: (batch % 4 == 0).then_some(now + MS),
            };
            let mut feedback = vec![];
            for i in 0..outputs {
                let slot = r.schedule(now, timing).unwrap();
                let at = slot.submit_ns() + i as u64 * 150_000;
                feedback.push((serial, slot.present_ns(), at));
                r.submit(
                    slot,
                    if staged {
                        OutputId::Staged(serial)
                    } else {
                        OutputId::Legacy(serial as u32)
                    },
                    at,
                );
                serial += 1;
            }
            // Leave more than a full ring without feedback.
            if (25..=47).contains(&batch) {
                continue;
            }
            for (i, (id, target, at)) in feedback.into_iter().enumerate() {
                let end = at + (batch % 21) * MS;
                if staged {
                    let queue = match (batch % 9, i) {
                        (0, 0) => 0,
                        (1, 0) => at - 1,
                        (2, 0) => end + 2 * MS,
                        _ => end,
                    };
                    r.queue(id, queue, end + MS);
                    r.queue(id, end, end + MS);
                } else {
                    r.latch(id as u32, target + 1, end, 0);
                    let margin = if batch % 12 == 1 { -1 } else { 2_500_000 };
                    r.latch(id as u32, target, end, margin);
                }
            }
        }
    }
    assert_eq!(r.results.len(), 1620 + 2 * (709 + 120));
    replay_completion_waits(&mut r);
    replay_source_cap(&mut r);
    assert_eq!(r.results.len(), 9358);
    r.check();
}

/// Each source arrives only after the prior real output is latched. A
/// misplaced dispatch reserve would lose one refresh on every new batch.
fn replay_completion_waits(r: &mut Replay) {
    for hz in [30., 60., 90., 120., 240.] {
        let period = ((1.0 / hz) * 1e9) as u64;
        for outputs in 2..=5 {
            r.reset();
            let timing = Timing {
                output_hz: hz,
                refresh_hz: hz,
                outputs,
                ..BASE
            };
            let mut now = START;
            let mut previous = START;
            let mut id = 0;
            for batch in 0..80 {
                r.source(now, batch);
                let mut completed = now;
                for index in 0..outputs {
                    let slot = r.schedule(now, timing).unwrap();
                    completed = START + (slot.present_ns() - START).div_ceil(period) * period;
                    if batch > 0 {
                        assert_eq!(completed, previous + (index as u64 + 1) * period);
                    }
                    let target = slot.present_ns();
                    id += 1;
                    r.submit(slot, OutputId::Legacy(id), now);
                    if index == 0 {
                        r.latch(id, target, now + period, (period - period / 2) as i64);
                    } else if index + 1 == outputs {
                        r.latch(id, target, completed, (period / 2) as i64);
                    }
                }
                previous = completed;
                now = completed - period / 4;
            }
        }
    }
}

fn replay_source_cap(r: &mut Replay) {
    r.reset();
    let mut now = START;
    for hz in [
        60.,
        59.94,
        144.,
        30.,
        0.,
        -1.,
        120.,
        f64::NAN,
        f64::INFINITY,
        60.,
    ] {
        for change in [RateChange::PreservePhase, RateChange::Restart] {
            for i in 0..12 {
                let deadline = r.cap(now, if i == 6 { 90. } else { hz }, change);
                let timing = Timing {
                    source_deadline_ns: Some(deadline),
                    ..BASE
                };
                let slot = r.schedule(now, timing).unwrap();
                assert!(slot.submit_ns() >= now && slot.submit_ns() <= deadline);
                now = deadline + if i == 8 { 400 * MS } else { i * MS };
            }
        }
    }
}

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

#[test]
fn stale_slot_cannot_teach_a_new_clock_with_the_same_source_serial() {
    let mut t = Timeline::default();
    t.observe_source(START, 1);
    let stale = t.schedule(START, BASE).unwrap();
    t.disconnect();
    let now = START + 200 * MS;
    t.observe_source(now, 1);
    let valid = t.schedule(now, BASE).unwrap();
    t.submitted(stale, OutputId::Staged(1), START);
    t.staged_feedback(1, START + 90 * MS, START + 100 * MS);
    t.submitted(valid, OutputId::Staged(2), now);
    t.staged_feedback(2, now + 5 * MS, now + 10 * MS);
    t.observe_source(now + 200 * MS, 2);
    assert_eq!(
        t.schedule(now + 200 * MS, BASE).unwrap().present_ns(),
        now + 210 * MS
    );
}

#[test]
fn rejected_clock_overflow_cannot_discard_work_samples() {
    let mut t = Timeline::default();
    t.observe_source(START, 1);
    let first = t.schedule(START, BASE).unwrap();
    t.submitted(first, OutputId::Staged(1), START);
    t.staged_feedback(1, START + 15 * MS, START + 20 * MS);
    assert!(t
        .schedule(u64::MAX, Timing { outputs: 5, ..BASE })
        .is_none());
    t.observe_source(START + 200 * MS, 2);
    assert_eq!(
        t.schedule(START + 200 * MS, BASE).unwrap().present_ns(),
        START + 215 * MS
    );
}
