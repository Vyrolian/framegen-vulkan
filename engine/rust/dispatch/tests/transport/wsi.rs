// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
use super::*;
use fgvk_dispatch::{
    registry::{Entry, Registry, Removed},
    wsi::{Application, Device, Images},
};
use std::{ptr, sync::mpsc, thread, time::Duration};

#[derive(Debug, Default)]
struct Worker {
    retired: bool,
    delay: Option<u64>,
    held: Vec<(u64, bool)>,
    observed: usize,
    first: Option<Status>,
    polled: Option<mpsc::Sender<()>>,
}

impl Application for Worker {
    fn retired(&self) -> bool {
        self.retired
    }
    fn release_in_ns(&mut self) -> Option<u64> {
        self.delay
    }
    fn released(&mut self, held: u64, expired: bool) {
        self.held.push((held, expired));
    }
    fn poll(&mut self) -> Status {
        self.observed += 1;
        if let Some(tx) = self.polled.take() {
            tx.send(()).unwrap();
        }
        self.first.take().unwrap_or(Status::SUCCESS)
    }
}

fn handle() -> vk::SwapchainKHR {
    vk::SwapchainKHR::from_raw(5)
}
fn device(live: &Registry<Worker>) -> Device<'_, Worker> {
    Device {
        live,
        handle: vk::Device::from_raw(9),
    }
}
fn app_handles() -> [vk::Image; 2] {
    [vk::Image::from_raw(71), vk::Image::from_raw(72)]
}
fn internal(run: impl FnOnce(&Device<'_, Worker>, &Arc<Pool>)) {
    let owner = private();
    let images = pool(&owner, false).unwrap();
    let live = Registry::default();
    let binding = Images::new(&images, Box::new(app_handles())).unwrap();
    live.publish_internal(handle(), Worker::default(), &binding)
        .unwrap();
    run(&device(&live), &images);
    assert!(matches!(
        live.remove(handle()),
        Some(Removed::Managed { .. })
    ));
    drop(binding);
    retire(images, owner);
}

unsafe extern "system" fn lower(
    _: vk::Device,
    _: vk::SwapchainKHR,
    timeout: u64,
    _: vk::Semaphore,
    _: vk::Fence,
    index: *mut u32,
) -> Status {
    if timeout == 0 {
        return Status::NOT_READY;
    }
    // SAFETY: test output is always live for this call.
    unsafe { index.write(7) };
    Status::SUCCESS
}

#[test]
fn internal_enumeration_reports_only_the_prefix_and_leaves_the_tail_intact() {
    internal(|d, pool| {
        let [a, b] = app_handles();
        let nil = vk::Image::null();
        for handles in [vec![a], vec![a, a], vec![nil, b]] {
            assert!(Images::new(pool, handles.into_boxed_slice()).is_err());
        }
        let mut count = 0;
        // SAFETY: the output array has room for the largest request.
        unsafe {
            assert_eq!(
                d.enumerate(handle(), &mut count, ptr::null_mut(), None),
                Status::SUCCESS
            );
            assert_eq!(count, 2);
            for capacity in 0..=3 {
                let mut output = [nil; 3];
                count = capacity;
                let result = d.enumerate(handle(), &mut count, output.as_mut_ptr(), None);
                assert_eq!(count, capacity.min(2));
                assert_eq!(
                    result,
                    if capacity < 2 {
                        Status::INCOMPLETE
                    } else {
                        Status::SUCCESS
                    }
                );
                let n = count as usize;
                assert_eq!(output[..n], app_handles()[..n]);
                assert!(output[n..].iter().all(|&h| h == nil));
            }
        }
    });
}

unsafe extern "system" fn lower2(
    _: vk::Device,
    info: *const vk::AcquireNextImageInfoKHR<'_>,
    index: *mut u32,
) -> Status {
    // SAFETY: test supplies a valid request and one output.
    unsafe {
        if (*info).device_mask != 3
            || (*info).p_next.is_null()
            || (*info).swapchain != handle()
            || (*info).semaphore != sem(11)
            || (*info).fence != fence(12)
        {
            return Status::ERROR_UNKNOWN;
        }
        index.write((*info).timeout as u32);
    }
    Status::SUCCESS
}

#[test]
fn both_acquires_share_a_fifo_and_failed_release_does_not_partially_recycle() {
    internal(|d, _| {
        let Some(Entry::Managed(pin)) = d.live.find(handle()) else {
            panic!()
        };
        pin.with(|w| w.first = Some(Status::SUBOPTIMAL_KHR))
            .unwrap();
        let request = vk::AcquireNextImageInfoKHR::default()
            .swapchain(handle())
            .device_mask(1)
            .fence(fence(13));
        let mut index = 99;
        // SAFETY: private acquisitions use live simulated signal targets.
        unsafe {
            assert_eq!(
                d.acquire2(&request, &mut index, None),
                Status::ERROR_EXTENSION_NOT_PRESENT
            );
            assert_eq!(index, 99);
            assert_eq!(
                d.acquire2(&request, &mut index, Some(lower2)),
                Status::SUBOPTIMAL_KHR
            );
            assert_eq!(index, 0);
            pin.with(|w| w.first = Some(Status::NOT_READY)).unwrap();
            assert_eq!(
                d.acquire(handle(), 0, sem(11), fence(0), &mut index, lower),
                Status::SUCCESS
            );
            assert_eq!(index, 1);
            let release = vk::ReleaseSwapchainImagesInfoEXT::default().swapchain(handle());
            for list in [[0, 0], [0, 2]] {
                assert_eq!(
                    d.release(&release.image_indices(&list), None),
                    Status::ERROR_VALIDATION_FAILED_EXT
                );
            }
            index = 99;
            assert_eq!(
                d.acquire(handle(), 0, sem(12), fence(0), &mut index, lower),
                Status::NOT_READY
            );
            assert_eq!(index, 99);
            assert_eq!(
                d.release(&release.image_indices(&[1, 0]), None),
                Status::SUCCESS
            );
            assert_eq!(
                d.acquire(handle(), 0, sem(12), fence(0), &mut index, lower),
                Status::SUCCESS
            );
            assert_eq!(index, 1);
        }
        assert_eq!(pin.with(|w| w.observed), Some(4));
        driver(|d| {
            assert_eq!(d.submits.len(), 3);
            assert_eq!(d.submits[0].fence, 13);
            assert_eq!(d.submits[1].signals, [(11, 0)]);
        });
    });
}

/// An idle call on one thread can visit a swapchain that another one destroys.
#[test]
fn a_visitor_never_keeps_the_images_of_a_destroyed_swapchain() {
    let owner = private();
    let images = pool(&owner, false).unwrap();
    let live = Registry::default();
    let binding = Images::new(&images, Box::new(app_handles())).unwrap();
    live.publish_internal(handle(), Worker::default(), &binding)
        .unwrap();
    drop(binding);
    let mut parts = Some((images, owner));
    live.visit(|_, visited| {
        assert!(matches!(
            live.remove(handle()),
            Some(Removed::Managed { .. })
        ));
        // Takes the pool apart, which needs the only reference to it.
        let (images, owner) = parts.take().unwrap();
        retire(images, owner);
        assert!(visited.with(|_| ()).is_none());
    });
    assert!(parts.is_none());
}

#[test]
fn retirement_deferred_failure_and_failed_signal_never_write_an_index() {
    internal(|d, _| {
        let Some(Entry::Managed(pin)) = d.live.find(handle()) else {
            panic!()
        };
        let mut index = 99;
        pin.with(|w| {
            w.retired = true;
            w.first = Some(Status::ERROR_SURFACE_LOST_KHR);
        })
        .unwrap();
        // SAFETY: handles, callbacks and writable output are simulated.
        unsafe {
            assert_eq!(
                d.acquire(handle(), 1, sem(11), fence(0), &mut index, lower),
                Status::ERROR_OUT_OF_DATE_KHR
            );
            pin.with(|w| w.retired = false).unwrap();
            assert_eq!(
                d.acquire(handle(), 1, sem(11), fence(0), &mut index, lower),
                Status::ERROR_SURFACE_LOST_KHR
            );
            driver(|d| d.outcomes.push_back(Status::ERROR_DEVICE_LOST));
            for _ in 0..2 {
                assert_eq!(
                    d.acquire(handle(), 1, sem(11), fence(0), &mut index, lower),
                    Status::ERROR_DEVICE_LOST
                );
            }
        }
        assert_eq!(index, 99);
        assert_eq!(driver(|d| d.submits.len()), 1);
    });
}

#[test]
fn native_acquires_preserve_the_callers_chain_mask_and_original_timeout() {
    let live = Registry::default();
    let d = device(&live);
    let node = vk::BaseInStructure::default();
    let mut request = vk::AcquireNextImageInfoKHR::default()
        .swapchain(handle())
        .timeout(300)
        .device_mask(3)
        .semaphore(sem(11))
        .fence(fence(12));
    request.p_next = ptr::from_ref(&node).cast();
    let mut index = 99;
    // SAFETY: only the fake lower sees the sentinel chain and handles.
    unsafe {
        assert_eq!(
            d.acquire2(&request, &mut index, Some(lower2)),
            Status::ERROR_INITIALIZATION_FAILED
        );
        live.publish(handle(), None).unwrap();
        assert_eq!(
            d.acquire2(&request, &mut index, Some(lower2)),
            Status::SUCCESS
        );
        assert_eq!(index, 300);
        assert_eq!(request.timeout, 300);
        assert_eq!(
            d.acquire(handle(), 0, sem(11), fence(0), &mut index, lower),
            Status::NOT_READY
        );
        assert_eq!(index, 300);
        assert_eq!(
            d.acquire(handle(), u64::MAX, sem(11), fence(0), &mut index, lower),
            Status::SUCCESS
        );
        assert_eq!(index, 7);
        assert!(matches!(live.remove(handle()), Some(Removed::Native)));
    }
}

#[test]
fn the_release_gate_spends_only_the_managed_acquires_budget() {
    internal(|d, _| {
        let Some(Entry::Managed(pin)) = d.live.find(handle()) else {
            panic!()
        };
        pin.with(|w| {
            w.delay = Some(100);
            w.first = Some(Status::NOT_READY);
        })
        .unwrap();
        let mut index = 99;
        // SAFETY: both calls use live simulated signal targets and storage.
        unsafe {
            assert_eq!(
                d.acquire(handle(), 50, sem(11), fence(0), &mut index, lower),
                Status::TIMEOUT
            );
            assert_eq!(index, 99);
            assert_eq!(pin.with(|w| w.observed), Some(0));
            assert_eq!(
                d.acquire(handle(), 0, sem(11), fence(0), &mut index, lower),
                Status::SUCCESS
            );
            assert_eq!(index, 0);
            pin.with(|w| w.first = Some(Status::SUBOPTIMAL_KHR))
                .unwrap();
            assert_eq!(
                d.acquire(handle(), u64::MAX, sem(12), fence(0), &mut index, lower),
                Status::SUBOPTIMAL_KHR
            );
            assert_eq!(index, 1);
            // The ring is full. A finite wait must expire without a driver acquire.
            let request = vk::AcquireNextImageInfoKHR::default()
                .swapchain(handle())
                .timeout(300)
                .device_mask(1)
                .fence(fence(13));
            assert_eq!(
                d.acquire2(&request, &mut index, Some(lower2)),
                Status::TIMEOUT
            );
            assert_eq!(index, 1);
            assert_eq!(request.timeout, 300);
        }
        pin.with(|w| {
            assert_eq!(w.held, [(50, true), (0, false), (100, false), (100, false)]);
            assert_eq!(w.observed, 3);
        })
        .unwrap();
        assert_eq!(driver(|d| d.submits.len()), 2);
    });
}

#[test]
fn a_managed_swapchain_without_images_never_exposes_driver_images() {
    let live = Registry::default();
    let d = device(&live);
    live.publish(handle(), Some(Worker::default())).unwrap();
    let mut index = 99;
    // SAFETY: the simulated callback and output storage are live.
    unsafe {
        assert_eq!(
            d.acquire(handle(), 1, sem(11), fence(0), &mut index, lower),
            Status::ERROR_INITIALIZATION_FAILED
        );
    }
    assert_eq!(index, 99);
}

#[test]
fn wait_failure_can_wake_an_acquirer_while_the_presentation_context_is_locked() {
    for error in [
        Status::ERROR_OUT_OF_DATE_KHR,
        Status::ERROR_SURFACE_LOST_KHR,
        Status::ERROR_FULL_SCREEN_EXCLUSIVE_MODE_LOST_EXT,
    ] {
        internal(|d, pool| {
            for result in [
                Status::TIMEOUT,
                Status::ERROR_DEVICE_LOST,
                Status::SUBOPTIMAL_KHR,
            ] {
                assert_eq!(d.present_wait(handle(), || result), result);
            }
            // SAFETY: reserve every simulated index for the duration of the wait.
            unsafe {
                for id in 1..=2 {
                    pool.acquire(0, sem(id), fence(0), false).unwrap();
                }
            }
            let Some(Entry::Managed(pin)) = d.live.find(handle()) else {
                panic!()
            };
            let (tx, rx) = mpsc::channel();
            pin.with(|w| w.polled = Some(tx)).unwrap();
            thread::scope(|s| {
                let wait = s.spawn(|| {
                    let mut index = 99;
                    // SAFETY: bounded wait, with isolated fake handles.
                    let status = unsafe {
                        d.acquire(handle(), 2_000_000_000, sem(3), fence(0), &mut index, lower)
                    };
                    (status, index)
                });
                rx.recv_timeout(Duration::from_secs(1)).unwrap();
                pin.with(|_| {
                    assert_eq!(d.present_wait(handle(), || error), error);
                    assert_eq!(wait.join().unwrap(), (error, 99));
                })
                .unwrap();
            });
        });
    }
}

#[test]
fn native_and_unknown_image_queries_keep_the_original_pointers() {
    type Addresses = (*mut u32, *mut vk::Image, *const ());
    thread_local! { static EXPECTED: std::cell::Cell<Addresses> = const {
        std::cell::Cell::new((ptr::null_mut(), ptr::null_mut(), ptr::null()))
    }; }
    unsafe extern "system" fn enumerate(
        _: vk::Device,
        _: vk::SwapchainKHR,
        count: *mut u32,
        images: *mut vk::Image,
    ) -> Status {
        let (c, i, _) = EXPECTED.get();
        if count == c && images == i {
            Status::INCOMPLETE
        } else {
            Status::ERROR_UNKNOWN
        }
    }
    unsafe extern "system" fn release(
        _: vk::Device,
        request: *const vk::ReleaseSwapchainImagesInfoEXT<'_>,
    ) -> Status {
        if request.cast() == EXPECTED.get().2 {
            Status::ERROR_OUT_OF_DATE_KHR
        } else {
            Status::ERROR_UNKNOWN
        }
    }
    let live = Registry::default();
    let d = device(&live);
    let mut count = 1;
    let mut image = vk::Image::null();
    let info = vk::ReleaseSwapchainImagesInfoEXT::default()
        .swapchain(handle())
        .image_indices(&[0]);
    let args: Addresses = (&mut count, &mut image, ptr::from_ref(&info).cast());
    EXPECTED.set(args);
    for entry in [None, Some(None), Some(Some(Worker::default()))] {
        if let Some(context) = entry {
            live.publish(handle(), context).unwrap();
        }
        // SAFETY: live pointers are used only in synchronous fake calls.
        unsafe {
            assert_eq!(
                d.enumerate(handle(), args.0, args.1, Some(enumerate)),
                Status::INCOMPLETE
            );
            assert_eq!(
                d.release(&info, Some(release)),
                Status::ERROR_OUT_OF_DATE_KHR
            );
            assert_eq!(d.release(&info, None), Status::ERROR_EXTENSION_NOT_PRESENT);
        }
        let _ = live.remove(handle());
    }
}

#[test]
fn late_wait_error_only_affects_the_old_pool_after_handle_reuse() {
    let owner = private();
    let old = pool(&owner, false).unwrap();
    let new = pool(&owner, false).unwrap();
    let live = Registry::default();
    let d = device(&live);
    let install = |pool| {
        let images = Images::new(pool, Box::new(app_handles())).unwrap();
        live.publish_internal(handle(), Worker::default(), &images)
            .unwrap();
    };
    install(&old);
    let status = d.present_wait(handle(), || {
        assert!(matches!(
            live.remove(handle()),
            Some(Removed::Managed { .. })
        ));
        install(&new);
        Status::ERROR_SURFACE_LOST_KHR
    });
    assert_eq!(status, Status::ERROR_SURFACE_LOST_KHR);
    // SAFETY: both fake pools are live through all calls, with no pending GPU work.
    unsafe {
        assert_eq!(old.acquire(0, sem(10), fence(0), false), Err(status));
        assert_eq!(new.acquire(0, sem(11), fence(0), false).unwrap().index, 0);
        assert!(matches!(
            live.remove(handle()),
            Some(Removed::Managed { .. })
        ));
        Arc::into_inner(old).unwrap().retire();
    }
    retire(new, owner);
}
