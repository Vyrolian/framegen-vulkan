// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! Single-threaded transitions on one swapchain. The driver accepts the
//! mode request. No Vulkan entry point runs and no thread sleeps.
use super::*;
use ash::vk::Handle;
use fgvk_policy::holder::Holder;

unsafe extern "system" fn accept(
    _: vk::Device,
    _: vk::SwapchainKHR,
    _: *const vk::LatencySleepModeInfoNV<'_>,
) -> Status {
    Status::SUCCESS
}

fn limiter() -> Reflex {
    Reflex {
        device: vk::Device::null(),
        handle: vk::SwapchainKHR::null(),
        lower: accept,
        access: Arc::default(),
        state: Mutex::default(),
        markers: Mutex::default(),
        starts: Mutex::default(),
        unslept: AtomicU32::new(0),
    }
}

fn arm(limit: &Reflex, now: Time) {
    if kani::any() {
        limit.follow_source(10_000_000);
    } else {
        limit.follow(
            Some(Pace {
                origin: now,
                step_ns: 1 << 22,
                least: 2,
            }),
            false,
        );
    }
    let mut starts = limit.starts();
    assert_eq!(starts.beat.start(now), now);
    starts.sleep = Some((vk::Semaphore::from_raw(1), 7, 0));
}

fn wake(limit: &Reflex, now: Time) -> Option<Time> {
    let waited = (vk::Semaphore::from_raw(1), 7);
    limit
        .woke(core::iter::once(waited), now, Time::NEVER)
        .map(|p| p.0)
}

/// Low-latency mode selects the driver. Target pacing has a separate
/// lifetime while the game continues making sleep calls.
#[kani::proof]
#[kani::unwind(18)]
#[kani::solver(kissat)]
fn toggling_the_driver_preserves_an_active_target() {
    let limit = limiter();
    let now = Time::from_ns(u64::from(kani::any::<u32>()));
    arm(&limit, now);
    // Keep the driver's accepted 80 FPS interval unchanged. Only the
    // low-latency flag changes, so no interval-change logging is needed.
    limit.lock().forwarded_us = 12_500;
    let on: bool = kani::any();
    for enabled in [!on, on] {
        let request = vk::LatencySleepModeInfoNV::default()
            .minimum_interval_us(12_500)
            .low_latency_mode(enabled);
        // SAFETY: the live request is used only by the accepting stand-in.
        let status = unsafe { limit.request(&request) };
        assert_eq!(status, Status::SUCCESS);
        let driver = limit.observe(true, 80.0) && limit.sleeping();
        assert_eq!(driver, enabled);
        assert!(limit.starts().beat.running());
        let holder = Holder::find(driver, true, kani::any());
        assert_eq!(
            holder,
            if enabled {
                Holder::Driver
            } else {
                Holder::Beat
            }
        );
    }
    let at = wake(&limit, now).unwrap();
    assert!(at > now);
    assert_eq!(limit.starts().held, Some(at));
}

/// The driver loses its claim after six presents without a sleep even
/// if low latency remains enabled. An exact marker can still own the cap.
#[kani::proof]
#[kani::unwind(18)]
#[kani::solver(kissat)]
fn missing_sleeps_hand_the_cap_back_to_the_layer() {
    let limit = limiter();
    let missed: u32 = kani::any();
    kani::assume(missed <= 6);
    limit.unslept.store(missed, Relaxed);
    limit.lock().forwarded_us = 12_500;
    let request = vk::LatencySleepModeInfoNV::default()
        .minimum_interval_us(12_500)
        .low_latency_mode(true);
    // SAFETY: the live request is used only by the accepting stand-in.
    let status = unsafe { limit.request(&request) };
    assert_eq!(status, Status::SUCCESS);
    let driver = limit.observe(true, 80.0) && limit.sleeping();
    let (marker, waits) = (kani::any(), kani::any());
    let holder = Holder::find(driver, marker, waits);
    assert_eq!(holder == Holder::Driver, missed < 6);
    assert_eq!(holder == Holder::Beat, missed == 6 && marker);
    assert_eq!(holder.layer(), missed == 6 && !marker);
    assert_eq!(holder == Holder::Present, missed == 6 && !marker && !waits);
}

/// A successful driver wait can leave too little time for the layer's
/// hold. A deadline exactly at the next beat is sufficient.
#[kani::proof]
#[kani::unwind(18)]
#[kani::solver(kissat)]
fn only_a_matching_wait_with_time_left_can_spend_the_beat() {
    let limit = limiter();
    let now = Time::from_ns(u64::from(kani::any::<u32>()));
    arm(&limit, now);
    let mut reference = limit.starts().beat;
    let expected = reference.start(now);
    assert!(expected > now);
    let semaphore = vk::Semaphore::from_raw(kani::any());
    let value: u64 = kani::any();
    let deadline = Time::from_ns(kani::any());
    kani::assume(now <= deadline);
    let result = limit.woke(core::iter::once((semaphore, value)), now, deadline);
    if semaphore.as_raw() != 1 || value < 7 {
        assert!(result.is_none());
        assert!(limit.starts().held.is_none());
        assert_eq!(wake(&limit, now), Some(expected));
    } else {
        assert_eq!(result, Some((expected.min(deadline), 0)));
        assert_eq!(
            limit.starts().held,
            (deadline >= expected).then_some(expected)
        );
        assert!(wake(&limit, now).is_none());
        if deadline < expected {
            // The first wait might already have passed value 7. Use a
            // fresh timeline and wait for its own signal.
            let next = (vk::Semaphore::from_raw(2), 1);
            limit.starts().sleep = Some((next.0, next.1, 0));
            let retry = limit.woke(core::iter::once(next), now, Time::NEVER);
            assert_eq!(retry, Some((expected, 0)));
        }
    }
}

/// Turning the target off with a sleep, marker and release in flight
/// must leave none of them available when the target starts again.
#[kani::proof]
#[kani::unwind(18)]
#[kani::solver(kissat)]
fn stopping_a_beat_forgets_the_old_start() {
    let limit = limiter();
    let now = Time::from_ns(u64::from(kani::any::<u32>()));
    arm(&limit, now);
    let id: u64 = kani::any();
    kani::assume(id != 0);
    {
        let mut starts = limit.starts();
        starts.frames[id as usize % FRAMES] = (id, now);
        starts.held = Some(now);
    }
    assert_eq!(limit.started(id), Some(now));
    limit.follow(None, false);
    assert!(!limit.starts().beat.running());
    assert!(limit.starts().held.is_none());
    assert!(limit.started(id).is_none());
    assert!(wake(&limit, now).is_none());
    limit.follow_source(10_000_000);
    limit.starts().sleep = Some((vk::Semaphore::from_raw(1), 7, 0));
    assert_eq!(wake(&limit, now), Some(now));
}
