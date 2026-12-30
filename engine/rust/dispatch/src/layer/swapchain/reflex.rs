// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! The application's Reflex state on a managed swapchain. At an output cap
//! the driver's own limiter holds the game, before it samples input. Present
//! markers pass through untouched. See "Reflex" in RUST-RENDERER.md.
use super::Status;
use crate::host::Host;
use crate::layer::surface::{monotonic, ReflexWake};
use crate::release;
use ash::vk;
use fgvk_policy::{
    beat::{Beat, MarkerDelay, Pace},
    latency::reflex_interval_us,
    rate::Limiter,
    Time,
};
use std::sync::{
    atomic::{AtomicBool, AtomicU32, Ordering::Relaxed},
    Arc, Mutex, MutexGuard, OnceLock, PoisonError,
};

#[derive(Clone, Copy)]
struct Request {
    low_latency: vk::Bool32,
    boost: vk::Bool32,
    interval_us: u32,
}

impl From<&vk::LatencySleepModeInfoNV<'_>> for Request {
    fn from(info: &vk::LatencySleepModeInfoNV<'_>) -> Self {
        Self {
            low_latency: info.low_latency_mode,
            boost: info.low_latency_boost,
            interval_us: info.minimum_interval_us,
        }
    }
}

#[derive(Default)]
struct State {
    request: Option<Request>,
    /// The application set a mode here, or its first sleep has passed.
    settled: bool,
    generating: bool,
    cap: f64,
    forwarded_us: u32,
}

/// Submissions to the private presentation queue are not the game's work.
/// Without this the driver counts them as part of the game's frames, and at
/// the GPU's limit its sleep before the next frame shrinks to nothing.
///
/// # Safety
/// The queue is live and idle, and `lower` is its device's command.
pub(super) unsafe fn mark_queue(lower: vk::PFN_vkQueueNotifyOutOfBandNV, queue: vk::Queue) {
    let off = std::env::var_os("FGVK_REFLEX_OUT_OF_BAND").is_some_and(|v| v == "off");
    if !off {
        let info =
            vk::OutOfBandQueueTypeInfoNV::default().queue_type(vk::OutOfBandQueueTypeNV::PRESENT);
        // SAFETY: guaranteed by the caller.
        unsafe { lower(queue, &info) };
    }
    log!(
        "framegen-vulkan: reflex out-of-band queue: applied={}",
        !off
    );
}

/// The frame that the application's next present belongs to, from its own
/// markers.
#[derive(Default)]
pub(super) struct Markers {
    out_of_band: u64,
    start: Option<u64>,
}

impl Markers {
    pub(super) fn note(&mut self, marker: vk::LatencyMarkerNV, id: u64) {
        match marker {
            vk::LatencyMarkerNV::OUT_OF_BAND_PRESENT_START => self.out_of_band = id,
            vk::LatencyMarkerNV::OUT_OF_BAND_PRESENT_END => self.out_of_band = 0,
            vk::LatencyMarkerNV::PRESENT_START => self.start = Some(id),
            _ => {}
        }
    }

    /// As ReflexPresentAttribution. Call once per present. Zero means that
    /// no marker named the frame.
    pub(super) fn frame(&mut self) -> u64 {
        if self.out_of_band != 0 {
            return self.out_of_band;
        }
        self.start.take().unwrap_or(0)
    }
}

const FRAMES: usize = 16;

/// A game that presents more often than this without a sleep has stopped
/// sleeping. The same number as for the tokens of its other waits.
const UNSLEPT: u32 = 6;

/// Starts of the game's frames, held to the beat of a target rate.
#[derive(Default)]
struct Starts {
    beat: Beat,
    delay: MarkerDelay,
    /// The timeline value of vkLatencySleepNV and its trace time (zero when off).
    sleep: Option<(vk::Semaphore, u64, u64)>,
    /// Scheduled release of the frame awaiting a simulation marker.
    held: Option<Time>,
    /// The present ID and start of recent held frames.
    frames: [(u64, Time); FRAMES],
}

/// One swapchain's sleep mode. The application may set it from any thread,
/// so the driver call stays under the lock that orders the decisions.
pub(super) struct Reflex {
    device: vk::Device,
    handle: vk::SwapchainKHR,
    lower: vk::PFN_vkSetLatencySleepModeNV,
    access: Arc<Host>,
    state: Mutex<State>,
    markers: Mutex<Markers>,
    starts: Mutex<Starts>,
    /// Presents since the game's last sleep.
    unslept: AtomicU32,
}

impl Reflex {
    fn starts(&self) -> MutexGuard<'_, Starts> {
        self.starts.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Limiter for Reflex {
    /// Start later frames on this beat. None lets them start at once.
    fn follow(&self, pace: Option<Pace>, learn: bool) {
        let mut starts = self.starts();
        match pace {
            Some(pace) => {
                starts.delay.follow(if learn { pace.step_ns } else { 0 });
                starts.beat.follow(pace);
            }
            None if starts.beat.running() => {
                // A live switch away from Target FPS clears all observations,
                // but the next beat still belongs to the same startup profile.
                starts.delay.follow(0);
                *starts = Starts {
                    delay: std::mem::take(&mut starts.delay),
                    ..Starts::default()
                };
            }
            None => {}
        }
    }

    fn follow_source(&self, period: u64) {
        let mut starts = self.starts();
        starts.delay.follow(0);
        starts.beat.follow_source(period);
    }

    fn follow_fifo(&self, pace: Pace, start: Time, present: Time) -> Option<Time> {
        let mut starts = self.starts();
        starts.delay.follow(0);
        starts.beat.follow_fifo(pace, start, present)
    }

    /// Look up the marker already consumed by this present, with or without a trace.
    fn started(&self, id: u64) -> Option<Time> {
        if id == 0 {
            return None;
        }
        let (frame, at) = self.starts().frames[id as usize % FRAMES];
        (frame == id).then_some(at)
    }
}

impl Reflex {
    pub(super) fn configure(&self, tuning: fgvk_policy::tuning::Tuning) {
        self.starts().delay.configure(tuning);
    }

    fn simulation(&self, id: u64) {
        let mut starts = self.starts();
        if let Some(released) = starts.held.take() {
            let marker = release::now();
            starts.delay.observe(released, marker);
            starts.frames[id as usize % FRAMES] = (id, marker);
        }
    }

    /// The application's wait for these timeline values succeeded. Returns
    /// its start deadline and trace time if one of them was its Reflex sleep.
    fn woke(
        &self,
        mut waited: impl Iterator<Item = (vk::Semaphore, u64)>,
        now: Time,
        limit: Time,
    ) -> Option<(Time, u64)> {
        let mut starts = self.starts();
        let (semaphore, value, sleep) = starts.sleep?;
        if !waited.any(|(s, v)| s == semaphore && v >= value) {
            return None;
        }
        starts.sleep = None;
        if starts.held.is_some() {
            // No simulation marker arrived for the previous release.
            starts.delay.follow(0);
        }
        // A successful driver poll can leave no time for the additional
        // hold. Do not spend a future beat or mark the start as exact.
        let mut next = starts.beat;
        let at = next.start_with_markers(now, &starts.delay);
        starts.held = (next.running() && at <= limit).then_some(at);
        if starts.held.is_some() {
            starts.beat = next;
        } else {
            starts.delay.follow(0);
        }
        Some((at.min(limit), sleep))
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// # Safety
    /// As for vkSetLatencySleepModeNV on this live swapchain.
    unsafe fn send(&self, info: *const vk::LatencySleepModeInfoNV<'_>) -> Status {
        // SAFETY: guaranteed by the caller, apart from the worker's calls.
        self.access
            .with(|| unsafe { (self.lower)(self.device, self.handle, info) })
    }

    fn marker(&self, marker: vk::LatencyMarkerNV, id: u64) {
        let mut markers = self.markers.lock().unwrap_or_else(PoisonError::into_inner);
        markers.note(marker, id);
    }

    /// The frame of the application's present. Call once for each.
    pub(super) fn frame(&self) -> u64 {
        let mut markers = self.markers.lock().unwrap_or_else(PoisonError::into_inner);
        markers.frame()
    }

    /// # Safety
    /// `info` is null or a valid sleep mode whose chain is live.
    unsafe fn request(&self, info: *const vk::LatencySleepModeInfoNV<'_>) -> Status {
        let mut state = self.lock();
        state.settled = true;
        // SAFETY: the caller supplies a live info or null.
        let Some(app) = (unsafe { info.as_ref() }) else {
            // A null request turns the driver's low latency mode off.
            // SAFETY: an explicit off avoids the driver's null-pointer crash.
            let status = unsafe { self.send(&vk::LatencySleepModeInfoNV::default()) };
            if status == Status::SUCCESS {
                state.request = None;
                state.forwarded_us = 0;
            }
            return status;
        };
        let mut sent = *app;
        sent.minimum_interval_us = reflex_interval_us(
            app.minimum_interval_us,
            app.low_latency_mode != vk::FALSE,
            state.generating,
            state.cap,
        );
        // SAFETY: a copy of the live request, with its original chain.
        let status = unsafe { self.send(&sent) };
        if status == Status::SUCCESS {
            state.request = Some(app.into());
            self.accepted(
                &mut state,
                app.minimum_interval_us,
                sent.minimum_interval_us,
            );
        }
        status
    }

    /// Once per present. Calls the driver only when the interval changes.
    /// Returns whether the game's own limiter is holding it.
    pub(super) fn observe(&self, generating: bool, cap: f64) -> bool {
        let mut state = self.lock();
        state.generating = generating;
        state.cap = cap;
        let Some(request) = state.request else {
            return false;
        };
        let on = request.low_latency != vk::FALSE;
        self.unslept.fetch_add(1, Relaxed);
        let interval = reflex_interval_us(request.interval_us, on, generating, cap);
        if interval != state.forwarded_us {
            let info = vk::LatencySleepModeInfoNV {
                low_latency_mode: request.low_latency,
                low_latency_boost: request.boost,
                minimum_interval_us: interval,
                ..Default::default()
            };
            // SAFETY: the swapchain is live for the whole present.
            if unsafe { self.send(&info) } == Status::SUCCESS {
                self.accepted(&mut state, request.interval_us, interval);
            }
        }
        on
    }

    /// Whether the game still sleeps before its frames. With low latency mode
    /// on, the driver then holds it to the cap, and its present must not.
    pub(super) fn sleeping(&self) -> bool {
        self.unslept.load(Relaxed) <= UNSLEPT
    }

    fn accepted(&self, state: &mut State, app: u32, sent: u32) {
        if std::mem::replace(&mut state.forwarded_us, sent) != sent {
            log!("framegen-vulkan: reflex frame limit: app_interval_us={app} applied_interval_us={sent}");
        }
    }
}

/// FGVK_REFLEX=0 keeps low latency mode off, whoever asks for it.
pub(super) fn refused() -> bool {
    static REFUSED: OnceLock<bool> = OnceLock::new();
    *REFUSED.get_or_init(|| std::env::var_os("FGVK_REFLEX").is_some_and(|v| v == "0"))
}

/// Managed swapchains of one device whose application enabled Reflex.
#[derive(Default)]
pub(super) struct Swapchains {
    all: Mutex<Vec<Arc<Reflex>>>,
    /// The mode that the application set last, on any swapchain.
    last: Mutex<Option<Request>>,
    /// A Reflex sleep that no wait has consumed yet. Most waits need no lock.
    asleep: AtomicBool,
}

impl Swapchains {
    fn lock(&self) -> MutexGuard<'_, Vec<Arc<Reflex>>> {
        self.all.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn find(&self, handle: vk::SwapchainKHR) -> Option<Arc<Reflex>> {
        self.lock().iter().find(|l| l.handle == handle).cloned()
    }

    fn last(&self) -> MutexGuard<'_, Option<Request>> {
        self.last.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Call before the application's sleep reaches the driver. NVIDIA's driver
    /// keeps the sleep mode when a swapchain is replaced, so a game need not
    /// set it again. A swapchain on which the game sleeps without having set
    /// a mode there has the last one that the game set.
    pub(super) fn adopt(&self, handle: vk::SwapchainKHR) {
        let Some(limit) = self.find(handle) else {
            return;
        };
        if std::mem::replace(&mut limit.lock().settled, true) {
            return;
        }
        let Some(last) = *self.last() else {
            return;
        };
        let info = vk::LatencySleepModeInfoNV {
            low_latency_mode: last.low_latency,
            low_latency_boost: last.boost,
            minimum_interval_us: last.interval_us,
            ..Default::default()
        };
        // SAFETY: a live info without a chain, on a swapchain that the
        // application is using.
        let status = unsafe { limit.request(&info) };
        log!("framegen-vulkan: reflex mode kept from the swapchain before: low_latency={} result={status:?}",
            last.low_latency);
    }

    /// The application asked the driver for its sleep before a frame.
    pub(super) fn sleep(
        &self,
        handle: vk::SwapchainKHR,
        semaphore: vk::Semaphore,
        value: u64,
        started: u64,
    ) {
        // Serialize publication with the last waiter clearing the fast path.
        let all = self.lock();
        if let Some(limit) = all.iter().find(|l| l.handle == handle) {
            limit.starts().sleep = Some((semaphore, value, started));
            limit.unslept.store(0, Relaxed);
            self.asleep.store(true, Relaxed);
        }
    }

    /// Hold the thread that starts the next frame until its beat.
    pub(super) fn woke(
        &self,
        waited: impl Iterator<Item = (vk::Semaphore, u64)> + Clone,
        limit: Time,
    ) -> Option<ReflexWake> {
        if !self.asleep.load(Relaxed) {
            return None;
        }
        let all = self.lock();
        let now = release::now();
        let matched = all
            .iter()
            .filter_map(|l| {
                let (at, sleep) = l.woke(waited.clone(), now, limit)?;
                Some((at, l.handle, sleep))
            })
            // A joint wait still uses the latest deadline. It cannot
            // attribute the time spent waiting to a single swapchain.
            .reduce(|(at, handle, _), (next, _, _)| (at.max(next), handle, 0));
        self.asleep
            .store(all.iter().any(|l| l.starts().sleep.is_some()), Relaxed);
        drop(all);
        let (at, swapchain, sleep) = matched?;
        if sleep == 0 {
            release::sleep_until(at);
            return None;
        }
        let ready = monotonic();
        release::sleep_until(at);
        Some(ReflexWake {
            swapchain,
            sleep,
            ready,
            hold: at.since(now),
            returned: monotonic(),
        })
    }

    pub(super) fn track(
        &self,
        device: vk::Device,
        handle: vk::SwapchainKHR,
        lower: Option<vk::PFN_vkSetLatencySleepModeNV>,
        access: &Arc<Host>,
    ) -> Option<Arc<Reflex>> {
        let limit = Arc::new(Reflex {
            device,
            handle,
            lower: lower?,
            access: access.clone(),
            state: Mutex::default(),
            markers: Mutex::default(),
            starts: Mutex::default(),
            unslept: AtomicU32::new(UNSLEPT + 1),
        });
        let mut all = self.lock();
        all.retain(|l| l.handle != handle);
        all.push(limit.clone());
        Some(limit)
    }

    pub(super) fn forget(&self, handle: vk::SwapchainKHR) {
        self.lock().retain(|l| l.handle != handle);
    }

    pub(super) fn marker(&self, handle: vk::SwapchainKHR, marker: vk::LatencyMarkerNV, id: u64) {
        if let Some(limit) = self.find(handle) {
            if marker == vk::LatencyMarkerNV::SIMULATION_START {
                limit.simulation(id);
            }
            limit.marker(marker, id);
        }
    }

    /// # Safety
    /// Valid vkSetLatencySleepModeNV arguments. None is a native swapchain.
    pub(super) unsafe fn request(
        &self,
        handle: vk::SwapchainKHR,
        info: *const vk::LatencySleepModeInfoNV<'_>,
    ) -> Option<Status> {
        let limit = self.find(handle)?;
        // SAFETY: forwarded from the caller, null or live.
        let (status, mode) = unsafe { (limit.request(info), info.as_ref().map(Request::from)) };
        if status == Status::SUCCESS {
            *self.last() = mode;
        }
        Some(status)
    }
}

#[cfg(kani)]
mod proofs;

#[cfg(test)]
mod tests {
    use super::*;
    use ash::vk::Handle;
    use std::cell::RefCell;

    thread_local!(static SENT: RefCell<Vec<Option<(u32, u32)>>> = const { RefCell::new(Vec::new()) });
    unsafe extern "system" fn driver(
        _: vk::Device,
        _: vk::SwapchainKHR,
        info: *const vk::LatencySleepModeInfoNV<'_>,
    ) -> Status {
        // SAFETY: the limit passes null or its live copy.
        let sent = unsafe { info.as_ref() }.map(|i| (i.low_latency_mode, i.minimum_interval_us));
        SENT.with_borrow_mut(|s| s.push(sent));
        Status::SUCCESS
    }

    #[test]
    fn the_driver_holds_the_cap_and_hears_only_changes() {
        let chains = Swapchains::default();
        let handle = vk::SwapchainKHR::from_raw(1);
        let access = Arc::default();
        assert!(chains
            .track(vk::Device::null(), handle, None, &access)
            .is_none());
        let limit = chains
            .track(vk::Device::null(), handle, Some(driver), &access)
            .unwrap();
        assert!(!limit.observe(true, 100.0));
        let on = vk::LatencySleepModeInfoNV::default().low_latency_mode(true);
        // SAFETY: live arguments, and the driver is the function above.
        unsafe {
            assert_eq!(chains.request(handle, &on), Some(Status::SUCCESS));
            assert!(limit.observe(true, 100.0));
            assert!(limit.observe(true, 50.0));
            assert!(limit.observe(false, 50.0));
            assert_eq!(
                chains.request(handle, std::ptr::null()),
                Some(Status::SUCCESS)
            );
            assert!(!limit.observe(true, 50.0));
            chains.forget(handle);
            assert_eq!(chains.request(handle, &on), None);
        }
        assert_eq!(
            SENT.take(),
            [
                Some((1, 10_000)),
                Some((1, 20_000)),
                Some((1, 0)),
                Some((0, 0))
            ]
        );
    }

    #[test]
    fn a_new_swapchain_keeps_the_mode_that_the_game_set_before() {
        let chains = Swapchains::default();
        let create = |id| {
            let handle = vk::SwapchainKHR::from_raw(id);
            let limit = chains.track(vk::Device::null(), handle, Some(driver), &Arc::default());
            (handle, limit.unwrap())
        };
        let mode = |on| vk::LatencySleepModeInfoNV::default().low_latency_mode(on);
        // SAFETY: live arguments, and the driver is the function above.
        let set = |handle, info: &_| unsafe { chains.request(handle, info) };
        // Nothing was ever set, so nothing is sent.
        let (first, limit) = create(1);
        chains.adopt(first);
        assert!(!limit.observe(true, 100.0) && SENT.take().is_empty());
        assert_eq!(set(first, &mode(true)), Some(Status::SUCCESS));
        assert!(limit.observe(true, 100.0));
        SENT.take();
        // The old one is gone before the new one exists, as in Path of Exile 2.
        chains.forget(first);
        let (second, limit) = create(2);
        assert!(!limit.observe(true, 100.0));
        chains.adopt(second);
        chains.adopt(second);
        assert!(limit.observe(true, 100.0));
        assert_eq!(SENT.take(), [Some((1, 10_000))]);
        // The game's own choice comes first, also when it is off.
        let (third, limit) = create(3);
        assert_eq!(set(third, &mode(false)), Some(Status::SUCCESS));
        chains.adopt(third);
        assert!(!limit.observe(true, 100.0));
        SENT.take();
        // Off stays off, and after a null request nothing is known.
        let (fourth, limit) = create(4);
        chains.adopt(fourth);
        assert!(!limit.observe(true, 100.0));
        assert_eq!(SENT.take(), [Some((0, 0))]);
        // SAFETY: as above.
        unsafe { chains.request(fourth, std::ptr::null()) };
        SENT.take();
        let (fifth, _limit) = create(5);
        chains.adopt(fifth);
        assert!(SENT.take().is_empty());
    }

    #[test]
    fn only_a_game_that_sleeps_is_held_by_the_driver() {
        let chains = Swapchains::default();
        let handle = vk::SwapchainKHR::from_raw(1);
        let limit = chains
            .track(vk::Device::null(), handle, Some(driver), &Arc::default())
            .unwrap();
        let on = vk::LatencySleepModeInfoNV::default().low_latency_mode(true);
        // SAFETY: live arguments, and the driver is the function above.
        unsafe { chains.request(handle, &on) };
        // The mode alone holds nothing.
        assert!(limit.observe(true, 100.0) && !limit.sleeping());
        chains.sleep(handle, vk::Semaphore::from_raw(5), 1, 0);
        for _ in 0..UNSLEPT {
            assert!(limit.observe(true, 100.0) && limit.sleeping());
        }
        assert!(limit.observe(true, 100.0) && !limit.sleeping());
        chains.sleep(handle, vk::Semaphore::from_raw(5), 2, 0);
        assert!(limit.sleeping());
        SENT.take();
    }

    #[test]
    fn a_followed_beat_holds_only_the_reflex_sleep() {
        let chains = Swapchains::default();
        let handle = vk::SwapchainKHR::from_raw(1);
        let limit = chains
            .track(vk::Device::null(), handle, Some(driver), &Arc::default())
            .unwrap();
        let (sleep, other) = (vk::Semaphore::from_raw(5), vk::Semaphore::from_raw(6));
        let present = |id| {
            chains.marker(handle, vk::LatencyMarkerNV::SIMULATION_START, id);
            chains.marker(handle, vk::LatencyMarkerNV::PRESENT_START, id);
            let marker = limit.frame();
            assert_eq!(marker, id);
            let started = limit.started(marker);
            // The next unmarked present must not inherit this timestamp.
            assert_eq!(limit.started(limit.frame()), None);
            started
        };
        // Without a beat nothing is held, and no start is known.
        chains.sleep(handle, sleep, 1, 0);
        assert!(chains.woke([(sleep, 1)].into_iter(), Time::NEVER).is_none());
        assert_eq!(present(1), None);
        let origin = release::now();
        limit.follow(
            Some(Pace {
                origin,
                step_ns: 4_000_000,
                least: 1,
            }),
            true,
        );
        for id in 2..6 {
            let began = monotonic();
            chains.sleep(handle, sleep, id, began);
            // Neither another semaphore nor an older value is the sleep.
            assert!(chains
                .woke([(other, id), (sleep, id - 1)].into_iter(), Time::NEVER)
                .is_none());
            assert!(chains.asleep.load(Relaxed));
            let wake = chains.woke([(sleep, id)].into_iter(), Time::NEVER).unwrap();
            assert_eq!((wake.swapchain, wake.sleep), (handle, began));
            assert!(wake.sleep <= wake.ready && wake.ready <= wake.returned);
            assert!(chains
                .woke([(sleep, id)].into_iter(), Time::NEVER)
                .is_none());
            assert!(!chains.asleep.load(Relaxed));
            let woken = release::now();
            let started = present(id).unwrap();
            assert!(started >= woken && started > origin);
        }
        // A frame that did not begin with the sleep has no exact start.
        assert_eq!(present(6), None);
        limit.follow(None, false);
        chains.sleep(handle, sleep, 7, 0);
        assert!(chains.woke([(sleep, 7)].into_iter(), Time::NEVER).is_none());
        assert_eq!(present(7), None);
    }

    #[test]
    fn target_starts_survive_switching_off_the_driver_limiter() {
        let chains = Swapchains::default();
        let handle = vk::SwapchainKHR::from_raw(1);
        let limit = chains
            .track(vk::Device::null(), handle, Some(driver), &Arc::default())
            .unwrap();
        let sem = vk::Semaphore::from_raw(7);
        let origin = Time::from_ns(1_000_000_000);
        limit.follow(
            Some(Pace {
                origin,
                step_ns: 6_250_000,
                least: 2,
            }),
            false,
        );
        limit.observe(true, 80.0);
        for (index, on) in [true, false, true].into_iter().enumerate() {
            let id = index as u64 + 1;
            let info = vk::LatencySleepModeInfoNV::default().low_latency_mode(on);
            // SAFETY: the test driver consumes the live request synchronously.
            let result = unsafe { chains.request(handle, &info) };
            assert_eq!(result, Some(Status::SUCCESS));
            assert_eq!(limit.observe(true, 80.0), on);
            chains.sleep(handle, sem, id, 100 + id);
            let now = origin + (id - 1) * 11_000_000;
            assert_eq!(
                limit.woke([(sem, id)].into_iter(), now, Time::NEVER),
                Some((origin + (id - 1) * 12_500_000, 100 + id)),
            );
            chains.marker(handle, vk::LatencyMarkerNV::SIMULATION_START, id);
            assert!(limit.started(id).is_some());
        }
        assert_eq!(
            SENT.take(),
            [Some((1, 12500)), Some((0, 0)), Some((1, 12500))]
        );
    }

    #[test]
    fn an_interrupted_beat_does_not_consume_a_future_start() {
        let chains = Swapchains::default();
        let handle = vk::SwapchainKHR::from_raw(1);
        let limit = chains
            .track(vk::Device::null(), handle, Some(driver), &Arc::default())
            .unwrap();
        let sem = vk::Semaphore::from_raw(7);
        let at = |ms| Time::from_ns(1_000_000_000 + ms * 1_000_000u64);
        limit.follow(
            Some(Pace {
                origin: at(0),
                step_ns: 10_000_000,
                least: 2,
            }),
            false,
        );
        for (id, ms, until, expected, held) in [
            (1, 0, 20, 0, true),
            (2, 5, 6, 6, false),
            (3, 21, 50, 30, true),
        ] {
            chains.sleep(handle, sem, id, 100 + id);
            assert_eq!(
                limit.woke([(sem, id)].into_iter(), at(ms), at(until)),
                Some((at(expected), 100 + id))
            );
            chains.marker(handle, vk::LatencyMarkerNV::SIMULATION_START, id);
            assert_eq!(limit.started(id).is_some(), held);
        }
    }

    #[test]
    fn a_missing_marker_or_a_change_of_pacing_clears_the_extra_allowance() {
        let chains = Swapchains::default();
        let handle = vk::SwapchainKHR::from_raw(1);
        let limit = chains
            .track(vk::Device::null(), handle, Some(driver), &Arc::default())
            .unwrap();
        let sem = vk::Semaphore::from_raw(7);
        let origin = Time::from_ns(1_000_000_000);
        let step = 6_250_000;
        let pace = Pace {
            origin,
            step_ns: step,
            least: 1,
        };
        limit.follow(Some(pace), true);
        let train = || {
            for _ in 0..8 {
                limit.starts().delay.observe(origin, origin + 200_000);
            }
        };
        let wake = |id, now| {
            chains.sleep(handle, sem, id, 0);
            limit
                .woke([(sem, id)].into_iter(), now, Time::NEVER)
                .unwrap()
                .0
        };
        train();
        let late = origin + step / 16 + 9_000;
        assert_eq!(wake(1, late), late);
        // No marker for frame 1. Its allowance must not be reused.
        assert_eq!(wake(2, late + step), origin + 2 * step);
        limit.simulation(2);
        limit.follow(Some(pace), true);
        train();
        limit.follow(Some(pace), false);
        assert_eq!(wake(3, late + 3 * step), origin + 4 * step);
    }

    #[test]
    fn restarting_a_beat_clears_samples_but_keeps_the_profile() {
        let chains = Swapchains::default();
        let handle = vk::SwapchainKHR::from_raw(1);
        let limit = chains
            .track(vk::Device::null(), handle, Some(driver), &Arc::default())
            .unwrap();
        let sem = vk::Semaphore::from_raw(7);
        let origin = Time::from_ns(1_000_000_000);
        let step = 6_250_000;
        let pace = Pace {
            origin,
            step_ns: step,
            least: 1,
        };
        limit.configure(fgvk_policy::tuning::Tuning {
            history: 1,
            ..Default::default()
        });
        limit.follow(Some(pace), true);
        limit.starts().delay.observe(origin, origin + 200_000);
        let late = origin + step / 16 + 9_000;
        for (id, trained) in [(1, false), (2, true)] {
            limit.follow(None, false);
            limit.follow(Some(pace), true);
            if trained {
                limit.starts().delay.observe(origin, origin + 200_000);
            }
            chains.sleep(handle, sem, id, 0);
            let wake = limit
                .woke([(sem, id)].into_iter(), late, Time::NEVER)
                .unwrap()
                .0;
            assert_eq!(wake, if trained { late } else { origin + step });
        }
    }

    #[test]
    fn overlapping_swapchains_keep_both_sleeps() {
        for together in [false, true] {
            let chains = Swapchains::default();
            let handles = [1, 2].map(vk::SwapchainKHR::from_raw);
            let waits = [7, 8].map(|s| (vk::Semaphore::from_raw(s), 1));
            let limits = handles.map(|h| {
                chains
                    .track(vk::Device::null(), h, Some(driver), &Arc::default())
                    .unwrap()
            });
            for i in 0..2 {
                limits[i].follow_source(10_000_000);
                chains.sleep(handles[i], waits[i].0, 1, 100 + i as u64);
            }
            if together {
                assert!(chains.woke(waits.into_iter(), Time::NEVER).is_none());
            } else {
                for (i, w) in waits.into_iter().enumerate() {
                    let wake = chains.woke([w].into_iter(), Time::NEVER).unwrap();
                    assert_eq!(wake.swapchain, handles[i]);
                    assert_eq!(wake.sleep, 100 + i as u64);
                }
            }
            for i in 0..2 {
                chains.marker(handles[i], vk::LatencyMarkerNV::SIMULATION_START, 1);
                assert!(limits[i].started(1).is_some());
            }
            assert!(!chains.asleep.load(Relaxed));
        }
    }
}
