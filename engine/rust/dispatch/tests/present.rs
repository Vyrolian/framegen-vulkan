// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
use ash::vk::{self, Handle, Result as Status};
use fgvk_dispatch::{
    present::{dispatch, Lower},
    registry::Registry,
};
use std::{cell::RefCell, ptr};

#[derive(Debug, PartialEq)]
enum Call {
    Forward(u64, usize, usize, u32),
    Signal(u64, u32, bool, u64),
}

thread_local! {
    static CALLS: RefCell<Vec<Call>> = const {RefCell::new(Vec::new())};
}

fn take() -> Vec<Call> {
    CALLS.with(|log| log.take())
}

unsafe extern "system" fn forward(queue: vk::Queue, info: *const vk::PresentInfoKHR<'_>) -> Status {
    // SAFETY: all test descriptions use initialized storage for their full count.
    let data = unsafe { &*info };
    CALLS.with(|log| {
        log.borrow_mut().push(Call::Forward(
            queue.as_raw(),
            info as usize,
            data.p_next as usize,
            data.wait_semaphore_count,
        ))
    });
    if !data.p_results.is_null() {
        for i in 0..data.swapchain_count as usize {
            // SAFETY: the test supplies one output per swapchain.
            unsafe {
                data.p_results.add(i).write(if i == 0 {
                    Status::SUCCESS
                } else {
                    Status::SUBOPTIMAL_KHR
                })
            };
        }
    }
    Status::SUBOPTIMAL_KHR
}

unsafe extern "system" fn signal(
    queue: vk::Queue,
    count: u32,
    submits: *const vk::SubmitInfo<'_>,
    fence: vk::Fence,
) -> Status {
    CALLS.with(|log| {
        log.borrow_mut().push(Call::Signal(
            queue.as_raw(),
            count,
            submits.is_null(),
            fence.as_raw(),
        ))
    });
    if fence.as_raw() == 11 {
        Status::ERROR_DEVICE_LOST
    } else {
        Status::SUCCESS
    }
}

const LOWER: Lower = Lower {
    present: forward,
    submit: signal,
};

fn registry() -> Registry<()> {
    let live = Registry::default();
    for key in 1..=4 {
        live.publish(vk::SwapchainKHR::from_raw(key), (key == 1).then_some(()))
            .unwrap();
    }
    live
}
fn queue() -> vk::Queue {
    vk::Queue::from_raw(44)
}

#[test]
fn native_forwarding_preserves_the_application_pointer_and_chain() {
    let swaps = [2, 3].map(vk::SwapchainKHR::from_raw);
    let mut results = [Status::ERROR_UNKNOWN; 2];
    let waits = [vk::Semaphore::from_raw(6)];
    let mut next = vk::PresentIdKHR::default().present_ids(&[12, 13]);
    let info = vk::PresentInfoKHR::default()
        .swapchains(&swaps)
        .image_indices(&[4, 5])
        .wait_semaphores(&waits)
        .results(&mut results)
        .push_next(&mut next);
    let expected = Call::Forward(44, ptr::from_ref(&info) as usize, info.p_next as usize, 1);
    // SAFETY: initialized arrays live for the whole call. All dispatch is fake.
    let status = unsafe {
        dispatch(queue(), &info, &LOWER, &registry(), |_, _| {
            panic!("managed native batch")
        })
    };
    assert_eq!(status, Status::SUBOPTIMAL_KHR);
    assert_eq!(take(), [expected]);
    assert_eq!(results, [Status::SUCCESS, Status::SUBOPTIMAL_KHR]);
}

#[test]
fn mixed_batch_never_forwards_waits_and_signals_only_owned_fences() {
    let swaps = [2, 0, 1, 3, 4].map(vk::SwapchainKHR::from_raw);
    let mut results = [Status::SUCCESS; 5];
    let waits = [vk::Semaphore::from_raw(6)];
    // A shorter list tests defensive handling without an out-of-bounds read.
    let fences = [10, 12, 13, 0].map(vk::Fence::from_raw);
    let mut fence = vk::SwapchainPresentFenceInfoEXT::default().fences(&fences);
    let mut ids = vk::PresentIdKHR::default().present_ids(&[1, 2, 3, 4, 5]);
    let info = vk::PresentInfoKHR::default()
        .swapchains(&swaps)
        .image_indices(&[0; 5])
        .wait_semaphores(&waits)
        .results(&mut results)
        .push_next(&mut fence)
        .push_next(&mut ids);
    let mut entered = false;
    // SAFETY: both advertised array lengths have matching backing storage.
    let status = unsafe {
        dispatch(queue(), &info, &LOWER, &registry(), |_, _| {
            entered = true;
            Status::SUCCESS
        })
    };
    assert!(!entered);
    assert_eq!(status, Status::ERROR_UNKNOWN);
    assert_eq!(results, [Status::ERROR_UNKNOWN; 5]);
    assert_eq!(
        take(),
        [Call::Signal(44, 0, true, 10), Call::Signal(44, 0, true, 13)]
    );
}

#[test]
fn rejected_batch_stops_signaling_at_device_loss() {
    let swaps = [1, 2].map(vk::SwapchainKHR::from_raw);
    let mut results = [Status::SUCCESS; 2];
    let fences = [11, 13].map(vk::Fence::from_raw);
    let mut fence = vk::SwapchainPresentFenceInfoEXT::default().fences(&fences);
    let info = vk::PresentInfoKHR::default()
        .swapchains(&swaps)
        .image_indices(&[0; 2])
        .results(&mut results)
        .push_next(&mut fence);
    // SAFETY: both swaps have a fence and writable result.
    let status = unsafe { dispatch(queue(), &info, &LOWER, &registry(), |_, _| unreachable!()) };
    assert_eq!(status, Status::ERROR_DEVICE_LOST);
    assert_eq!(results, [status; 2]);
    assert_eq!(take(), [Call::Signal(44, 0, true, 11)]);
}

#[test]
fn managed_fence_transfers_once_even_on_unwind() {
    for handed in [false, true] {
        for unwind in [false, true] {
            let swaps = [vk::SwapchainKHR::from_raw(1)];
            let waits = [7, 8].map(vk::Semaphore::from_raw);
            let fences = [vk::Fence::from_raw(10)];
            let mut next = vk::SwapchainPresentFenceInfoEXT::default().fences(&fences);
            let mut results = [Status::SUCCESS];
            let info = vk::PresentInfoKHR::default()
                .swapchains(&swaps)
                .image_indices(&[9])
                .wait_semaphores(&waits)
                .results(&mut results)
                .push_next(&mut next);
            let mut observed = None;
            // SAFETY: all extension, input and result arrays span their declared counts.
            let status = unsafe {
                dispatch(queue(), &info, &LOWER, &registry(), |_, call| {
                    observed = Some((
                        call.queue,
                        call.image,
                        call.swapchain,
                        call.waits.to_vec(),
                        call.chain,
                    ));
                    if handed {
                        call.hand_off();
                    }
                    if unwind {
                        panic!("simulated transport panic");
                    }
                    Status::ERROR_OUT_OF_DATE_KHR
                })
            };
            assert_eq!(
                observed,
                Some((queue(), 9, swaps[0], waits.to_vec(), info.p_next))
            );
            assert_eq!(
                status,
                // Consumed waits leave only errors under which they execute.
                if unwind && !handed {
                    Status::ERROR_UNKNOWN
                } else {
                    Status::ERROR_OUT_OF_DATE_KHR
                }
            );
            assert_eq!(results, [status]);
            if handed {
                assert!(take().is_empty());
            } else {
                assert_eq!(take(), [Call::Signal(44, 0, true, 10)]);
            }
        }
    }
}

#[test]
fn rejected_placement_cannot_resubmit_a_source_fence() {
    let swaps = [vk::SwapchainKHR::from_raw(1)];
    for (id, expected) in [
        (10, Status::ERROR_OUT_OF_DATE_KHR),
        (11, Status::ERROR_DEVICE_LOST),
    ] {
        let fences = [vk::Fence::from_raw(id)];
        let mut next = vk::SwapchainPresentFenceInfoEXT::default().fences(&fences);
        let info = vk::PresentInfoKHR::default()
            .swapchains(&swaps)
            .image_indices(&[0])
            .push_next(&mut next);
        // SAFETY: the mock submit records the single application fence.
        let status = unsafe {
            dispatch(queue(), &info, &LOWER, &registry(), |_, call| {
                call.consume_waits();
                if let Err(error) = call.signal_source(LOWER.submit, fences[0]) {
                    return error;
                }
                // Failure polling the real reservation after accepting the fence.
                Status::ERROR_OUT_OF_HOST_MEMORY
            })
        };
        assert_eq!(status, expected);
        assert_eq!(take(), [Call::Signal(44, 0, true, id)]);
    }
}

#[test]
fn missing_mapping_empty_and_optional_arrays() {
    let swaps = [vk::SwapchainKHR::from_raw(1)];
    let valid = vk::PresentInfoKHR::default()
        .swapchains(&swaps)
        .image_indices(&[2]);
    // SAFETY: explicit null and empty inputs are handled before dereferencing.
    unsafe {
        for info in [ptr::null(), &vk::PresentInfoKHR::default(), &valid] {
            assert_eq!(
                dispatch(queue(), info, &LOWER, &Registry::<()>::default(), |_, _| {
                    Status::SUCCESS
                }),
                Status::ERROR_INITIALIZATION_FAILED
            );
        }
        assert_eq!(
            dispatch(queue(), &valid, &LOWER, &registry(), |_, call| {
                assert!(call.waits.is_empty());
                Status::SUCCESS
            }),
            Status::SUCCESS
        );
    }
    assert!(take().is_empty());
}

#[test]
fn panic_quarantines_one_context_but_preserves_fence_and_retirement_ownership() {
    use fgvk_dispatch::registry::Removed;
    let live = Registry::default();
    let swaps = [vk::SwapchainKHR::from_raw(1)];
    live.publish(swaps[0], Some(0)).unwrap();
    let fences = [vk::Fence::from_raw(10)];
    let mut next = vk::SwapchainPresentFenceInfoEXT::default().fences(&fences);
    let info = vk::PresentInfoKHR::default()
        .swapchains(&swaps)
        .image_indices(&[1])
        .push_next(&mut next);
    for expected in [Status::ERROR_UNKNOWN, Status::ERROR_INITIALIZATION_FAILED] {
        // SAFETY: all application storage is live and the queue is fake.
        let status = unsafe {
            dispatch(queue(), &info, &LOWER, &live, |state, _| {
                *state += 1;
                panic!("private transport failed");
            })
        };
        assert_eq!(status, expected);
        assert_eq!(take(), [Call::Signal(44, 0, true, 10)]);
    }
    assert!(matches!(
        live.remove(swaps[0]),
        Some(Removed::Managed {
            context: 1,
            poisoned: true
        })
    ));
}

#[test]
fn consumed_waits_restrict_the_reported_errors() {
    let oom = Status::ERROR_OUT_OF_DEVICE_MEMORY;
    let outdated = Status::ERROR_OUT_OF_DATE_KHR;
    for (returned, consumed, expected) in [
        (oom, false, oom),
        (oom, true, outdated),
        (Status::ERROR_UNKNOWN, true, outdated),
        (Status::SUBOPTIMAL_KHR, true, Status::SUBOPTIMAL_KHR),
        (
            Status::ERROR_SURFACE_LOST_KHR,
            true,
            Status::ERROR_SURFACE_LOST_KHR,
        ),
        (Status::ERROR_DEVICE_LOST, true, Status::ERROR_DEVICE_LOST),
    ] {
        let swaps = [vk::SwapchainKHR::from_raw(1)];
        let info = vk::PresentInfoKHR::default()
            .swapchains(&swaps)
            .image_indices(&[0]);
        // SAFETY: both arrays contain the one declared entry.
        let status = unsafe {
            dispatch(queue(), &info, &LOWER, &registry(), |_, call| {
                if consumed {
                    call.consume_waits();
                }
                returned
            })
        };
        assert_eq!(status, expected);
    }
}
