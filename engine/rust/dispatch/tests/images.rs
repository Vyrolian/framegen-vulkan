// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
use ash::vk::{self, Result as Status};
use fgvk_dispatch::images::{Lane, Pending, Ring, Stamp, Support};
use std::{sync::Arc, thread};

/// What the C++ renderer answered, recorded before its removal at 817e76db.
const RECORDED: &str = include_str!("golden/images.txt");

#[test]
fn gate_and_ring_match_the_recorded_answers() {
    let mut rows = RECORDED.lines();
    for mask in 0..4096 {
        let app = vk::SwapchainCreateInfoKHR::default()
            .image_extent(vk::Extent2D {
                width: 1280,
                height: 720,
            })
            .image_format(vk::Format::R8G8B8A8_UNORM)
            .image_array_layers(if mask & 16 != 0 { 2 } else { 1 })
            .min_image_count(if mask & 32 != 0 { 9 } else { 3 })
            .flags(if mask & 128 != 0 {
                vk::SwapchainCreateFlagsKHR::PROTECTED
            } else {
                vk::SwapchainCreateFlagsKHR::from_raw(0x2c4)
            });
        let support = Support {
            generation: mask & 1 == 0,
            deferred: mask & 2 == 0,
            extent: vk::Extent2D {
                width: 1280,
                height: if mask & 4 != 0 { 721 } else { 720 },
            },
            format: if mask & 8 != 0 {
                vk::Format::B8G8R8A8_UNORM
            } else {
                app.image_format
            },
            lower_count: if mask & 64 != 0 { 1 } else { 5 },
            surface_max: if mask & 2048 != 0 { 2 } else { 0 },
            view_formats: if mask & 256 != 0 { 0 } else { 2 },
            blit: mask & 512 == 0,
            image: mask & 1024 == 0,
        };
        let result = match support.count(&app) {
            Ok(3) => "ok",
            Ok(other) => panic!("count {other}"),
            Err(reason) => reason,
        };
        assert_eq!(result, rows.next().unwrap(), "mask {mask}");
    }
    for count in 2..=8 {
        let ring = Ring::new(count).unwrap();
        let mut pending: [Option<Pending>; 9] = std::array::from_fn(|_| None);
        for turn in 0..1024 {
            let line = rows.next().unwrap();
            let [op, i, j, lane, expected, timeline, value]: [u32; 7] = line
                .split_whitespace()
                .map(|s| s.parse().unwrap())
                .collect::<Vec<_>>()
                .try_into()
                .unwrap();
            let mut observed = (0, 0);
            let result = match op {
                0 | 1 => match ring.acquire(0, false, |stamp| {
                    if let Some(stamp) = stamp {
                        observed = (stamp.lane as u32, stamp.value);
                    }
                    Status::SUCCESS
                }) {
                    Ok(acquired) => acquired.index + 1,
                    Err(Status::NOT_READY) => 0,
                    Err(e) => panic!("{e:?}"),
                },
                2 => {
                    if let Ok(image) = ring.present(i) {
                        assert!(pending[i as usize].replace(image).is_none());
                        1
                    } else {
                        0
                    }
                }
                3 => {
                    if let Some(image) = pending[i as usize].take() {
                        let lane = [Lane::Private, Lane::Call, Lane::Copy][lane as usize];
                        assert_eq!(image.submit(lane, |_| Status::SUCCESS), Status::SUCCESS);
                        1
                    } else {
                        0
                    }
                }
                4 => u32::from(ring.release(&[i]) == Status::SUCCESS),
                _ => u32::from(ring.release(&[i, j]) == Status::SUCCESS),
            };
            assert_eq!(
                (result, observed),
                (expected, (timeline, u64::from(value))),
                "count {count} turn {turn} input {line}"
            );
        }
    }
    assert!(rows.next().is_none());
}

fn take(ring: &Ring) -> u32 {
    ring.acquire(0, false, |_| Status::SUCCESS).unwrap().index
}

#[test]
fn release_is_atomic_and_keeps_the_submitted_dependency() {
    for count in [0, 1, 9, u32::MAX] {
        assert!(Ring::new(count).is_err());
    }
    let ring = Ring::new(2).unwrap();
    let (first, second) = (take(&ring), take(&ring));
    assert_eq!(ring.acquire(1, false, |_| panic!()), Err(Status::TIMEOUT));
    assert_eq!(
        ring.release(&[first, first]),
        Status::ERROR_VALIDATION_FAILED_EXT
    );
    assert_eq!(
        ring.release(&[first, 2]),
        Status::ERROR_VALIDATION_FAILED_EXT
    );
    let pending = ring.present(first).unwrap();
    assert_eq!(
        ring.release(&[second, first]),
        Status::ERROR_VALIDATION_FAILED_EXT
    );
    assert_eq!(ring.acquire(0, false, |_| panic!()), Err(Status::NOT_READY));
    assert_eq!(
        pending.submit(Lane::Copy, |_| Status::SUCCESS),
        Status::SUCCESS
    );
    for _ in 0..3 {
        let mut stamp = None;
        assert_eq!(
            ring.acquire(0, false, |s| {
                stamp = s;
                Status::SUCCESS
            })
            .unwrap()
            .index,
            first
        );
        assert_eq!(
            stamp,
            Some(Stamp {
                lane: Lane::Copy,
                value: 1
            })
        );
        assert_eq!(ring.release(&[first]), Status::SUCCESS);
    }
}

#[test]
fn no_index_is_exposed_during_signaling_and_suboptimal_is_consumed_once() {
    let ring = Ring::new(2).unwrap();
    ring.report(Status::SUBOPTIMAL_KHR);
    let a = ring
        .acquire(0, true, |_| {
            if ring.present(0).is_ok() || ring.release(&[0]) == Status::SUCCESS {
                return Status::ERROR_UNKNOWN;
            }
            Status::SUCCESS
        })
        .unwrap();
    assert!(a.suboptimal);
    let b = ring
        .acquire(0, false, |_| {
            ring.report(Status::ERROR_SURFACE_LOST_KHR);
            Status::SUCCESS
        })
        .unwrap();
    assert!(!b.suboptimal);
    assert_eq!(ring.release(&[a.index, b.index]), Status::SUCCESS);
    assert_eq!(
        ring.acquire(0, false, |_| panic!()),
        Err(Status::ERROR_SURFACE_LOST_KHR)
    );
}

#[test]
fn suboptimal_survives_an_empty_poll_and_is_consumed_on_one_success() {
    let ring = Ring::new(2).unwrap();
    let held = [take(&ring), take(&ring)];
    ring.report(Status::SUBOPTIMAL_KHR);
    assert_eq!(ring.acquire(0, false, |_| panic!()), Err(Status::NOT_READY));
    assert_eq!(ring.release(&held), Status::SUCCESS);
    assert!(
        ring.acquire(0, false, |_| Status::SUCCESS)
            .unwrap()
            .suboptimal
    );
    assert!(
        !ring
            .acquire(0, false, |_| Status::SUCCESS)
            .unwrap()
            .suboptimal
    );
}

#[test]
fn failed_or_abandoned_submission_wakes_waiters_without_advancing() {
    for abandon in [false, true] {
        let ring = Ring::new(2).unwrap();
        let pending = ring.present(take(&ring)).unwrap();
        take(&ring);
        let waiters: Vec<_> = (0..3)
            .map(|_| {
                let ring = Arc::clone(&ring);
                thread::spawn(move || ring.acquire(u64::MAX, false, |_| Status::SUCCESS))
            })
            .collect();
        let error = if abandon {
            drop(pending);
            Status::ERROR_UNKNOWN
        } else {
            assert_eq!(
                pending.submit(Lane::Call, |_| Status::ERROR_DEVICE_LOST),
                Status::ERROR_DEVICE_LOST
            );
            Status::ERROR_DEVICE_LOST
        };
        ring.report(Status::ERROR_OUT_OF_DATE_KHR);
        for waiter in waiters {
            assert_eq!(waiter.join().unwrap(), Err(error));
        }
        assert_eq!(ring.submitted(Lane::Call), 0);
    }
}

#[test]
fn a_held_image_comes_back_only_when_the_holder_lets_go() {
    for (result, next) in [
        (Status::SUCCESS, Ok(0)),
        (Status::ERROR_DEVICE_LOST, Err(Status::ERROR_DEVICE_LOST)),
    ] {
        let ring = Ring::new(2).unwrap();
        let pending = ring.present(take(&ring)).unwrap();
        take(&ring);
        let (status, held) = pending.submit_held(Lane::Copy, |_| result);
        assert_eq!(status, result);
        let submitted = u64::from(result == Status::SUCCESS);
        assert_eq!(ring.submitted(Lane::Copy), submitted);
        // The copy is submitted, but the image is not free yet.
        let poll = ring.acquire(0, false, |_| panic!());
        assert_eq!(poll, Err(next.err().unwrap_or(Status::NOT_READY)));
        thread::scope(|scope| {
            let game = scope.spawn(|| ring.acquire(u64::MAX, false, |_| Status::SUCCESS));
            drop(held);
            assert_eq!(game.join().unwrap().map(|image| image.index), next);
        });
    }
}

#[test]
fn concurrent_submits_use_independent_queues_and_publish_only_after_success() {
    let ring = Ring::new(3).unwrap();
    let pending = [Lane::Call, Lane::Private, Lane::Copy]
        .map(|lane| (ring.present(take(&ring)).unwrap(), lane));
    let barrier = std::sync::Barrier::new(3);
    thread::scope(|scope| {
        for (image, lane) in pending {
            let barrier = &barrier;
            let ring = &ring;
            scope.spawn(move || {
                assert_eq!(
                    image.submit(lane, |stamp| {
                        let submitted = ring.submitted(lane);
                        let poll = ring.acquire(0, false, |_| Status::SUCCESS);
                        barrier.wait();
                        assert_eq!(stamp, Stamp { lane, value: 1 });
                        assert_eq!(submitted, 0);
                        assert_eq!(poll, Err(Status::NOT_READY));
                        Status::SUCCESS
                    }),
                    Status::SUCCESS
                );
            });
        }
    });
    let mut seen = vec![];
    for _ in 0..3 {
        ring.acquire(0, false, |s| {
            seen.push(s.unwrap().lane as u32);
            Status::SUCCESS
        })
        .unwrap();
    }
    seen.sort();
    assert_eq!(seen, [0, 1, 2]);
}
