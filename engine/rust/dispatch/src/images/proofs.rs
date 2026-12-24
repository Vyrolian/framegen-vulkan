// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! Proofs with Kani, run by `scripts/dev.sh check-rust-proofs`.
//!
//! Every operation starts from any valid state, not from a tested sequence.
//! While it signals the GPU it holds no state lock, so there `interfere`
//! replaces the state by any other one that `kept` allows the other threads to
//! leave. Every operation is shown to keep to `kept` itself and to leave a
//! valid state. Together that covers all orders of calls on all threads.
//!
//! Taken for granted: the standard library as `model` describes it, and callers that signal what the stamp says.
use super::*;
use std::sync::atomic::Ordering::Relaxed;

/// A signal here never panics.
fn direct<T>(_: T, operation: impl FnOnce() -> T) -> T {
    operation()
}

#[derive(Clone, Copy)]
struct Seen {
    phase: [Phase; MAX],
    stamp: [Option<Stamp>; MAX],
    front: Option<u32>,
    error: Option<Status>,
    last: [u64; 3],
    woken: u32,
}

fn any_lane() -> Lane {
    match kani::any::<u8>() % 3 {
        0 => Lane::Private,
        1 => Lane::Call,
        _ => Lane::Copy,
    }
}

fn any_status() -> Status {
    Status::from_raw(kani::any())
}

fn any_state(count: u32) -> State {
    let mut state = State {
        free: VecDeque::any(),
        phase: [Phase::Free; MAX],
        stamp: [None; MAX],
        error: kani::any::<bool>().then(any_status),
        suboptimal: kani::any(),
    };
    for i in 0..count as usize {
        state.phase[i] = match kani::any::<u8>() % 4 {
            0 => Phase::Free,
            1 => Phase::Signaling,
            2 => Phase::Acquired,
            _ => Phase::Pending,
        };
        state.stamp[i] = kani::any::<bool>().then(|| Stamp {
            lane: any_lane(),
            value: kani::any(),
        });
    }
    state
}

/// Exactly the free images are in the list, each once. A stamp was submitted.
fn valid(state: &State, count: u32, last: [u64; 3]) -> bool {
    let (mut fine, mut listed, mut free) = (true, 0u8, 0u8);
    let list = state.free.as_slice();
    for i in 0..MAX {
        if i < list.len() {
            fine &= list[i] < count && listed & (1 << (list[i] & 7)) == 0;
            listed |= 1 << (list[i] & 7);
        }
        if i < count as usize && state.phase[i] == Phase::Free {
            free |= 1 << i;
        }
        fine &= i < count as usize || state.phase[i] == Phase::Free;
        if let Some(stamp) = state.stamp[i] {
            fine &= stamp.value >= 1 && stamp.value <= last[stamp.lane as usize];
        }
    }
    fine && listed == free
}

fn last(ring: &Ring) -> [u64; 3] {
    let of = |i: usize| ring.submitted[i].last.load(Relaxed);
    [of(0), of(1), of(2)]
}

fn see(ring: &Ring) -> Seen {
    let state = ring.state.lock().unwrap();
    assert!(valid(&state, ring.count, last(ring)));
    Seen {
        phase: state.phase,
        stamp: state.stamp,
        front: state.free.front().copied(),
        error: state.error,
        last: last(ring),
        woken: ring.changed.woken(),
    }
}

/// What one thread may do while another one signals: nothing to an image that
/// the other one holds, and errors stay.
fn kept(before: &Seen, after: &Seen, mine: Option<usize>) -> bool {
    let mut fine = before.error.is_none() || before.error == after.error;
    for i in 0..MAX {
        fine &= Some(i) == mine
            || before.phase[i] == after.phase[i] && before.stamp[i] == after.stamp[i];
    }
    for i in 0..3 {
        fine &= before.last[i] <= after.last[i];
    }
    // Nobody sleeps through a change that would let them go on.
    let blocked = |s: &Seen| s.front.is_none() && s.error.is_none();
    fine && (!blocked(before) || blocked(after) || after.woken > before.woken)
}

fn any_ring() -> Arc<Ring> {
    let count = kani::any();
    kani::assume((2..=MAX as u32).contains(&count));
    let ring = Ring::new(count).unwrap();
    for lane in &ring.submitted {
        lane.last.store(kani::any(), Relaxed);
    }
    let state = any_state(count);
    kani::assume(valid(&state, count, last(&ring)));
    *ring.state.lock().unwrap() = state;
    ring
}

/// Any work of any other threads. They cannot hold `mine` or `lane`.
fn interfere(ring: &Ring, mine: Option<usize>, lane: Option<Lane>) -> Seen {
    let before = see(ring);
    for (i, sequence) in ring.submitted.iter().enumerate() {
        if lane.map(|l| l as usize) != Some(i) {
            let value = kani::any();
            kani::assume(value >= before.last[i]);
            sequence.last.store(value, Relaxed);
        }
    }
    let state = any_state(ring.count);
    kani::assume(valid(&state, ring.count, last(ring)));
    if let Some(i) = mine {
        kani::assume(state.phase[i] == before.phase[i] && state.stamp[i] == before.stamp[i]);
    }
    kani::assume(before.error.is_none() || state.error == before.error);
    *ring.state.lock().unwrap() = state;
    see(ring)
}

macro_rules! prove {
    ($(#[$doc:meta])* fn $name:ident() $body:block) => {
        $(#[$doc])*
        #[kani::proof]
        #[kani::unwind(9)]
        #[kani::solver(kissat)]
        #[kani::stub(crate::contain, direct)]
        fn $name() $body
    };
}

prove! {
    fn a_new_ring_is_valid() {
        let count = kani::any();
        match Ring::new(count) {
            Ok(ring) => {
                let i: usize = kani::any();
                kani::assume(i < MAX);
                assert!(see(&ring).phase[i] == Phase::Free);
            }
            Err(_) => assert!(!(2..=8).contains(&count)),
        }
    }
}

prove! {
    /// Only a free image is handed out, with the last work that used it.
    fn acquire() {
        let ring = any_ring();
        let before = see(&ring);
        let status = any_status();
        let mut during = None;
        let result = ring.acquire(kani::any(), kani::any(), |dependency| {
            let now = see(&ring);
            let index = before.front.unwrap() as usize;
            assert!(before.phase[index] == Phase::Free);
            assert!(now.phase[index] == Phase::Signaling);
            assert!(dependency == before.stamp[index]);
            assert!(kept(&before, &now, Some(index)));
            during = Some((index, interfere(&ring, Some(index), None)));
            status
        });
        let after = see(&ring);
        let Some((index, during)) = during else {
            assert!(kept(&before, &after, None));
            let late = [Err(Status::NOT_READY), Err(Status::TIMEOUT)];
            assert!(before.error.map_or(late.contains(&result), |e| result == Err(e)));
            assert!(before.error.is_some() || before.front.is_none());
            return;
        };
        assert!(before.error.is_none());
        assert!(kept(&during, &after, Some(index)));
        assert!(after.stamp[index] == before.stamp[index]);
        match result {
            Ok(image) => {
                assert!(status == Status::SUCCESS && image.index as usize == index);
                assert!(after.phase[index] == Phase::Acquired);
            }
            Err(error) => {
                assert!(error == status && after.error.is_some());
                assert!(after.phase[index] == Phase::Free);
            }
        }
    }
}

prove! {
    /// All of the images or none, and only those that the application holds.
    fn release() {
        let ring = any_ring();
        let before = see(&ring);
        let all: [u32; 3] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= all.len());
        let given = &all[..len];
        let status = ring.release(given);
        let after = see(&ring);
        let held = |i: u32| i < ring.count && before.phase[i as usize] == Phase::Acquired;
        let twice = (0..len).any(|a| (0..a).any(|b| given[a] == given[b]));
        let fine = given.iter().all(|&i| held(i)) && !twice;
        assert!((status == Status::SUCCESS) == fine);
        for i in 0..MAX {
            let returned = fine && given.iter().any(|&g| g == i as u32);
            let phase = if returned { Phase::Free } else { before.phase[i] };
            assert!(after.phase[i] == phase && after.stamp[i] == before.stamp[i]);
        }
        assert!(after.error == before.error);
        for lane in 0..3 {
            assert!(after.last[lane] == before.last[lane]);
        }
        assert!(!returned_unseen(&before, &after));
    }
}

fn returned_unseen(before: &Seen, after: &Seen) -> bool {
    before.front.is_none() && after.front.is_some() && after.woken == before.woken
}

prove! {
    /// A present takes an image that the application holds. Its copy records
    /// the work that the next use has to wait for, and returns it.
    fn present_and_submit() {
        let ring = any_ring();
        let before = see(&ring);
        let index: u32 = kani::any();
        let held = index < ring.count && before.phase[index as usize] == Phase::Acquired;
        let image = ring.present(index);
        assert!(image.is_ok() == held);
        let after = see(&ring);
        let Ok(image) = image else {
            assert!(kept(&before, &after, None));
            return;
        };
        let i = index as usize;
        assert!(after.phase[i] == Phase::Pending && kept(&before, &after, Some(i)));
        let start = interfere(&ring, Some(i), None);
        let (lane, status) = (any_lane(), any_status());
        let mut during = None;
        let result = image.submit(lane, |stamp| {
            assert!(stamp.lane == lane && stamp.value == start.last[lane as usize] + 1);
            during = Some((stamp, interfere(&ring, Some(i), Some(lane))));
            status
        });
        let after = see(&ring);
        let Some((stamp, during)) = during else {
            // The lane has counted to the end. Nothing goes on after that.
            assert!(start.last[lane as usize] == u64::MAX && after.error.is_some());
            return;
        };
        assert!(result == status && kept(&during, &after, Some(i)));
        assert!(after.phase[i] == Phase::Free);
        if status == Status::SUCCESS {
            assert!(after.stamp[i] == Some(stamp));
            assert!(after.last[lane as usize] == stamp.value);
        } else {
            assert!(after.stamp[i] == before.stamp[i] && after.error.is_some());
            assert!(after.last[lane as usize] == start.last[lane as usize]);
        }
    }
}

prove! {
    /// An image that was not submitted never comes back, and nobody waits for it.
    fn a_lost_present_ends_the_ring() {
        let ring = any_ring();
        let index: u32 = kani::any();
        let Ok(image) = ring.present(index) else {
            return;
        };
        let before = interfere(&ring, Some(index as usize), None);
        drop(image);
        let after = see(&ring);
        assert!(kept(&before, &after, None) && after.error.is_some());
        assert!(after.phase[index as usize] == Phase::Pending);
        assert!(ring.acquire(kani::any(), kani::any(), |_| unreachable!()).is_err());
    }
}

prove! {
    fn a_drain_and_a_report_touch_no_image() {
        let ring = any_ring();
        let before = see(&ring);
        ring.report(any_status());
        let reported = see(&ring);
        assert!(kept(&before, &reported, None));
        let mut during = reported;
        let _ = ring.drain_private(|_| {
            during = interfere(&ring, None, Some(Lane::Private));
            any_status()
        });
        assert!(kept(&during, &see(&ring), None));
    }
}
