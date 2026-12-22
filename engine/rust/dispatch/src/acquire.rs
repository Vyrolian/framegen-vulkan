// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! The queue owner implements actual waits, host locks and image acquisition.
use ash::vk::Result as Status;

pub trait Deferred {
    fn retained(&self) -> bool;
    fn pending(&self) -> bool;
    fn overlap(&self) -> bool;
    fn complete(&mut self, timeout_ns: u64, retain_newest: bool) -> Status;
    fn poll_spare(&mut self, poll: impl FnOnce() -> Status) -> Status;
    fn wait_overlap(&mut self, remaining_ns: u64, poll: impl FnMut() -> Status) -> Status;
}

fn propagate(result: Status, completion: Status) -> Status {
    if result == Status::SUCCESS && completion == Status::SUBOPTIMAL_KHR {
        completion
    } else {
        result
    }
}

/// `elapsed_ns` measures time since entry, including polls and joins. The
/// transport writes the output index only on an actual successful acquire.
pub fn acquire(
    owner: &mut impl Deferred,
    timeout_ns: u64,
    elapsed_ns: impl FnOnce() -> u64,
    mut lower: impl FnMut(u64) -> Status,
) -> Status {
    if !owner.retained() {
        return lower(timeout_ns);
    }
    retained(owner, timeout_ns, elapsed_ns, lower)
}

pub(crate) fn retained(
    owner: &mut impl Deferred,
    timeout_ns: u64,
    elapsed_ns: impl FnOnce() -> u64,
    mut lower: impl FnMut(u64) -> Status,
) -> Status {
    let first = owner.complete(0, false);
    if !matches!(
        first,
        Status::SUCCESS | Status::SUBOPTIMAL_KHR | Status::NOT_READY
    ) {
        return first;
    }
    if first == Status::NOT_READY || owner.pending() {
        let result = owner.poll_spare(|| lower(0));
        if !matches!(result, Status::NOT_READY | Status::TIMEOUT) {
            return propagate(result, first);
        }
    }
    let remaining = || {
        if timeout_ns == u64::MAX {
            u64::MAX
        } else {
            timeout_ns.saturating_sub(elapsed_ns())
        }
    };
    if owner.overlap() {
        return propagate(owner.wait_overlap(remaining(), || lower(0)), first);
    }
    let joined = owner.complete(timeout_ns, true);
    if !matches!(joined, Status::SUCCESS | Status::SUBOPTIMAL_KHR) {
        return joined;
    }
    propagate(lower(remaining()), joined)
}
