// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Moves a source cap from the application's present call to the wait that
//! starts its next frame. Holding the present stalls every later submission
//! of a D3D12 queue thread. See "Low-latency source cap" in RUST-RENDERER.md.
//!
//! A present registers a token. The application's own successful wait on that
//! token sleeps until the release point. An application that never waits on
//! one keeps the ordinary present hold.
use crate::hold::{Hold, Point, Returned};
use ash::vk::{self, Handle};
use fgvk_policy::{predictor::Slept, Time};
use std::{
    cell::RefCell,
    sync::{
        atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering::*},
        Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak,
    },
    time::{Duration, Instant},
};

mod anti_lag;
pub(crate) use anti_lag::Schedule;

const ACTIVATION: u32 = 2;
/// D3D12 queues three frames by default. Allow for scheduling jitter.
const OUTSTANDING: u32 = 6;
const CAPACITY: usize = 32;
const MAX_AGE: u64 = 1_000_000_000;
const HOUR: u64 = 3_600_000_000_000;

fn epoch() -> Instant {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    // Zero stays free to mean "none" in the owner's atomics.
    *EPOCH.get_or_init(|| Instant::now() - Duration::from_nanos(1))
}

pub fn now() -> Time {
    Time::from_ns(epoch().elapsed().as_nanos() as u64)
}

pub fn time(at: Instant) -> Time {
    Time::from_ns(at.saturating_duration_since(epoch()).as_nanos() as u64)
}

pub fn instant(at: Time) -> Instant {
    epoch() + Duration::from_nanos(at.ns())
}

pub fn sleep_until(at: Time) {
    let wait = at.since(now());
    if wait > 0 {
        std::thread::sleep(Duration::from_nanos(wait));
    }
}

/// Where to hold an application that waits on no token. `FGVK_HOLD=acquire`
/// leaves it to the next acquire, which can come after the input of its frame.
pub fn holds_in_present() -> bool {
    static PRESENT: OnceLock<bool> = OnceLock::new();
    *PRESENT.get_or_init(|| std::env::var_os("FGVK_HOLD").is_none_or(|v| v != "acquire"))
}

/// End of a caller's timeout. Very long timeouts are unbounded.
pub fn limit(started: Time, timeout: u64) -> Time {
    if timeout >= HOUR {
        Time::NEVER
    } else {
        Time::from_ns(started.ns().saturating_add(timeout))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Semaphore = 1,
    PresentId = 2,
    LastSubmit = 4,
}
/// The waits of an application's own, each with a token.
const TOKENS: u32 = Kind::Semaphore as u32 | Kind::PresentId as u32 | Kind::LastSubmit as u32;
const ACQUIRE: u32 = 8;
const INPUT: u32 = 16;

/// An application that told when it reads its input starts all its frames
/// there, until it has presented more often than this without telling.
const UNTOLD: u32 = 6;

/// For an application that tells when it reads its input.
#[derive(Default)]
struct Input {
    /// Where the first frame after the latest present starts. None while the
    /// layer does not generate, so that the driver holds the application.
    next: Option<Point>,
    /// The shortest time from one frame to the next, or zero.
    interval: u64,
    /// Frames that began and were not presented yet.
    open: u64,
    starts: anti_lag::Inputs,
    /// Presents since it last told. None if it never did.
    untold: Option<u32>,
}

impl Input {
    fn point(&self, limit: Time) -> Option<Point> {
        self.next.map(|next| Point {
            deadline: (next.deadline + self.open * self.interval).max(limit),
            source: next.source + self.open,
        })
    }

    /// New information about outstanding work may refine this release.
    /// A later frame cannot take the place of the one already asleep.
    fn follow(&self, reserved: Point, limit: Time) -> Option<Point> {
        let revised = self.point(limit)?;
        Some(if revised.source > reserved.source {
            reserved
        } else {
            revised
        })
    }

    fn account_return(&mut self, reserved: Point, last: Option<u64>, slept: Slept) {
        let Some(next) = self.next else { return };
        // A present that crossed the reserved slot already consumed the
        // lead. Charging it again would delay the following input.
        if next.source > reserved.source {
            return;
        }
        if last.is_some_and(|source| source >= next.source) && slept != Slept::Not {
            self.open = 0;
        }
        self.open += 1;
    }
}

/// One present consumes both observations. The last return dates the
/// predictor, but a later open wait must not erase the actual cap wait.
#[derive(Default)]
pub(crate) struct Returns {
    pub latest: Option<Returned>,
    first_cap: Option<(Time, u64)>,
}

impl Returns {
    pub fn held_between(&self, previous: Time, first: Time) -> Option<u64> {
        let inside = |at| previous < at && at <= first;
        if let Some((at, ns)) = self.first_cap.filter(|&(at, _)| inside(at)) {
            return Some(ns.min(at.since(previous)));
        }
        let last = self.latest.filter(|r| inside(r.at))?;
        Some(if last.slept == Slept::Deadline {
            last.cap_ns.min(last.at.since(previous))
        } else {
            0
        })
    }
}

#[repr(u32)]
pub(crate) enum InputHold {
    Ordinary = 0,
    Beat,
    Prediction,
}

#[derive(Default)]
pub struct Owner {
    retired: AtomicBool,
    input_hold: AtomicU32,
    run: AtomicU32,
    outstanding: AtomicU32,
    /// Presents since the last consumed token, even if no new token was offered.
    missed: AtomicU32,
    kinds: AtomicU32,
    /// Where an application that waits on no token goes on.
    acquire: Mutex<Option<Point>>,
    returned: Mutex<Returns>,
    /// What held the application before the wait that is still to return: a
    /// wait that ended without a release, or the present before it.
    pending: Mutex<Slept>,
    input: Mutex<Input>,
    pub gpu: Hold,
}

fn lock<T>(value: &Mutex<T>) -> MutexGuard<'_, T> {
    value.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Owner {
    pub(crate) fn set_input_hold(&self, hold: InputHold) {
        let value = hold as u32;
        if self.input_hold.load(Relaxed) != value {
            self.input_hold.store(value, Release);
        }
    }

    pub(crate) fn predicting_input(&self) -> bool {
        self.input_hold.load(Acquire) == InputHold::Prediction as u32
    }

    pub(crate) fn input_held(&self) -> bool {
        self.input_hold.load(Acquire) != InputHold::Ordinary as u32
    }

    pub fn retired(&self) -> bool {
        self.retired.load(Relaxed)
    }

    /// A change from FIFO to IMMEDIATE can stop both the waits and the
    /// registrations. The outstanding count alone then never grows.
    pub fn begin_present(&self) {
        if self.kinds() & TOKENS != 0 && self.missed.fetch_add(1, Relaxed) >= OUTSTANDING {
            // A wait may have consumed a token while we took the lock.
            let _entries = GATE.lock();
            if self.missed.load(Relaxed) > OUTSTANDING {
                self.stop_waiting();
            }
        }
    }

    /// Under the registry lock, like consumption.
    fn stop_waiting(&self) {
        self.run.store(0, Relaxed);
        self.kinds.fetch_and(!TOKENS, Relaxed);
    }

    /// Two consumed tokens and a bounded backlog prove that the application
    /// starts its frames through these waits.
    pub fn active(&self) -> bool {
        !self.retired()
            && self.run.load(Relaxed) >= ACTIVATION
            && self.outstanding.load(Relaxed) <= OUTSTANDING
    }

    pub fn kinds(&self) -> u32 {
        self.kinds.load(Relaxed)
    }

    /// A token wait can occur *after* the game submits this frame. Inspect
    /// the return without consuming the predictor's observation.
    pub(crate) fn held_during_work(&self, first: Time, present: Time) -> bool {
        self.kinds() & TOKENS != 0
            && lock(&self.returned)
                .latest
                .is_some_and(|r| r.slept != Slept::Not && first < r.at && r.at <= present)
    }

    /// The next frame of an application that waits on no token.
    pub fn set_acquire(&self, point: Option<Point>) {
        *lock(&self.acquire) = point;
    }

    fn acquire_point(&self) -> Option<Point> {
        lock(&self.acquire).filter(|_| self.kinds() & TOKENS == 0 && !self.tells())
    }

    /// The application presented, and its next frame starts here, or where the
    /// driver lets it. `interval` is the shortest time between two, or zero.
    #[cfg(test)]
    pub fn set_input(&self, next: Option<Point>, interval: u64) -> Time {
        self.publish_input(next, interval, None, Default::default(), now())
    }

    pub(crate) fn publish_input(
        &self,
        next: Option<Point>,
        interval: u64,
        timing: Option<&Schedule>,
        tuning: fgvk_policy::tuning::Tuning,
        entry: Time,
    ) -> Time {
        let mut input = lock(&self.input);
        let marker = input.starts.estimate(entry);
        let matched = input.next.is_some() && next.is_some();
        if next.is_none() {
            input.starts = anti_lag::Inputs::default();
        } else {
            let enabled = input.untold.is_some();
            input.starts.publish(timing.filter(|_| enabled), tuning);
        }
        (input.next, input.interval) = (next, interval);
        input.open = input.open.saturating_sub(1);
        input.untold = input.untold.map(|n| n.saturating_add(1));
        drop(input);
        self.gpu.wake();
        if matched {
            marker
        } else {
            Time::ZERO
        }
    }

    /// The application tells when it reads its input, so that is where it is
    /// held, and nowhere else.
    pub fn tells(&self) -> bool {
        lock(&self.input).untold.is_some_and(|n| n <= UNTOLD)
    }

    /// The application tells now. Whether the layer holds it, and the shortest
    /// time between two frames or zero.
    pub fn told(&self) -> (bool, u64) {
        let mut input = lock(&self.input);
        input.untold = Some(0);
        (input.next.is_some(), input.interval)
    }

    /// Hold the application until it should read the input of its next frame,
    /// but not only until before `limit`.
    #[cfg(test)]
    pub fn hold_input(&self, limit: Time) {
        self.told();
        self.hold_anti_lag(limit, None, 0)
    }

    pub(crate) fn hold_anti_lag(&self, limit: Time, frame: Option<u64>, cap: u32) {
        self.kinds.fetch_or(INPUT, Relaxed);
        let (reserved, beat) = {
            let input = lock(&self.input);
            let Some(point) = input.point(limit) else {
                return;
            };
            (point, input.starts.running())
        };
        let returned = beat
            .then(|| self.on_beat(reserved, limit, cap, frame.is_none()))
            .flatten()
            .unwrap_or_else(|| {
                self.gpu
                    .follow(|| lock(&self.input).follow(reserved, limit), Time::NEVER)
            });
        let last = self.gpu.last().map(|(source, _)| source);
        let mut input = lock(&self.input);
        input.account_return(reserved, last, returned.slept);
        if input.untold.is_some() && input.next.is_some() {
            input.starts.note(frame, returned.at, cap);
        }
        drop(input);
        self.went_on(returned);
    }

    pub fn acquire_release(&self, now: Time) -> Option<Time> {
        self.acquire_point().map(|point| self.gpu.at(point, now))
    }

    /// Hold an application that waits on no token at the end of its present,
    /// before it reads input for the next frame. The acquire after it then
    /// has nothing left to wait for.
    pub fn hold(&self, prior_cap_ns: u64) {
        let started = now();
        if let Some(point) = self.acquire_point() {
            let held = self.gpu.at(point, started) > started;
            let returned = after_present_wait(self.gpu.sleep(point, Time::NEVER), prior_cap_ns);
            self.acquired(held, returned);
            self.set_acquire(None);
        }
    }

    pub fn acquire_returned(&self, held_ns: u64) {
        if let Some(point) = self.acquire_point() {
            let mut returned = self.gpu.returned(point, held_ns > 0);
            if returned.slept == Slept::Deadline {
                returned.cap_ns = held_ns;
            }
            self.acquired(held_ns > 0, returned);
        }
    }

    fn acquired(&self, held: bool, returned: Returned) {
        if held {
            self.kinds.fetch_or(ACQUIRE, Relaxed);
        }
        self.went_on(returned);
    }

    pub(crate) fn went_on(&self, mut returned: Returned) {
        // An application that asks again and again finds the last wait open.
        let pending = std::mem::take(&mut *lock(&self.pending));
        let mut returns = lock(&self.returned);
        if returned.cap_ns != 0 && returned.slept == Slept::Deadline {
            returns
                .first_cap
                .get_or_insert((returned.at, returned.cap_ns));
        }
        // The one before can be the one of the next source to be presented.
        let before = returns.latest.map_or(Slept::Not, |r| r.slept);
        returned.slept = returned.slept.max(pending).max(before);
        returns.latest = Some(returned);
    }

    /// The application slept, or was told to ask again, before the wait that
    /// lets it go on.
    pub fn slept(&self, slept: Slept) {
        let mut pending = lock(&self.pending);
        *pending = slept.max(*pending);
    }

    /// The latest release that returned to the application, taken once, with
    /// the strongest that the application slept for since the last call.
    pub fn take_returned(&self) -> Option<Returned> {
        self.take_returns().latest
    }

    pub(crate) fn take_returns(&self) -> Returns {
        std::mem::take(&mut *lock(&self.returned))
    }

    fn settle(&self) {
        // Changed only under the registry lock.
        let left = self.outstanding.load(Relaxed).saturating_sub(1);
        self.outstanding.store(left, Relaxed);
    }
}

/// These two deadline waits ran sequentially in this present. Other
/// threads' holds can overlap and are never added here.
fn after_present_wait(mut returned: Returned, prior_cap_ns: u64) -> Returned {
    if returned.slept == Slept::Deadline && returned.cap_ns != 0 {
        returned.cap_ns = returned.cap_ns.saturating_add(prior_cap_ns);
    }
    returned
}

/// One swapchain's identity. Dropping it retires its tokens, so a drain or a
/// reused semaphore handle never sleeps for it.
#[derive(Default)]
pub struct Token(Arc<Owner>);

impl std::ops::Deref for Token {
    type Target = Arc<Owner>;
    fn deref(&self) -> &Arc<Owner> {
        &self.0
    }
}

impl Drop for Token {
    fn drop(&mut self) {
        self.retire();
    }
}

impl Token {
    /// Superseding a swapchain ends its waits even if the handle stays alive.
    pub(crate) fn retire(&self) {
        if self.0.retired.swap(true, Relaxed) {
            return;
        }
        lock(&self.0.input).next = None;
        self.0.gpu.stop();
        GATE.forget(&self.0);
    }
}

struct Entry {
    kind: Kind,
    key: u64,
    value: u64,
    point: Point,
    registered: Time,
    owner: Weak<Owner>,
}

pub struct Release {
    /// From what was known when the wait began.
    pub at: Time,
    point: Point,
    /// None keeps the token: the caller's timeout ends first.
    pub owner: Option<Arc<Owner>>,
}

impl Release {
    /// Hold the calling thread, then return the wait's own result. A point
    /// past the caller's timeout reports the timeout instead.
    pub fn finish(self, limit: Time, status: vk::Result) -> vk::Result {
        let Some(owner) = self.owner else {
            sleep_until(self.at.min(limit));
            return vk::Result::TIMEOUT;
        };
        owner.went_on(owner.gpu.sleep(self.point, limit));
        status
    }
}

pub struct Gate {
    entries: Mutex<Vec<Entry>>,
    count: AtomicUsize,
}

pub static GATE: Gate = Gate::new();

impl Gate {
    const fn new() -> Self {
        Self {
            entries: Mutex::new(Vec::new()),
            count: AtomicUsize::new(0),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.count.load(Acquire) == 0
    }

    fn lock(&self) -> MutexGuard<'_, Vec<Entry>> {
        self.entries.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn record(
        &self,
        owner: &Arc<Owner>,
        kind: Kind,
        key: u64,
        value: u64,
        point: Point,
        now: Time,
    ) {
        let mut entries = self.lock();
        // An equal or lower value means that the handle was reused. Older
        // tokens can no longer be matched.
        entries.retain(|e| {
            let stale = e.kind == kind && e.key == key && e.value >= value
                || now.since(e.registered) > MAX_AGE;
            if stale {
                if let Some(owner) = e.owner.upgrade() {
                    owner.settle();
                }
            }
            !stale
        });
        // The application stopped waiting. Hold it in its presents again, and
        // keep a bounded backlog so that a later wait can be observed.
        if owner.outstanding.load(Relaxed) >= OUTSTANDING {
            owner.stop_waiting();
            let old = Arc::downgrade(owner);
            match entries.iter().position(|e| e.owner.ptr_eq(&old)) {
                Some(index) => {
                    entries.remove(index);
                    owner.settle();
                }
                None => owner.outstanding.store(0, Relaxed),
            }
        }
        if entries.len() >= CAPACITY {
            if let Some(owner) = entries.remove(0).owner.upgrade() {
                owner.settle();
            }
        }
        if entries.try_reserve(1).is_ok() {
            entries.push(Entry {
                kind,
                key,
                value,
                point,
                registered: now,
                owner: Arc::downgrade(owner),
            });
            owner.outstanding.fetch_add(1, Relaxed);
        }
        self.count.store(entries.len(), Release);
    }

    fn satisfied(
        &self,
        now: Time,
        limit: Time,
        matches: impl Fn(&Entry) -> bool,
    ) -> Option<Release> {
        let mut entries = self.lock();
        let mut latest: Option<(Time, Point, Arc<Owner>)> = None;
        for entry in entries.iter() {
            if !matches(entry) || now.since(entry.registered) > MAX_AGE {
                continue;
            }
            let Some(owner) = entry.owner.upgrade() else {
                continue;
            };
            // A wait armed just before the switch must not also
            // add another hold to the same source.
            if owner.retired() || owner.input_held() {
                continue;
            }
            let at = owner.gpu.at(entry.point, now);
            if latest.as_ref().is_none_or(|(old, ..)| at > *old) {
                latest = Some((at, entry.point, owner));
            }
        }
        if let Some((at, point, owner)) = latest.take_if(|(at, ..)| *at > limit) {
            owner.slept(point.reason(at));
            return Some(Release {
                at,
                point,
                owner: None,
            });
        }
        entries.retain(|e| {
            if !matches(e) {
                return true;
            }
            if let Some(owner) = e.owner.upgrade() {
                owner.settle();
                if now.since(e.registered) <= MAX_AGE && !owner.retired() && !owner.input_held() {
                    owner.missed.store(0, Relaxed);
                    owner.run.fetch_add(1, Relaxed);
                    owner.kinds.fetch_or(e.kind as u32, Relaxed);
                }
            }
            false
        });
        self.count.store(entries.len(), Release);
        latest.map(|(at, point, owner)| Release {
            at,
            point,
            owner: Some(owner),
        })
    }

    /// Call after a successful wait for all of these timeline values.
    pub fn semaphores(
        &self,
        waited: impl Iterator<Item = (vk::Semaphore, u64)> + Clone,
        now: Time,
        limit: Time,
    ) -> Option<Release> {
        self.satisfied(now, limit, |e| {
            e.kind != Kind::PresentId
                && waited
                    .clone()
                    .any(|(s, value)| s.as_raw() == e.key && e.value <= value)
        })
    }

    /// Call after a successful wait for a present ID, which also covers
    /// every lower ID of the swapchain.
    pub fn present(
        &self,
        swapchain: vk::SwapchainKHR,
        id: u64,
        now: Time,
        limit: Time,
    ) -> Option<Release> {
        self.satisfied(now, limit, |e| {
            e.kind == Kind::PresentId && e.key == swapchain.as_raw() && e.value <= id
        })
    }

    fn forget(&self, owner: &Arc<Owner>) {
        let mut entries = self.lock();
        entries.retain(|e| {
            e.owner
                .upgrade()
                .is_some_and(|live| !Arc::ptr_eq(&live, owner))
        });
        self.count.store(entries.len(), Release);
    }
}

/// What a thread submitted to a queue since its last present there.
#[derive(Clone, Copy, Default)]
struct Mark {
    queue: vk::Queue,
    /// The timeline signal of the last submission.
    signal: Option<(vk::Semaphore, u64)>,
    /// How long all of them took in the driver, in ns.
    blocked: u64,
}

struct Armed {
    owner: Arc<Owner>,
    queue: vk::Queue,
    point: Point,
}

#[derive(Default)]
struct Thread {
    armed: Option<Armed>,
    marks: [Mark; 4],
    next: usize,
}

impl Thread {
    /// The mark of this queue. A new queue takes the place of the oldest one.
    fn mark(&mut self, queue: vk::Queue) -> &mut Mark {
        let known = self.marks.iter().position(|m| m.queue == queue);
        let index = known.unwrap_or_else(|| {
            let index = self.next;
            self.next = (index + 1) % self.marks.len();
            self.marks[index] = Mark {
                queue,
                ..Mark::default()
            };
            index
        });
        &mut self.marks[index]
    }
}

thread_local! {
    static THREAD: RefCell<Thread> = RefCell::default();
}

fn with_thread<R>(call: impl FnOnce(&mut Thread) -> R) -> Option<R> {
    // A thread can still submit from a destructor after its storage ended.
    THREAD
        .try_with(|t| t.try_borrow_mut().ok().map(|mut t| call(&mut t)))
        .ok()
        .flatten()
}

/// Only the submission right after a present can carry its token.
pub fn arm(owner: &Arc<Owner>, queue: vk::Queue, point: Point) {
    with_thread(|t| {
        t.armed = Some(Armed {
            owner: owner.clone(),
            queue,
            point,
        })
    });
}

/// A present takes the mark on entry, so none carries an earlier frame's. The
/// time is how long this thread's submissions to the queue took since its last
/// present, in ns.
pub fn enter_present(queue: vk::Queue) -> (Option<(vk::Semaphore, u64)>, u64) {
    with_thread(|t| {
        t.armed = None;
        let mark = t.marks.iter_mut().find(|m| m.queue == queue)?;
        Some((mark.signal.take(), std::mem::take(&mut mark.blocked)))
    })
    .flatten()
    .unwrap_or_default()
}

/// Call after each submission of the application, with its duration. The old
/// vkQueueSubmit counts as well: a full driver blocks it in the same way.
pub fn submitted(queue: vk::Queue, took_ns: u64) {
    with_thread(|t| t.mark(queue).blocked += took_ns);
}

fn timeline(infos: &[vk::SemaphoreSubmitInfo<'_>]) -> Option<(vk::Semaphore, u64)> {
    infos
        .iter()
        .rev()
        .find(|s| s.semaphore != vk::Semaphore::null() && s.value != 0)
        .map(|s| (s.semaphore, s.value))
}

/// # Safety
/// The submissions and their arrays must be readable, as vkQueueSubmit2
/// requires of its caller.
pub unsafe fn observe_submit(
    gate: &Gate,
    queue: vk::Queue,
    submits: &[vk::SubmitInfo2<'_>],
    fence: vk::Fence,
) {
    fn signals<'a>(s: &'a vk::SubmitInfo2<'a>) -> &'a [vk::SemaphoreSubmitInfo<'a>] {
        if s.signal_semaphore_info_count == 0 || s.p_signal_semaphore_infos.is_null() {
            return &[];
        }
        // SAFETY: the caller supplies a readable array for each nonzero count.
        unsafe {
            std::slice::from_raw_parts(
                s.p_signal_semaphore_infos,
                s.signal_semaphore_info_count as usize,
            )
        }
    }
    let armed = with_thread(|t| {
        if let Some(last) = submits.last() {
            t.mark(queue).signal = timeline(signals(last));
        }
        t.armed.take()
    })
    .flatten();
    let Some(armed) = armed.filter(|a| a.queue == queue && fence == vk::Fence::null()) else {
        return;
    };
    let [only] = submits else {
        return;
    };
    if only.command_buffer_info_count != 0 || only.wait_semaphore_info_count != 0 {
        return;
    }
    let [signal] = signals(only) else {
        return;
    };
    if let Some((semaphore, value)) = timeline(std::slice::from_ref(signal)) {
        gate.record(
            &armed.owner,
            Kind::Semaphore,
            semaphore.as_raw(),
            value,
            armed.point,
            now(),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hold::{tests::busy, MAX_DELAY};

    const MS: u64 = 1_000_000;
    fn at(ns: u64) -> Time {
        Time::from_ns(ns)
    }
    fn point(deadline: Time) -> Point {
        Point {
            deadline,
            source: 1,
        }
    }
    fn semaphore(raw: u64) -> vk::Semaphore {
        vk::Semaphore::from_raw(raw)
    }
    fn wait(gate: &Gate, value: u64, now: u64, limit: Time) -> Option<Release> {
        gate.semaphores([(semaphore(7), value)].into_iter(), at(now), limit)
    }
    #[test]
    fn a_token_before_an_input_prediction_cannot_hold_the_game_twice() {
        let gate = Gate::new();
        let owner = Arc::new(Owner::default());
        token(&gate, &owner, 2, 50, 0);
        owner.set_input_hold(InputHold::Prediction);
        assert!(gate
            .semaphores([(semaphore(7), 2)].into_iter(), at(5), at(8))
            .is_none());
        assert!(gate.is_empty());
        assert_eq!(owner.kinds(), 0);
        owner.set_input_hold(InputHold::Ordinary);
        token(&gate, &owner, 3, 50, 0);
        assert!(gate
            .semaphores([(semaphore(7), 3)].into_iter(), at(5), at(8))
            .is_some());
    }

    #[test]
    fn a_driver_or_beat_hold_also_disarms_old_tokens() {
        let gate = Gate::new();
        let owner = Arc::new(Owner::default());
        token(&gate, &owner, 2, 50, 0);
        owner.set_input_hold(InputHold::Beat);
        assert!(!owner.predicting_input());
        assert!(wait(&gate, 2, 5, at(8)).is_none());
        assert!(gate.is_empty());
        assert_eq!(owner.kinds(), 0);
        owner.set_input_hold(InputHold::Ordinary);
        token(&gate, &owner, 3, 60, 6);
        assert!(wait(&gate, 3, 7, at(8)).is_some());
    }

    fn token(gate: &Gate, owner: &Arc<Owner>, value: u64, deadline: u64, now: u64) {
        gate.record(
            owner,
            Kind::Semaphore,
            7,
            value,
            point(at(deadline)),
            at(now),
        );
    }

    #[test]
    fn only_a_hold_after_work_started_can_hide_an_empty_queue() {
        let owner = Owner::default();
        let held = Returned {
            at: at(20),
            cap_ns: 0,
            prediction: None,
            slept: Slept::Prediction,
        };
        owner.went_on(held);
        assert!(!owner.held_during_work(at(10), at(30)));
        owner.kinds.store(Kind::LastSubmit as u32, Relaxed);
        assert!(!owner.held_during_work(at(20), at(30)));
        assert!(!owner.held_during_work(at(10), at(19)));
        assert!(owner.held_during_work(at(10), at(20)));
        assert_eq!(owner.take_returned(), Some(held));
        assert!(!owner.held_during_work(at(10), at(30)));
        owner.went_on(Returned {
            slept: Slept::Not,
            ..held
        });
        assert!(!owner.held_during_work(at(10), at(30)));
    }

    #[test]
    fn an_open_wait_cannot_erase_or_redate_a_cap_wait() {
        let owner = Owner::default();
        let held = Returned {
            at: at(118),
            cap_ns: 8,
            prediction: None,
            slept: Slept::Deadline,
        };
        for later in [119, 124] {
            owner.went_on(held);
            owner.went_on(Returned {
                at: at(later),
                cap_ns: 0,
                slept: Slept::Not,
                ..held
            });
            let returns = owner.take_returns();
            let latest = returns.latest.unwrap();
            assert_eq!(latest.at, at(later));
            assert_eq!(latest.slept, Slept::Deadline);
            assert_eq!(returns.held_between(at(100), at(120)), Some(8));
            assert_eq!(returns.held_between(at(115), at(120)), Some(3));
            assert_eq!(returns.held_between(at(100), at(117)), None);
            assert_eq!(returns.held_between(at(118), at(125)), Some(0));
            assert_eq!(owner.take_returns().held_between(at(100), at(125)), None);
        }
    }

    #[test]
    fn two_waits_activate_and_an_abandoned_backlog_deactivates() {
        let (gate, owner) = (Gate::new(), Arc::<Owner>::default());
        for value in 1..=2 {
            assert!(!owner.active());
            token(&gate, &owner, value, 10, 0);
            assert_eq!(wait(&gate, value, 0, Time::NEVER).unwrap().at, at(10));
        }
        assert!(owner.active());
        assert_eq!(owner.kinds(), Kind::Semaphore as u32);
        owner.set_acquire(Some(point(at(20))));
        assert_eq!(owner.acquire_point(), None);
        for value in 3..=9 {
            token(&gate, &owner, value, 10, 0);
        }
        assert!(!owner.active());
        assert_eq!(gate.lock().len(), OUTSTANDING as usize);
        // From now on its presents hold it, until it waits again.
        assert_eq!(owner.acquire_point(), Some(point(at(20))));
        assert!(wait(&gate, 9, 0, Time::NEVER).is_some());
        assert_eq!(owner.acquire_point(), None);
    }

    #[test]
    fn waits_survive_a_gap_but_expire_even_without_new_tokens() {
        let owner = Token::default();
        let chain = vk::SwapchainKHR::from_raw(77);
        let next = point(at(20));
        owner.set_acquire(Some(next));
        let consume = |id| {
            GATE.record(&owner, Kind::PresentId, 77, id, next, at(0));
            assert_eq!(
                GATE.present(chain, id, at(0), Time::NEVER).unwrap().at,
                at(20)
            );
        };
        consume(1);
        consume(2);
        for id in 3..10 {
            for _ in 0..OUTSTANDING {
                owner.begin_present();
                assert!(owner.active());
                assert_eq!(owner.acquire_point(), None);
            }
            consume(id);
        }
        for _ in 0..=OUTSTANDING {
            owner.begin_present();
        }
        assert!(!owner.active());
        assert_eq!(owner.acquire_point(), Some(next));
        consume(10);
        assert!(!owner.active());
        consume(11);
        assert!(owner.active());
    }

    #[test]
    fn a_short_timeout_keeps_the_token_and_its_gpu_hold() {
        let (gate, owner) = (Gate::new(), Arc::<Owner>::default());
        busy(&owner.gpu, 1, at(7 * MS));
        gate.record(&owner, Kind::LastSubmit, 7, 1, point(at(MS)), at(0));
        let first = wait(&gate, 1, 2 * MS, at(3 * MS)).unwrap();
        assert!(first.owner.is_none());
        assert_eq!(first.at, at(7 * MS));
        let second = wait(&gate, 1, 6 * MS, Time::NEVER).unwrap();
        assert!(second.owner.is_some());
        assert_eq!(second.at, at(7 * MS));
        assert!(gate.is_empty());
    }

    #[test]
    fn a_present_cannot_move_a_sleeping_input_to_the_next_frame() {
        let point = |n| Point {
            source: n,
            deadline: Time::from_ns(n * 31_250_000),
        };
        let mut input = Input {
            next: Some(point(1)),
            interval: 31_250_000,
            ..Default::default()
        };
        let first = input.point(Time::ZERO).unwrap();
        input.next = Some(point(2));
        assert_eq!(input.follow(first, Time::ZERO), Some(first));
        input.account_return(first, None, Slept::Deadline);
        assert_eq!(input.point(Time::ZERO), Some(point(2)));
        input.next = None;
        assert_eq!(input.follow(first, Time::ZERO), None);
    }

    #[test]
    fn anti_lag_timestamp_requires_a_single_input_between_presents() {
        let owner = Owner::default();
        let next = Some(Point {
            deadline: Time::ZERO,
            source: 1,
        });
        assert_eq!(owner.set_input(next, 0), Time::ZERO);
        let start = now();
        owner.hold_input(Time::ZERO);
        let marker = owner.set_input(next, 0);
        assert!(marker >= start && marker <= now());
        assert_eq!(owner.set_input(next, 0), Time::ZERO);
        owner.hold_input(Time::ZERO);
        owner.hold_input(Time::ZERO);
        assert_eq!(owner.set_input(next, 0), Time::ZERO);
        assert_eq!(owner.set_input(next, 0), Time::ZERO);
        owner.hold_input(Time::ZERO);
        assert_eq!(owner.set_input(None, 0), Time::ZERO);
    }

    #[test]
    fn a_frame_that_begins_early_waits_for_the_ones_before_it() {
        let owner = Owner::default();
        let start = now();
        let next = |source| {
            Some(Point {
                deadline: Time::ZERO,
                source,
            })
        };
        // The GPU is busy with source 1 for 20 ms and needs 10 ms for each.
        busy(&owner.gpu, 1, start + 20 * MS);
        owner.set_input(next(1), 0);
        owner.hold_input(Time::ZERO);
        assert!(now() >= start + 20 * MS);
        // The next frame begins before that one is presented.
        std::thread::scope(|threads| {
            let game = threads.spawn(|| {
                owner.hold_input(Time::ZERO);
                now()
            });
            std::thread::sleep(Duration::from_millis(2));
            owner.set_input(next(2), 0);
            assert!(game.join().unwrap() >= start + 30 * MS);
        });
        assert_eq!(lock(&owner.input).open, 1);
    }

    #[test]
    fn a_full_queue_and_an_open_frame_still_hold_the_game() {
        let owner = Owner::default();
        let start = now();
        // The batches of sources 2 to 4 are in flight and need 10 ms each.
        busy(&owner.gpu, 1, start);
        let next = Point {
            deadline: Time::ZERO,
            source: 4,
        };
        owner.set_input(Some(next), 0);
        lock(&owner.input).open = 1;
        owner.hold_input(Time::ZERO);
        assert!(now() >= start + 30 * MS);
    }

    #[test]
    fn a_frame_that_never_arrives_delays_the_next_one_only_once() {
        let owner = Owner::default();
        busy(&owner.gpu, 1, now() + 5 * MS);
        let next = Point {
            deadline: Time::ZERO,
            source: 1,
        };
        owner.set_input(Some(next), 0);
        owner.hold_input(Time::ZERO);
        // It is not presented. The next one waits as if it still came.
        let start = now();
        owner.hold_input(Time::ZERO);
        assert!(now().since(start) >= 5 * MS);
        assert_eq!(lock(&owner.input).open, 1);
        owner.set_input(Some(next), 0);
        assert_eq!(lock(&owner.input).open, 0);
    }

    #[test]
    fn a_game_that_asks_until_the_release_counts_as_held() {
        // Once until the end of the batch, once until its own deadline.
        for (end, deadline, slept) in [
            (40 * MS, 0, Slept::Prediction),
            (0, 40 * MS, Slept::Deadline),
        ] {
            let (gate, owner) = (Gate::new(), Arc::<Owner>::default());
            let start = now().ns();
            busy(&owner.gpu, 1, at(start + end));
            let point = point(at(start + deadline));
            gate.record(&owner, Kind::LastSubmit, 7, 1, point, at(start));
            let mut refused = 0;
            loop {
                let limit = limit(now(), 0);
                let release = wait(&gate, 1, now().ns(), limit).unwrap();
                if release.finish(limit, vk::Result::SUCCESS) == vk::Result::SUCCESS {
                    break;
                }
                refused += 1;
                std::thread::yield_now();
            }
            let returned = owner.take_returned().unwrap();
            assert!(refused > 0 && returned.at >= at(start + 40 * MS));
            assert_eq!(returned.slept, slept);
            // It counts only for the source that it was for.
            owner.went_on(owner.gpu.returned(point, false));
            assert_eq!(owner.take_returned().unwrap().slept, Slept::Not);
            // Neither does the present that the cap held before it.
            owner.slept(Slept::Deadline);
            owner.went_on(owner.gpu.returned(point, false));
            assert_eq!(owner.take_returned().unwrap().slept, Slept::Deadline);
        }
    }

    #[test]
    fn unrelated_older_and_retired_tokens_never_hold() {
        let (gate, owner) = (Gate::new(), Arc::<Owner>::default());
        token(&gate, &owner, 5, 10 * MS, 0);
        assert!(wait(&gate, 4, 0, Time::NEVER).is_none());
        assert!(gate
            .present(vk::SwapchainKHR::from_raw(7), 9, at(0), Time::NEVER)
            .is_none());
        // A stale registration is consumed without a delay.
        assert!(wait(&gate, 5, MAX_AGE + 1, Time::NEVER).is_none());
        assert_eq!(owner.kinds(), 0);
        token(&gate, &owner, 6, 10 * MS, 0);
        gate.forget(&owner);
        assert!(gate.is_empty());
        token(&gate, &owner, 6, 900 * MS, 0);
        assert_eq!(wait(&gate, 6, 0, Time::NEVER).unwrap().at, at(MAX_DELAY));
    }

    #[test]
    fn present_ids_cover_lower_ids_and_reused_values_replace_old_tokens() {
        let (gate, owner) = (Gate::new(), Arc::<Owner>::default());
        let chain = vk::SwapchainKHR::from_raw(3);
        for (id, deadline) in [(1, 10), (2, 20), (3, 30)] {
            gate.record(&owner, Kind::PresentId, 3, id, point(at(deadline)), at(0));
        }
        assert_eq!(
            gate.present(chain, 2, at(0), Time::NEVER).unwrap().at,
            at(20)
        );
        gate.record(&owner, Kind::PresentId, 3, 1, point(at(40)), at(0));
        assert_eq!(gate.lock().len(), 1);
        assert_eq!(owner.outstanding.load(Relaxed), 1);
    }

    #[test]
    fn only_the_next_signal_only_submission_carries_the_token() {
        let (gate, owner) = (Gate::new(), Arc::<Owner>::default());
        let queue = vk::Queue::from_raw(1);
        let signal = [vk::SemaphoreSubmitInfo::default()
            .semaphore(semaphore(7))
            .value(4)];
        let command = [vk::CommandBufferSubmitInfo::default()];
        let plain = [vk::SubmitInfo2::default().signal_semaphore_infos(&signal)];
        let work = [plain[0].command_buffer_infos(&command)];
        // SAFETY: all arrays are live, and nothing reaches Vulkan.
        let submit = |queue, submits: &[vk::SubmitInfo2<'_>]| unsafe {
            observe_submit(&gate, queue, submits, vk::Fence::null())
        };
        arm(&owner, queue, point(at(10)));
        submit(queue, &work);
        submit(queue, &plain);
        assert!(gate.is_empty());
        arm(&owner, queue, point(at(10)));
        submit(vk::Queue::from_raw(2), &plain);
        submit(queue, &plain);
        assert!(gate.is_empty());
        arm(&owner, queue, point(at(10)));
        submit(queue, &plain);
        assert_eq!(wait(&gate, 4, 0, Time::NEVER).unwrap().at, at(10));
        // The mark is per queue, taken once, and entering a present disarms.
        arm(&owner, queue, point(at(10)));
        submitted(queue, 5);
        submitted(queue, 6);
        submitted(vk::Queue::from_raw(3), 7);
        assert_eq!(enter_present(queue), (Some((semaphore(7), 4)), 11));
        assert_eq!(enter_present(queue), (None, 0));
        submit(queue, &plain);
        assert!(gate.is_empty());
        // vkQueueSubmit only reports its time and leaves the signal alone.
        submitted(queue, 8);
        assert_eq!(enter_present(queue), (Some((semaphore(7), 4)), 8));
        let old = vk::Queue::from_raw(4);
        submitted(old, 9);
        assert_eq!(enter_present(old), (None, 9));
    }

    #[test]
    fn acquire_fallback_stops_once_any_token_is_used() {
        let owner = Owner::default();
        assert_eq!(owner.acquire_release(at(0)), None);
        busy(&owner.gpu, 1, at(25));
        owner.set_acquire(Some(point(at(10))));
        assert_eq!(owner.acquire_release(at(20)), Some(at(25)));
        assert_eq!(owner.acquire_release(at(24)), Some(at(25)));
        owner.kinds.store(Kind::LastSubmit as u32, Relaxed);
        assert_eq!(owner.acquire_release(at(24)), None);
    }

    #[test]
    fn only_a_second_cap_wait_in_this_present_combines_with_the_first() {
        let held = Returned {
            at: at(120),
            slept: Slept::Deadline,
            cap_ns: 5,
            prediction: None,
        };
        let combined = after_present_wait(held, 3);
        assert_eq!(combined.cap_ns, 8);
        let owner = Owner::default();
        owner.went_on(combined);
        let returns = owner.take_returns();
        assert_eq!(returns.held_between(at(100), at(121)), Some(8));
        assert_eq!(returns.held_between(at(116), at(121)), Some(4));
        assert_eq!(returns.held_between(at(100), at(119)), None);
        for slept in [Slept::Not, Slept::Prediction, Slept::Deadline] {
            let open = Returned {
                slept,
                cap_ns: 0,
                ..held
            };
            assert_eq!(after_present_wait(open, 3), open);
        }
    }

    #[test]
    fn a_held_present_leaves_nothing_for_the_acquire() {
        let owner = Owner::default();
        owner.hold(0);
        assert_eq!(owner.take_returned(), None);
        let end = now() + 3 * MS;
        busy(&owner.gpu, 1, end);
        owner.set_acquire(Some(point(at(1))));
        owner.hold(MS);
        let returned = owner.take_returned().unwrap();
        assert!(now() >= end && returned.at >= end);
        assert_eq!(returned.slept, Slept::Prediction);
        assert_eq!(returned.cap_ns, 0);
        assert_eq!(owner.kinds(), ACQUIRE);
        assert_eq!(owner.acquire_release(at(0)), None);
        // A second release before the next present does not hide it.
        owner.went_on(returned);
        owner.went_on(owner.gpu.returned(point(at(1)), false));
        assert_eq!(owner.take_returned().unwrap().slept, Slept::Prediction);
        // A point in the past does not count as a hold.
        let late = Owner::default();
        late.set_acquire(Some(point(at(1))));
        late.hold(0);
        assert_eq!(late.kinds(), 0);
        assert!(late.take_returned().is_some());
    }

    #[test]
    fn an_application_with_its_own_wait_is_not_held_in_the_present() {
        for kind in [Kind::Semaphore, Kind::PresentId, Kind::LastSubmit] {
            let owner = Owner::default();
            owner.kinds.store(kind as u32, Relaxed);
            owner.set_acquire(Some(point(now() + 200 * MS)));
            let started = now();
            owner.hold(0);
            assert!(now().since(started) < 100_000_000);
            assert_eq!(owner.take_returned(), None);
        }
    }

    #[test]
    fn finite_timeouts_end_and_long_ones_do_not() {
        assert_eq!(limit(at(5), 10), at(15));
        assert_eq!(limit(at(5), HOUR), Time::NEVER);
        assert_eq!(limit(at(5), u64::MAX), Time::NEVER);
    }
}
