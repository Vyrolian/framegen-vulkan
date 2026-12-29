// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
use ash::vk::{self, Handle, Result as Status};
use fgvk_dispatch::{
    device::Bound,
    private::{Idle, Private, Timeline},
    queues::Queue,
    registry::Registry,
};
use std::{
    cell::{Cell, RefCell},
    ptr, slice,
};

#[derive(Debug, PartialEq)]
enum Call {
    Create(u64),
    Destroy(u64),
    Forward(usize),
    Submit {
        queue: u64,
        fence: u64,
        signals: Vec<u64>,
        values: Vec<u64>,
        wait_count: u32,
        waits: Vec<u64>,
    },
    Drain(u32),
    Queue(u64),
    Device(u64),
}

thread_local! {
    static CALLS: RefCell<Vec<Call>> = const { RefCell::new(Vec::new()) };
    static FAIL: Cell<bool> = const { Cell::new(false) };
    static FORWARD: Cell<bool> = const { Cell::new(false) };
    static LOST: Cell<u64> = const { Cell::new(0) };
}
fn record(call: Call) {
    CALLS.with_borrow_mut(|calls| calls.push(call));
}

unsafe extern "system" fn create(
    _: vk::Device,
    info: *const vk::SemaphoreCreateInfo<'_>,
    _: *const vk::AllocationCallbacks<'_>,
    output: *mut vk::Semaphore,
) -> Status {
    // SAFETY: the private owner always supplies a semaphore type node.
    unsafe {
        let node = &*(*info).p_next.cast::<vk::SemaphoreTypeCreateInfo<'_>>();
        if node.semaphore_type != vk::SemaphoreType::TIMELINE {
            return Status::ERROR_FEATURE_NOT_PRESENT;
        }
        record(Call::Create(node.initial_value));
        if FAIL.get() {
            return Status::ERROR_OUT_OF_HOST_MEMORY;
        }
        output.write(vk::Semaphore::from_raw(77));
    }
    Status::SUCCESS
}

unsafe extern "system" fn destroy(
    _: vk::Device,
    handle: vk::Semaphore,
    _: *const vk::AllocationCallbacks<'_>,
) {
    record(Call::Destroy(handle.as_raw()));
}

unsafe extern "system" fn submit(
    queue: vk::Queue,
    _: u32,
    info: *const vk::SubmitInfo<'_>,
    fence: vk::Fence,
) -> Status {
    if FORWARD.get() {
        record(Call::Forward(info as usize));
    } else {
        // SAFETY: only augmented submissions are inspected here. Both
        // signal arrays contain at least the private timeline entry.
        unsafe {
            let request = &*info;
            let timeline = &*request.p_next.cast::<vk::TimelineSemaphoreSubmitInfo<'_>>();
            let signals = slice::from_raw_parts(
                request.p_signal_semaphores,
                request.signal_semaphore_count as usize,
            );
            let values = slice::from_raw_parts(
                timeline.p_signal_semaphore_values,
                timeline.signal_semaphore_value_count as usize,
            );
            let waits = if timeline.wait_semaphore_value_count > 0 {
                slice::from_raw_parts(
                    timeline.p_wait_semaphore_values,
                    timeline.wait_semaphore_value_count as usize,
                )
                .to_vec()
            } else {
                Vec::new()
            };
            record(Call::Submit {
                queue: queue.as_raw(),
                fence: fence.as_raw(),
                signals: signals.iter().map(|s| s.as_raw()).collect(),
                values: values.to_vec(),
                wait_count: request.wait_semaphore_count,
                waits,
            });
        }
    }
    if FAIL.get() {
        Status::ERROR_DEVICE_LOST
    } else {
        Status::SUCCESS
    }
}

unsafe extern "system" fn wait(queue: vk::Queue) -> Status {
    record(Call::Queue(queue.as_raw()));
    if LOST.get() == queue.as_raw() {
        Status::ERROR_DEVICE_LOST
    } else {
        Status::SUCCESS
    }
}

unsafe extern "system" fn idle(device: vk::Device) -> Status {
    record(Call::Device(device.as_raw()));
    Status::SUCCESS
}

fn owner(compute: u64) -> Private {
    // SAFETY: all handles and operations are synthetic and thread-local.
    unsafe {
        Private::create(
            vk::Device::from_raw(10),
            vk::Queue::from_raw(2),
            Some(vk::Queue::from_raw(compute)),
            Some(Timeline { create, destroy }),
        )
    }
}

#[test]
fn retry_keeps_the_unsent_value_and_preserves_existing_arrays() {
    let private = owner(3);
    let signals = [5, 6, 7].map(vk::Semaphore::from_raw);
    let waits = [vk::Semaphore::from_raw(9)];
    let mut timeline = vk::TimelineSemaphoreSubmitInfo::default()
        .wait_semaphore_values(&[55])
        .signal_semaphore_values(&[0, 11, 12]);
    let info = vk::SubmitInfo::default()
        .signal_semaphores(&signals)
        .wait_semaphores(&waits)
        .wait_dst_stage_mask(&[vk::PipelineStageFlags::ALL_COMMANDS])
        .push_next(&mut timeline);
    // SAFETY: full backing arrays and fake submission functions.
    unsafe {
        for failed in [true, false] {
            FAIL.set(failed);
            let result = private.submit(submit, &info, vk::Fence::from_raw(8));
            assert_eq!(
                result,
                if failed {
                    Status::ERROR_DEVICE_LOST
                } else {
                    Status::SUCCESS
                }
            );
            assert_eq!(private.submitted().unwrap().1, u64::from(!failed));
        }
        assert_eq!(info.signal_semaphore_count, 3);
        assert_eq!(timeline.signal_semaphore_value_count, 3);
        let binary = vk::SubmitInfo::default().signal_semaphores(&signals[..2]);
        assert_eq!(
            private.submit(submit, &binary, vk::Fence::null()),
            Status::SUCCESS
        );
        private.retire();
    }
    let expected = || Call::Submit {
        queue: 2,
        fence: 8,
        signals: vec![5, 6, 7, 77],
        values: vec![0, 11, 12, 1],
        wait_count: 1,
        waits: vec![55],
    };
    assert_eq!(
        CALLS.take(),
        [
            Call::Create(0),
            expected(),
            expected(),
            Call::Submit {
                queue: 2,
                fence: 0,
                signals: vec![5, 6, 77],
                values: vec![0, 0, 2],
                wait_count: 0,
                waits: vec![]
            },
            Call::Destroy(77)
        ]
    );
}

#[test]
fn unsupported_chains_and_missing_tail_forward_the_original_pointer() {
    FORWARD.set(true);
    let private = owner(2);
    let unknown = vk::BaseInStructure::default();
    let nested = vk::TimelineSemaphoreSubmitInfo {
        p_next: ptr::from_ref(&unknown).cast(),
        ..Default::default()
    };
    let mismatch = vk::TimelineSemaphoreSubmitInfo::default().signal_semaphore_values(&[4]);
    for node in [
        ptr::from_ref(&unknown).cast(),
        ptr::from_ref(&nested).cast(),
        ptr::from_ref(&mismatch).cast(),
    ] {
        let info = vk::SubmitInfo {
            p_next: node,
            ..Default::default()
        };
        // SAFETY: these defensive inputs reach a pointer-only fake lower.
        let result = unsafe { private.submit(submit, &info, vk::Fence::null()) };
        assert_eq!(result, Status::SUCCESS);
        assert_eq!(
            CALLS.take().last(),
            Some(&Call::Forward(ptr::from_ref(&info) as usize))
        );
    }
    assert_eq!(private.submitted().unwrap().1, 0);
    // SAFETY: the fake lower holds no resources beyond each call.
    unsafe { private.retire() };
    FAIL.set(true);
    let private = owner(2);
    FAIL.set(false);
    assert!(private.submitted().is_none());
    let info = vk::SubmitInfo::default();
    // SAFETY: submission is synchronous and no real semaphore was created.
    unsafe {
        assert_eq!(
            private.submit(submit, &info, vk::Fence::null()),
            Status::SUCCESS
        );
        private.retire();
    }
    assert_eq!(
        CALLS.take(),
        [
            Call::Destroy(77),
            Call::Create(0),
            Call::Forward(ptr::from_ref(&info) as usize)
        ]
    );
}

#[test]
fn every_successful_submission_advances_the_tail_by_one() {
    let private = owner(3);
    // SAFETY: empty synthetic submissions never touch GPU resources.
    unsafe {
        for value in 1..=17 {
            assert_eq!(
                private.submit(submit, &vk::SubmitInfo::default(), vk::Fence::null()),
                Status::SUCCESS
            );
            assert_eq!(private.submitted().unwrap().1, value);
        }
        private.retire();
    }
}

#[test]
fn drain_precedes_idle_and_unknown_queues_pass_through() {
    let live = Registry::default();
    live.publish(vk::SwapchainKHR::from_raw(1), Some(42))
        .unwrap();
    live.publish(vk::SwapchainKHR::from_raw(2), None).unwrap();
    let application = [Bound {
        location: Queue {
            family: 0,
            index: 0,
        },
        handle: vk::Queue::from_raw(1),
    }];
    for compute in [2, 3] {
        let private = owner(compute);
        let owner = Idle {
            device: vk::Device::from_raw(10),
            private: Some(&private),
            application: &application,
            live: &live,
        };
        let drain = |ctx: &mut u32| record(Call::Drain(*ctx));
        // SAFETY: no real workers or GPU operations exist in this fixture.
        unsafe {
            assert_eq!(
                owner.queue_idle(vk::Queue::from_raw(4), wait, drain),
                Status::SUCCESS
            );
            assert_eq!(CALLS.take(), [Call::Create(0), Call::Queue(4)]);
            assert_eq!(owner.device_idle(idle, drain), Status::SUCCESS);
            assert_eq!(CALLS.take(), [Call::Drain(42), Call::Device(10)]);
            LOST.set(0);
            assert_eq!(private.private_idle(wait), Status::SUCCESS);
            let mut queues = vec![Call::Queue(2)];
            if compute != 2 {
                queues.push(Call::Queue(3));
            }
            assert_eq!(CALLS.take(), queues);
            for lost in [0, 2, 3] {
                LOST.set(lost);
                let status = owner.queue_idle(application[0].handle, wait, drain);
                let mut expected = vec![Call::Drain(42), Call::Queue(2)];
                if lost != 2 && compute != 2 {
                    expected.push(Call::Queue(3));
                }
                if lost == 2 || (lost == 3 && compute == 3) {
                    assert_eq!(status, Status::ERROR_DEVICE_LOST);
                } else {
                    assert_eq!(status, Status::SUCCESS);
                    expected.push(Call::Queue(1));
                }
                assert_eq!(CALLS.take(), expected);
            }
            private.retire();
            assert_eq!(CALLS.take(), [Call::Destroy(77)]);
        }
    }
}

#[test]
fn multiple_producers_share_one_sequence_without_gaps() {
    let private = owner(3);
    let mut values = std::thread::scope(|scope| {
        let mut producers = Vec::new();
        for _ in 0..4 {
            producers.push(scope.spawn(|| {
                for _ in 0..128 {
                    // SAFETY: each synthetic submission has empty arrays.
                    let result = unsafe {
                        private.submit(submit, &vk::SubmitInfo::default(), vk::Fence::null())
                    };
                    assert_eq!(result, Status::SUCCESS);
                }
                CALLS
                    .take()
                    .into_iter()
                    .map(|call| {
                        let Call::Submit { values, .. } = call else {
                            panic!("unexpected operation")
                        };
                        values[0]
                    })
                    .collect::<Vec<_>>()
            }));
        }
        producers
            .into_iter()
            .flat_map(|producer| producer.join().unwrap())
            .collect::<Vec<_>>()
    });
    values.sort_unstable();
    assert!(values.into_iter().eq(1..=512));
    assert_eq!(private.submitted().unwrap().1, 512);
    // SAFETY: all producers have joined, with no GPU work pending.
    unsafe { private.retire() };
}
