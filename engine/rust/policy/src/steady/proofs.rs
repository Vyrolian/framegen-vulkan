// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! Proofs with Kani, run by `scripts/dev.sh check-rust-proofs`.
use super::*;
use crate::proofs::{any_time, any_up_to};

fn any_steady() -> Steady {
    let steady = Steady {
        rules: Rules::default(),
        history: History::new(kani::any()),
        at: kani::any::<bool>().then(any_time),
        first: kani::any(),
        tick: kani::any(),
        alternate: kani::any::<bool>().then(any_time),
        unmeasured: None,
        gaps: kani::any(),
        count: any_up_to(1 << 32) as usize,
    };
    for gap in &steady.gaps[..steady.count.min(MEMORY)] {
        kani::assume((1..=PAUSE).contains(gap));
    }
    steady
}

/// Whatever the times are, only gaps up to a pause count.
#[kani::proof]
#[kani::unwind(34)]
fn only_gaps_between_frames_count() {
    let mut steady = any_steady();
    let (before, at) = (steady.at, any_time());
    let first = kani::any();
    let changed = steady.first != first;
    let alternate = steady.alternate;
    let count = steady.count;
    let gaps = steady.gaps;
    steady.observe(at, first);
    assert!(steady.tick.is_none());
    for gap in &steady.gaps[..steady.count.min(MEMORY)] {
        assert!((1..=PAUSE).contains(gap));
    }
    assert!(steady.at == Some(at));
    assert!(steady.first == first);
    if changed && steady.count > count {
        let earlier = alternate.unwrap();
        assert_eq!(steady.gaps[count % MEMORY], at.since(earlier) / 2);
    } else if changed {
        assert!(steady.count == count || steady.count == 0);
        for (now, before) in steady.gaps.into_iter().zip(gaps) {
            assert_eq!(now, before);
        }
    }
    assert!(steady.count == 0 || steady.count == count || steady.count == count + 1);
    assert!(before.is_some() || steady.count == count);
}

/// A G1 timestamp after a host measurement or timeout starts a new pair.
#[kani::proof]
fn a_new_device_clock_cannot_change_the_interval() {
    let mut steady = Steady::default();
    steady.tick = Some(kani::any());
    if kani::any() {
        steady.first_finished(any_time());
    } else {
        steady.interrupt();
    }
    let tick = kani::any();
    steady.first_tick(tick, 1., None);
    assert_eq!(steady.count, 0);
    assert_eq!(steady.tick, Some(tick));
    assert!(steady.at.is_none() && steady.alternate.is_none() && steady.unmeasured.is_none());
}

/// The usual gap lies between the shortest and the longest that count.
fn like_those_seen(count: usize) {
    // 28 bits hold every gap up to a pause.
    let mut gaps = [0; MEMORY];
    for value in &mut gaps[..count] {
        *value = u64::from(kani::any::<u32>() >> 4);
    }
    let (mut least, mut most) = (u64::MAX, 0);
    for &gap in &gaps[..count] {
        kani::assume((1..=PAUSE).contains(&gap));
        (least, most) = (least.min(gap), most.max(gap));
    }
    let usual = usual(&mut gaps[..count], 2);
    assert!(least <= usual && usual <= most);
}

macro_rules! like_those_seen {
    ($($name:ident $count:literal)*) => {$(
        #[kani::proof]
        #[kani::unwind(6)]
        #[kani::solver(kissat)]
        fn $name() {
            like_those_seen($count);
        }
    )*};
}
like_those_seen! {
    one_gap_is_the_usual_one 1
    the_usual_of_two_is_like_them 2
    the_usual_of_three_is_like_them 3
    the_usual_of_four_is_like_them 4
}

/// Any wait up to the rest. Numbers of this size are too much for the solver to
/// multiply and divide.
fn any_patience(rest: u64, _: u64, _: u64) -> u64 {
    any_up_to(rest)
}

/// Whenever a batch finishes, its outputs keep their distance to the last one
/// and to each other. An early one ends no later than a regular one, and one
/// that is not early keeps its interval.
fn room_between_outputs(outputs: usize) {
    let (ready, interval) = (u64::from(kani::any::<u32>()), u64::from(kani::any::<u32>()));
    kani::assume(interval > 0);
    let spread = Spread::new(ready, interval, outputs);
    assert!(spread.first >= ready && spread.first >= interval / 4);
    assert!(spread.step >= interval / 4);
    assert!(spread.first <= interval.max(ready));
    assert!(spread.step <= interval);
    let last = spread.first + spread.step * (outputs as u64 - 1);
    if spread.early {
        assert!(last <= interval * outputs as u64);
    } else {
        assert!(spread.step == interval);
    }
}

macro_rules! room_between_outputs {
    ($($name:ident $outputs:literal)*) => {$(
        #[kani::proof]
        #[kani::solver(kissat)]
        #[kani::stub(patience, any_patience)]
        fn $name() {
            room_between_outputs($outputs);
        }
    )*};
}
room_between_outputs! {
    two_outputs_have_room 2
    three_outputs_have_room 3
    four_outputs_have_room 4
    five_outputs_have_room 5
}

/// Scheduling from the first image preserves the usual separation and deadline.
fn from_first_stays_within_the_period(outputs: usize) {
    let ready = u64::from(kani::any::<u32>());
    let interval = u64::from(kani::any::<u32>());
    kani::assume(interval > 0);
    let spread = Spread::from_first(ready, interval, outputs);
    assert!(spread.first >= ready && spread.first >= interval / 4);
    assert!(spread.first <= interval.max(ready));
    assert!(spread.step >= interval / 4 && spread.step <= interval);
    if spread.early {
        assert!(spread.first + (outputs as u64 - 1) * spread.step <= outputs as u64 * interval);
    } else {
        assert_eq!(spread.step, interval);
    }
}

macro_rules! from_first {
    ($($name:ident $outputs:literal)*) => {$(
        #[kani::proof]
        #[kani::solver(kissat)]
        #[kani::stub(patience, any_patience)]
        fn $name() {
            from_first_stays_within_the_period($outputs);
        }
    )*};
}
from_first! {
    three_from_first_stays_within_the_period 3
    four_from_first_stays_within_the_period 4
    five_from_first_stays_within_the_period 5
}

/// The stand-in above allows every wait that there is.
#[kani::proof]
fn a_batch_waits_no_longer_than_it_is_early() {
    let small = || u64::from(kani::any::<u8>());
    let (rest, over, interval) = (small(), small(), small());
    kani::assume(interval > 0);
    let wait = patience(rest, over, interval);
    assert!(wait <= rest && (over > 0 || wait == 0));
}
