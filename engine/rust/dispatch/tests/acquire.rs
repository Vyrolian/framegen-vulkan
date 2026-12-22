// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
use ash::vk::Result as Status;
use fgvk_dispatch::acquire::{acquire, Deferred};

struct Worker {
    retained: bool,
    pending: bool,
    overlap: bool,
    first: Status,
    joined: Status,
    joins: Vec<(u64, bool)>,
    overlap_wait: Option<u64>,
}

impl Default for Worker {
    fn default() -> Self {
        Self {
            retained: true,
            pending: true,
            overlap: false,
            first: Status::NOT_READY,
            joined: Status::SUCCESS,
            joins: vec![],
            overlap_wait: None,
        }
    }
}

impl Deferred for Worker {
    fn retained(&self) -> bool {
        self.retained
    }
    fn pending(&self) -> bool {
        self.pending
    }
    fn overlap(&self) -> bool {
        self.overlap
    }
    fn complete(&mut self, timeout: u64, retain: bool) -> Status {
        self.joins.push((timeout, retain));
        if retain {
            self.joined
        } else {
            self.first
        }
    }
    fn poll_spare(&mut self, poll: impl FnOnce() -> Status) -> Status {
        poll()
    }
    fn wait_overlap(&mut self, remaining: u64, mut poll: impl FnMut() -> Status) -> Status {
        self.overlap_wait = Some(remaining);
        poll()
    }
}

#[test]
fn direct_and_spare_paths_do_not_join_or_charge_an_extra_clock_read() {
    let mut worker = Worker {
        retained: false,
        ..Worker::default()
    };
    let result = acquire(
        &mut worker,
        100,
        || panic!(),
        |timeout| {
            assert_eq!(timeout, 100);
            Status::SUCCESS
        },
    );
    assert_eq!(result, Status::SUCCESS);
    assert!(worker.joins.is_empty());
    worker.retained = true;
    worker.first = Status::SUBOPTIMAL_KHR;
    let result = acquire(
        &mut worker,
        100,
        || panic!(),
        |timeout| {
            assert_eq!(timeout, 0);
            Status::SUCCESS
        },
    );
    assert_eq!(result, Status::SUBOPTIMAL_KHR);
    assert_eq!(worker.joins, [(0, false)]);
}

#[test]
fn overlap_polls_and_ordinary_joins_share_the_original_timeout() {
    for overlap in [false, true] {
        for (total, spent, expected) in [
            (100, 30, 70),
            (1, 3, 0),
            (0, 0, 0),
            (u64::MAX, 10, u64::MAX),
        ] {
            let mut worker = Worker {
                overlap,
                joined: Status::SUBOPTIMAL_KHR,
                ..Worker::default()
            };
            let mut waits = vec![];
            let result = acquire(
                &mut worker,
                total,
                || {
                    assert_ne!(total, u64::MAX);
                    spent
                },
                |timeout| {
                    waits.push(timeout);
                    if waits.len() == 1 {
                        Status::TIMEOUT
                    } else {
                        Status::SUCCESS
                    }
                },
            );
            if overlap {
                assert_eq!(worker.overlap_wait, Some(expected));
                assert_eq!(waits, [0, 0]);
                assert_eq!(worker.joins, [(0, false)]);
                assert_eq!(result, Status::SUCCESS);
            } else {
                assert_eq!(waits, [0, expected]);
                assert_eq!(worker.joins, [(0, false), (total, true)]);
                assert_eq!(result, Status::SUBOPTIMAL_KHR);
            }
        }
    }
}

#[test]
fn acquisition_and_worker_failures_are_terminal() {
    let mut worker = Worker {
        first: Status::ERROR_DEVICE_LOST,
        ..Worker::default()
    };
    assert_eq!(
        acquire(&mut worker, 10, || panic!(), |_| panic!()),
        Status::ERROR_DEVICE_LOST
    );
    worker.first = Status::SUBOPTIMAL_KHR;
    assert_eq!(
        acquire(
            &mut worker,
            10,
            || panic!(),
            |_| Status::ERROR_SURFACE_LOST_KHR
        ),
        Status::ERROR_SURFACE_LOST_KHR
    );
    worker.pending = false;
    worker.joined = Status::ERROR_OUT_OF_DATE_KHR;
    assert_eq!(
        acquire(&mut worker, 10, || panic!(), |_| panic!()),
        Status::ERROR_OUT_OF_DATE_KHR
    );
}
