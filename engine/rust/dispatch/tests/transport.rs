// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
use ash::vk::{self, Handle, Result as Status};
use fgvk_dispatch::{
    images::Lane,
    private::{Private, Timeline},
    transport::{Commands, CopyTarget, Pool},
};
use std::{cell::RefCell, collections::VecDeque, slice, sync::Arc};

#[derive(Debug, PartialEq, Eq)]
struct Submit {
    queue: u64,
    waits: Vec<(u64, u64)>,
    signals: Vec<(u64, u64)>,
    commands: Vec<u64>,
    fence: u64,
    all_commands: bool,
}

#[derive(Default)]
struct Driver {
    created: u64,
    fail_at: u64,
    destroyed: Vec<u64>,
    submits: Vec<Submit>,
    outcomes: VecDeque<Status>,
    reads: Vec<u64>,
    counters: VecDeque<Result<u64, Status>>,
    imported: Vec<u64>,
    reject: bool,
}
thread_local! { static DRIVER: RefCell<Driver> = RefCell::default(); }

fn driver<R>(op: impl FnOnce(&mut Driver) -> R) -> R {
    DRIVER.with_borrow_mut(op)
}
fn sem(id: u64) -> vk::Semaphore {
    vk::Semaphore::from_raw(id)
}
fn fence(id: u64) -> vk::Fence {
    vk::Fence::from_raw(id)
}

unsafe extern "system" fn create(
    _: vk::Device,
    _: *const vk::SemaphoreCreateInfo<'_>,
    _: *const vk::AllocationCallbacks<'_>,
    output: *mut vk::Semaphore,
) -> Status {
    driver(|d| {
        d.created += 1;
        if d.fail_at == d.created {
            return Status::ERROR_OUT_OF_DEVICE_MEMORY;
        }
        // SAFETY: the owner provides a semaphore output slot.
        unsafe { output.write(sem(100 + d.created)) };
        Status::SUCCESS
    })
}

unsafe extern "system" fn destroy(
    _: vk::Device,
    handle: vk::Semaphore,
    _: *const vk::AllocationCallbacks<'_>,
) {
    driver(|d| d.destroyed.push(handle.as_raw()));
}

unsafe extern "system" fn counter(_: vk::Device, handle: vk::Semaphore, value: *mut u64) -> Status {
    driver(|d| {
        d.reads.push(handle.as_raw());
        match d.counters.pop_front().unwrap_or(Err(Status::ERROR_UNKNOWN)) {
            Ok(v) => {
                // SAFETY: the caller provides one counter destination.
                unsafe { value.write(v) };
                Status::SUCCESS
            }
            Err(e) => e,
        }
    })
}

unsafe extern "system" fn import(
    _: vk::Device,
    input: *const vk::ImportSemaphoreFdInfoKHR<'_>,
) -> Status {
    // SAFETY: the adapter supplies a complete import descriptor.
    let input = unsafe { &*input };
    if input.fd != -1
        || input.flags != vk::SemaphoreImportFlags::TEMPORARY
        || input.handle_type != vk::ExternalSemaphoreHandleTypeFlags::SYNC_FD
    {
        return Status::ERROR_UNKNOWN;
    }
    driver(|d| {
        d.imported.push(input.semaphore.as_raw());
        if d.reject {
            Status::ERROR_INVALID_EXTERNAL_HANDLE
        } else {
            Status::SUCCESS
        }
    })
}

unsafe fn array<'a, T>(p: *const T, count: u32) -> &'a [T] {
    if count == 0 {
        &[]
    } else {
        // SAFETY: the synchronous caller supplies a matching array.
        unsafe { slice::from_raw_parts(p, count as usize) }
    }
}

unsafe extern "system" fn submit(
    queue: vk::Queue,
    count: u32,
    request: *const vk::SubmitInfo<'_>,
    fence: vk::Fence,
) -> Status {
    if count != 1 {
        return Status::ERROR_UNKNOWN;
    }
    // SAFETY: the transport's timeline node and arrays live for this call.
    unsafe {
        let r = &*request;
        let t = &*r.p_next.cast::<vk::TimelineSemaphoreSubmitInfo<'_>>();
        if t.wait_semaphore_value_count != r.wait_semaphore_count
            || t.signal_semaphore_value_count != r.signal_semaphore_count
        {
            return Status::ERROR_UNKNOWN;
        }
        let pairs = |handles, values, n| {
            array::<vk::Semaphore>(handles, n)
                .iter()
                .zip(array::<u64>(values, n))
                .map(|(h, &v)| (h.as_raw(), v))
                .collect()
        };
        driver(|d| {
            d.submits.push(Submit {
                queue: queue.as_raw(),
                waits: pairs(
                    r.p_wait_semaphores,
                    t.p_wait_semaphore_values,
                    r.wait_semaphore_count,
                ),
                signals: pairs(
                    r.p_signal_semaphores,
                    t.p_signal_semaphore_values,
                    r.signal_semaphore_count,
                ),
                commands: array(r.p_command_buffers, r.command_buffer_count)
                    .iter()
                    .map(|c| c.as_raw())
                    .collect(),
                fence: fence.as_raw(),
                all_commands: array(r.p_wait_dst_stage_mask, r.wait_semaphore_count)
                    .iter()
                    .all(|&s| s == vk::PipelineStageFlags::ALL_COMMANDS),
            });
            d.outcomes.pop_front().unwrap_or(Status::SUCCESS)
        })
    }
}

fn private() -> Arc<Private> {
    // SAFETY: test device and commands are thread-local fakes.
    Arc::new(unsafe {
        Private::create(
            vk::Device::from_raw(9),
            vk::Queue::from_raw(1),
            Some(vk::Queue::from_raw(3)),
            Some(Timeline { create, destroy }),
        )
    })
}
fn pool(owner: &Arc<Private>, host: bool) -> Result<Arc<Pool>, Status> {
    let commands = Commands {
        timeline: Timeline { create, destroy },
        submit,
        counter: Some(counter),
        import: host.then_some(import),
    };
    // SAFETY: a single simulated device owns all handles.
    unsafe { Pool::create(2, owner.clone(), Some(vk::Queue::from_raw(2)), commands) }
}

fn retire(images: Arc<Pool>, owner: Arc<Private>) {
    // SAFETY: fake submits do not retain handles or work.
    unsafe {
        Arc::into_inner(images).unwrap().retire();
        Arc::into_inner(owner).unwrap().retire();
    }
}

#[test]
fn partially_allocated_timelines_are_rolled_back() {
    let owner = private();
    driver(|d| d.fail_at = 4);
    assert_eq!(
        pool(&owner, true).err(),
        Some(Status::ERROR_OUT_OF_DEVICE_MEMORY)
    );
    // SAFETY: no submission was made.
    unsafe { Arc::into_inner(owner).unwrap().retire() };
    assert_eq!(DRIVER.take().destroyed, [103, 102, 101]);
}

#[test]
fn copy_signals_the_selected_lane_and_reacquire_waits_for_exactly_that_stamp() {
    for (lane, queue, release) in [
        (Lane::Call, 2, 103),
        (Lane::Private, 1, 102),
        (Lane::Copy, 3, 104),
    ] {
        let owner = private();
        let images = pool(&owner, false).unwrap();
        // SAFETY: handles are simulated. The fake lower copies all arrays immediately.
        unsafe {
            let first = images.acquire(0, sem(10), fence(0), false).unwrap();
            let second = images.acquire(0, sem(0), fence(11), false).unwrap();
            let job = images.present(first.index).unwrap();
            let target = CopyTarget {
                index: 5,
                acquired: sem(15),
                copied: sem(16),
                command: vk::CommandBuffer::from_raw(17),
                fence: fence(18),
            };
            assert_eq!(
                job.copy(lane, &[sem(10), sem(12), sem(13), sem(14)], target),
                Status::SUCCESS
            );
            assert_eq!(images.submitted(lane), Some((sem(release), 1)));
            assert_eq!(
                images.acquire(0, sem(19), fence(20), true).unwrap(),
                fgvk_dispatch::images::Acquired {
                    index: first.index,
                    suboptimal: true
                }
            );
            assert_eq!(
                images.release(&[first.index, second.index]),
                Status::SUCCESS
            );
        }
        let mut outputs = vec![(16, 0), (release, 1)];
        if lane == Lane::Private {
            outputs.push((101, 1));
        }
        assert_eq!(
            owner.submitted().unwrap().1,
            u64::from(lane == Lane::Private)
        );
        retire(images, owner);
        let d = DRIVER.take();
        assert_eq!(d.submits.len(), 4);
        assert_eq!(d.submits[0].signals, [(10, 0)]);
        assert_eq!(d.submits[1].fence, 11);
        assert!(d.submits[1].signals.is_empty());
        assert_eq!(
            d.submits[2],
            Submit {
                queue,
                waits: vec![(10, 0), (12, 0), (13, 0), (14, 0), (15, 0)],
                signals: outputs,
                commands: vec![17],
                fence: 18,
                all_commands: true
            }
        );
        assert_eq!(
            d.submits[3],
            Submit {
                queue: 1,
                waits: vec![(release, 1)],
                signals: vec![(19, 0)],
                commands: vec![],
                fence: 20,
                all_commands: true
            }
        );
        assert_eq!(d.destroyed, [104, 103, 102, 101]);
    }
}

#[test]
fn host_acquire_needs_both_completed_counters_and_no_fence() {
    for (observations, host) in [
        (vec![Ok(1), Ok(1)], true),
        (vec![Ok(1), Ok(0)], false),
        (vec![Ok(0)], false),
        (vec![Err(Status::ERROR_DEVICE_LOST)], false),
    ] {
        let owner = private();
        let images = pool(&owner, true).unwrap();
        let reads = observations.len();
        driver(|d| d.counters = observations.into());
        // SAFETY: all application signals and waits are simulated.
        unsafe {
            images.acquire(0, sem(20), fence(0), false).unwrap();
            images.acquire(0, sem(0), fence(21), false).unwrap();
            let job = images.present(0).unwrap();
            assert_eq!(job.release(&[sem(20)], fence(0)), Status::SUCCESS);
            assert_eq!(
                images.acquire(0, sem(22), fence(0), false).unwrap().index,
                0
            );
        }
        assert_eq!(images.acquire_counts(), if host { (2, 1) } else { (1, 2) });
        retire(images, owner);
        let d = DRIVER.take();
        assert_eq!(d.reads, [102, 101][..reads]);
        if host {
            assert_eq!(d.imported, [20, 22]);
            assert_eq!(d.submits.len(), 2);
        } else {
            assert_eq!(d.imported, [20]);
            assert_eq!(d.submits.len(), 3);
            assert_eq!(d.submits[2].waits, [(102, 1)]);
        }
    }
}

#[test]
fn import_failure_disables_host_signals_for_every_pool_on_the_device() {
    let owner = private();
    let images = pool(&owner, true).unwrap();
    let other = pool(&owner, true).unwrap();
    driver(|d| d.reject = true);
    // SAFETY: simulated imports only. No GPU operation can remain pending.
    unsafe {
        images.acquire(0, sem(20), fence(0), false).unwrap();
        driver(|d| d.reject = false);
        other.acquire(0, sem(21), fence(0), false).unwrap();
        Arc::into_inner(other).unwrap().retire();
    }
    retire(images, owner);
    let d = DRIVER.take();
    assert_eq!(d.imported, [20]);
    assert_eq!(d.submits.len(), 2);
    assert!(d.reads.is_empty());
}

#[test]
fn targeted_copies_and_fenceless_releases_retry_one_rejected_allocation() {
    for copy in [true, false] {
        let owner = private();
        let images = pool(&owner, false).unwrap();
        // SAFETY: the driver fixture only records these handles.
        unsafe {
            let image = images.acquire(0, sem(11), fence(0), false).unwrap();
            let job = images.present(image.index).unwrap();
            driver(|d| d.outcomes = [Status::ERROR_OUT_OF_HOST_MEMORY, Status::SUCCESS].into());
            let status = if copy {
                let target = CopyTarget {
                    index: 1,
                    acquired: sem(12),
                    copied: sem(13),
                    command: vk::CommandBuffer::from_raw(14),
                    fence: fence(15),
                };
                job.copy(Lane::Private, &[sem(11)], target)
            } else {
                job.release(&[sem(11)], fence(0))
            };
            assert_eq!(status, Status::SUCCESS);
            assert_eq!(owner.submitted(), Some((sem(101), 1)));
        }
        retire(images, owner);
        let d = DRIVER.take();
        assert_eq!(d.submits.len(), 3);
        assert_eq!(d.submits[1], d.submits[2]);
    }
}

#[test]
fn fenced_release_retries_allocation_errors_once_and_failed_acquire_is_sticky() {
    let owner = private();
    let images = pool(&owner, false).unwrap();
    // SAFETY: the driver fixture returns controlled submission errors.
    unsafe {
        images.acquire(0, sem(11), fence(0), false).unwrap();
        driver(|d| {
            d.outcomes = [
                Status::ERROR_OUT_OF_DEVICE_MEMORY,
                Status::SUCCESS,
                Status::ERROR_DEVICE_LOST,
            ]
            .into()
        });
        let job = images.present(0).unwrap();
        assert_eq!(job.release(&[sem(11)], fence(21)), Status::SUCCESS);
        assert_eq!(owner.submitted().unwrap().1, 1);
        for _ in 0..2 {
            assert_eq!(
                images.acquire(0, sem(13), fence(0), false),
                Err(Status::ERROR_DEVICE_LOST)
            );
        }
    }
    retire(images, owner);
    let d = DRIVER.take();
    assert_eq!(d.submits.len(), 4);
    assert_eq!(d.submits[1], d.submits[2]);
    assert_eq!(d.submits[1].signals, [(102, 1), (101, 1)]);
    assert_eq!(d.submits[1].fence, 21);
}

#[path = "transport/wsi.rs"]
mod wsi;

#[test]
fn rejected_present_drains_only_the_copy_wait_and_publishes_only_on_success() {
    for last in [Status::SUCCESS, Status::ERROR_OUT_OF_DEVICE_MEMORY] {
        let owner = private();
        let images = pool(&owner, false).unwrap();
        let error = Status::ERROR_OUT_OF_HOST_MEMORY;
        // SAFETY: fake driver accepts the copy and rejects its presentation
        // without consuming the signal or associating the presentation fence.
        unsafe {
            let image = images.acquire(0, sem(11), fence(0), false).unwrap();
            let job = images.present(image.index).unwrap();
            let target = CopyTarget {
                index: 1,
                acquired: sem(12),
                copied: sem(13),
                command: vk::CommandBuffer::from_raw(14),
                fence: fence(15),
            };
            assert_eq!(job.copy(Lane::Private, &[sem(11)], target), Status::SUCCESS);
            driver(|d| d.outcomes = [error, last].into());
            assert_eq!(images.drain_rejected(error, sem(13), fence(16)), last);
            let submitted = if last == Status::SUCCESS { 2 } else { 1 };
            assert_eq!(images.submitted(Lane::Private), Some((sem(102), submitted)));
            assert_eq!(owner.submitted(), Some((sem(101), submitted)));
            assert_eq!(images.acquire(0, sem(17), fence(0), false), Err(error));
        }
        retire(images, owner);
        let d = DRIVER.take();
        assert_eq!(d.submits.len(), 4);
        assert_eq!(d.submits[2], d.submits[3]);
        assert_eq!(
            d.submits[2],
            Submit {
                queue: 1,
                waits: vec![(13, 0)],
                signals: vec![(102, 2), (101, 2)],
                commands: vec![],
                fence: 16,
                all_commands: true,
            }
        );
    }
}
