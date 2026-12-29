// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! Screen images that belong to the generated frames. The worker always holds
//! them, and each source carries its reservation through submission,
//! presentation or cancellation. The caller only takes one that is ready, and
//! never waits for it, for an image or for a WSI host lock.
use super::{
    output, transfers, vk, Arc, AtomicBool, Direct, Factory, Look, Ordering, Pool, Request, Result,
    State, Status, Storage, FAILED, SLOTS, TIMEOUT, UNSUPPORTED,
};
use crate::{backend::DirectOutput, transport::retry_allocation};
use std::{
    slice,
    sync::{atomic::AtomicU64, Mutex, PoisonError},
};

/// A handoff has no copy slot. The worker's normal output code will clear
/// outstanding on presentation. A failure before that point goes through
/// drain_first before ordinary release_outstanding can index a copy slot.
const HANDED: usize = SLOTS;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// Ready for the next generated frame once its fence has signalled.
    Parked,
    /// The caller took it. No queue has consumed its binary signal yet.
    Acquired,
    /// The generator accepted the wait and will signal the image semaphore.
    Submitted,
    /// A queue submission consumes the last outstanding signal. Its fence
    /// must complete before we can release the image or reuse the binaries.
    Draining,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Booking {
    index: u32,
    phase: Phase,
    /// Evidence for this acquisition only. A recycled image needs a new check.
    ready: bool,
}

impl Booking {
    fn observe(&mut self, poll: impl FnOnce() -> Result<bool>) -> Result<bool> {
        if !self.ready {
            self.ready = poll()?;
        }
        Ok(self.ready)
    }

    /// The binary can already have been consumed when its paired fence
    /// is still pending. Both operations must finish before re-use.
    fn releasable(
        &mut self,
        drained: impl FnOnce() -> Result<bool>,
        writable: impl FnOnce() -> Result<bool>,
    ) -> Result<bool> {
        Ok(self.phase == Phase::Draining && drained()? && self.observe(writable)?)
    }

    fn unconsumed(
        self,
        acquired: vk::Semaphore,
        signals: &[vk::Semaphore],
    ) -> Result<vk::Semaphore> {
        match self.phase {
            Phase::Parked | Phase::Acquired => Ok(acquired),
            Phase::Submitted => signals.get(self.index as usize).copied().ok_or(FAILED),
            Phase::Draining => Err(FAILED),
        }
    }
}

#[derive(Default)]
struct Ledger {
    held: Option<Booking>,
    booked: u64,
    taken: u64,
    handed: u64,
    abandoned: u64,
    skipped: u64,
    released: u64,
}

impl Ledger {
    fn book(&mut self, index: u32) {
        debug_assert!(self.held.is_none());
        self.booked += 1;
        self.held = Some(Booking {
            index,
            phase: Phase::Parked,
            ready: false,
        });
    }

    /// Only a confirmed acquire may put a wait on the application's queue.
    fn take(&mut self, poll: impl FnOnce() -> Result<bool>) -> Result<Option<u32>> {
        let Some(held) = self.held.as_mut().filter(|h| h.phase == Phase::Parked) else {
            return Ok(None);
        };
        if !held.observe(poll)? {
            return Ok(None);
        }
        held.phase = Phase::Acquired;
        self.taken += 1;
        Ok(Some(held.index))
    }
}

/// The acquire fence and cancellation fence can be in flight together.
/// The worker and caller can use different reservations concurrently.
struct Reservation {
    acquired: vk::Semaphore,
    writable: vk::Fence,
    drained: vk::Fence,
    ledger: Mutex<Ledger>,
}

/// Without its surface a swapchain has no display that could want the image
/// back. Closing goes on, and the next acquire reports the loss.
pub(super) fn released(status: Status) -> Status {
    match status {
        Status::ERROR_SURFACE_LOST_KHR => Status::SUCCESS,
        other => other,
    }
}

impl Reservation {
    /// The caller holds this reservation's ledger. The acquire semaphore
    /// remains in the GPU submission even after a successful host check.
    fn poll(&self, owner: &Factory) -> Result<bool> {
        // SAFETY: this live fence belongs to the acquisition in the ledger.
        unsafe { owner.device.get_fence_status(self.writable) }
    }
}

pub(super) struct First {
    handle: vk::SwapchainKHR,
    acquire: vk::PFN_vkAcquireNextImageKHR,
    release: vk::PFN_vkReleaseSwapchainImagesEXT,
    stopping: Arc<AtomicBool>,
    draining: Arc<AtomicBool>,
    images: Vec<vk::Image>,
    signals: Vec<vk::Semaphore>,
    reservations: Vec<Reservation>,
    handed: AtomicU64,
    /// Generated frames that found no image, and are copied.
    missed: AtomicU64,
}

impl First {
    pub(super) fn create(
        factory: &Factory,
        state: &State,
        handle: vk::SwapchainKHR,
        storage: &mut Storage,
    ) -> Result<Option<Arc<Self>>> {
        if factory.first_slots == 0 {
            return Ok(None);
        }
        if factory.split().is_none() || storage.direct.is_some() || storage.targets.len() < 3 {
            return Err(UNSUPPORTED);
        }
        let release = state.release_khr.or(state.release_ext);
        let release = release.ok_or(UNSUPPORTED)?;
        let device = &factory.device;
        let mut reservations = Vec::with_capacity(factory.first_slots);
        for _ in 0..factory.first_slots {
            // SAFETY: storage retains all handles even on partial allocation.
            let objects = unsafe {
                storage.handles.semaphore(device).and_then(|acquired| {
                    let writable = storage.handles.fence(device)?;
                    storage.handles.fence(device).map(|drained| Reservation {
                        acquired,
                        writable,
                        drained,
                        ledger: Mutex::default(),
                    })
                })
            };
            // An image that no reservation holds would only lengthen the queue
            // of the display, so it is all of them or an ordinary swapchain.
            reservations.push(objects?);
        }
        Ok(Some(Arc::new(Self {
            handle,
            acquire: state.acquire,
            release,
            stopping: storage.stopping.clone(),
            draining: storage.draining.clone(),
            images: storage.targets.iter().map(|t| t.image).collect(),
            signals: storage.targets.iter().map(|t| t.copied).collect(),
            reservations,
            handed: AtomicU64::default(),
            missed: AtomicU64::default(),
        })))
    }

    pub(super) fn capacity(&self) -> usize {
        self.reservations.len()
    }

    pub(super) fn images(&self) -> &[vk::Image] {
        &self.images
    }

    fn ends(&self) -> bool {
        self.stopping.load(Ordering::Acquire)
            || self.draining.load(Ordering::Acquire)
            || output::ending()
    }

    /// Take the normal mixed-output locks in the same order as presentation.
    fn locked(&self, owner: &Factory, pool: &Pool, call: impl FnOnce() -> Status) -> Status {
        owner
            .private
            .schedule(|_| Ok(pool.swapchain().with(call)))
            .unwrap_or_else(|error| error)
    }

    fn output(&self, slot: usize, index: u32) -> Result<DirectOutput> {
        Ok(DirectOutput {
            index: index as usize,
            acquire: self.reservations[slot].acquired,
            signal: *self.signals.get(index as usize).ok_or(FAILED)?,
        })
    }

    /// The producer is the only claimant. It starts with the reservation that
    /// was filled the longest ago. The packet carries this exact slot, even if
    /// the generator changes or a subsequent source is skipped.
    pub(super) fn claim(
        &self,
        owner: &Factory,
        inputs: u64,
    ) -> Result<Option<(usize, DirectOutput)>> {
        if owner.health.lost() {
            return Err(Status::ERROR_DEVICE_LOST);
        }
        if self.ends() {
            return Ok(None);
        }
        let count = self.capacity();
        let oldest = (inputs % count as u64) as usize;
        for slot in (oldest..count).chain(0..oldest) {
            let reservation = &self.reservations[slot];
            let Ok(mut ledger) = reservation.ledger.try_lock() else {
                continue;
            };
            if let Some(index) = ledger.take(|| reservation.poll(owner))? {
                return self.output(slot, index).map(|d| Some((slot, d)));
            }
        }
        self.missed.fetch_add(1, Ordering::Relaxed);
        Ok(None)
    }

    /// The worker runs this before each present. A generated frame that is
    /// about to leave is replaced by an image for the next one, and the real
    /// frames never get these images. In FIFO, where every image in the queue
    /// waits for its own refresh, the queue is as long as without them.
    pub(super) fn fill(&self, owner: &Factory, pool: &Pool, look: &mut Look<'_>) -> Result<()> {
        for reservation in &self.reservations {
            let status = transfers::poll(
                || self.hold(owner, pool, reservation).unwrap_or_else(|e| e),
                || self.ends(),
                |time| {
                    look(&owner.device)?;
                    std::thread::sleep(time);
                    Ok(())
                },
            );
            match status {
                Status::SUCCESS => {}
                Status::TIMEOUT => break,
                error => return Err(error),
            }
        }
        Ok(())
    }

    /// Have an image in this reservation. One attempt, without a wait.
    fn hold(&self, owner: &Factory, pool: &Pool, r: &Reservation) -> Result<Status> {
        if owner.health.lost() {
            return Err(Status::ERROR_DEVICE_LOST);
        }
        // The claimant only tries this lock, and holds it for one fence query.
        let mut ledger = r.ledger.lock().map_err(|_| FAILED)?;
        if ledger.held.is_some() && !self.reap(owner, pool, r, &mut ledger)? {
            return Ok(Status::SUCCESS);
        }
        let device = &owner.device;
        if ledger.booked != 0 {
            // SAFETY: both handoff and reap require a positive observation
            // before clearing the booking. Failed acquires submit no signal.
            unsafe { device.reset_fences(&[r.writable])? };
        }
        let mut index = 0;
        // SAFETY: only this vacant reservation owns the acquire semaphore.
        // Prior handoff observed the GPU timeline, or cancellation observed
        // its drain fence.
        let status = self.locked(owner, pool, || unsafe {
            (self.acquire)(
                device.handle(),
                self.handle,
                0,
                r.acquired,
                r.writable,
                &mut index,
            )
        });
        if !matches!(status, Status::SUCCESS | Status::SUBOPTIMAL_KHR) {
            return Ok(status);
        }
        ledger.book(index);
        if index as usize >= self.signals.len() {
            return Err(FAILED);
        }
        if status == Status::SUBOPTIMAL_KHR {
            pool.report(status);
        }
        Ok(Status::SUCCESS)
    }

    /// Release the image of an abandoned acquire or a skipped output, once
    /// nothing uses it any more. The ledger covers the successful poll and
    /// release. A new drain resets its fence only immediately before its own
    /// submission.
    fn reap(
        &self,
        owner: &Factory,
        pool: &Pool,
        r: &Reservation,
        ledger: &mut Ledger,
    ) -> Result<bool> {
        let Some(booking) = ledger.held.as_mut() else {
            return Ok(true);
        };
        let d = &owner.device;
        if !booking.releasable(
            // SAFETY: this reservation owns the accepted drain and its fence.
            || unsafe { d.get_fence_status(r.drained) },
            || r.poll(owner),
        )? {
            return Ok(false);
        }
        self.locked(owner, pool, || self.release_image(d, booking.index))
            .result()?;
        ledger.held = None;
        ledger.released += 1;
        Ok(true)
    }

    /// Called immediately after the generator accepted the submission and
    /// before the producer can publish the corresponding packet.
    pub(super) fn submitted(&self, slot: usize) {
        let mut ledger = self.reservations[slot]
            .ledger
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let held = ledger
            .held
            .as_mut()
            .expect("direct generation owns an image");
        debug_assert!(held.phase == Phase::Acquired);
        debug_assert!(held.ready);
        held.phase = Phase::Submitted;
    }

    /// Only call while the matching swapchain and private locks are held,
    /// after acquisition and all writes have completed, and before re-use.
    fn release_image(&self, device: &ash::Device, index: u32) -> Status {
        if index as usize >= self.images.len() {
            return FAILED;
        }
        let info = vk::ReleaseSwapchainImagesInfoEXT::default()
            .swapchain(self.handle)
            .image_indices(slice::from_ref(&index));
        // SAFETY: this unpresented acquisition still belongs to the ledger.
        released(unsafe { (self.release)(device.handle(), &info) })
    }

    /// Consume an unpresented signal away from the compute output queue.
    /// No driver or ledger lock is held for a GPU wait.
    fn submit_drain(
        &self,
        owner: &Factory,
        reservation: &Reservation,
        signal: vk::Semaphore,
    ) -> Result<()> {
        let info = vk::SubmitInfo::default()
            .wait_semaphores(slice::from_ref(&signal))
            .wait_dst_stage_mask(&[vk::PipelineStageFlags::ALL_COMMANDS]);
        // SAFETY: the slot is fresh or its previous drain completed before
        // releasing the old image. A failed reset leaves the booking owned,
        // with no new wait in flight, so teardown can still consume it.
        unsafe { owner.device.reset_fences(&[reservation.drained])? };
        // SAFETY: the unique outstanding signal has no other consumer.
        // The private graphics queue serializes this command-free wait.
        // Storage owns the unsignalled dedicated fence until completion.
        retry_allocation(|| unsafe {
            owner.private.submit_acquire(
                owner.device.fp_v1_0().queue_submit,
                &info,
                reservation.drained,
            )
        })
        .result()
    }

    fn cancel(&self, owner: &Factory, slot: usize, expected: Phase) -> Result<()> {
        let reservation = self.reservations.get(slot).ok_or(FAILED)?;
        let mut ledger = reservation.ledger.lock().map_err(|_| FAILED)?;
        let held = ledger.held.as_mut().ok_or(FAILED)?;
        if held.phase != expected {
            return Err(FAILED);
        }
        let signal = held.unconsumed(reservation.acquired, &self.signals)?;
        match self.submit_drain(owner, reservation, signal) {
            Ok(()) => held.phase = Phase::Draining,
            Err(Status::ERROR_DEVICE_LOST) => return Err(Status::ERROR_DEVICE_LOST),
            Err(error) => {
                // The image stays booked, and closing submits the drain again.
                log!("framegen-vulkan: a screen image stays unused ({error:?})");
                return Ok(());
            }
        }
        if expected == Phase::Submitted {
            ledger.skipped += 1;
        } else {
            ledger.abandoned += 1;
        }
        Ok(())
    }

    /// The generator never accepted the acquire wait.
    pub(super) fn abandon(&self, owner: &Factory, slot: usize) -> Result<()> {
        self.cancel(owner, slot, Phase::Acquired)
    }

    /// Wait only during retirement. A failure leaves every object owned by
    /// the stopped swapchain, following the ordinary retirement policy.
    fn retire_image(
        &self,
        owner: &Factory,
        pool: &Pool,
        index: u32,
        pending: &[vk::Fence],
    ) -> Result<()> {
        let d = &owner.device;
        if !pending.is_empty() {
            // SAFETY: the worker joined. These are submitted fences of the
            // stopped swapchain. Wait for both operations under one timeout.
            unsafe { d.wait_for_fences(pending, true, TIMEOUT)? };
        }
        // No fallible work after a successful release. A failed reset must
        // never leave the old image recorded for a second release.
        self.locked(owner, pool, || self.release_image(d, index))
            .result()
    }
}

impl Direct {
    /// All calls to the lower presenter have an ordinal. Only actual copies
    /// advance the command and query ring.
    pub(super) fn first_count(&self) -> u64 {
        self.resources
            .first
            .as_ref()
            .map_or(0, |f| f.handed.load(Ordering::Relaxed))
    }

    /// Called for a shown first output only after the generator timeline
    /// reached the last output of its batch. That proves the acquisition wait
    /// completed. Presentation still waits for the image's own binary signal.
    pub(super) fn first_request(
        &mut self,
        handle: vk::SwapchainKHR,
        slot: usize,
    ) -> Result<Request> {
        let first = self.resources.first.as_ref().ok_or(FAILED)?;
        if first.handle != handle || self.outstanding.is_some() {
            return Err(FAILED);
        }
        let reservation = first.reservations.get(slot).ok_or(FAILED)?;
        let booking = reservation
            .ledger
            .lock()
            .map_err(|_| FAILED)?
            .held
            .ok_or(FAILED)?;
        if booking.phase != Phase::Submitted || !booking.ready {
            return Err(FAILED);
        }
        let index = booking.index;
        let target = self
            .resources
            .targets
            .get_mut(index as usize)
            .ok_or(FAILED)?;
        if target.pending {
            // SAFETY: only this worker resets presentation fences. The
            // generator waited for acquisition of this same image before
            // writing it and signalling target.copied, which orders reuse of
            // the binary after the previous presentation wait.
            unsafe {
                let d = &self.owner.device;
                d.wait_for_fences(&[target.presented], true, TIMEOUT)?;
                d.reset_fences(&[target.presented])?;
            }
            target.pending = false;
            self.completed += 1;
        }
        let mut ledger = reservation.ledger.lock().map_err(|_| FAILED)?;
        if ledger.held != Some(booking) {
            return Err(FAILED);
        }
        self.outstanding = Some((HANDED, index));
        self.unconsumed = false;
        ledger.held = None;
        ledger.handed += 1;
        first.handed.fetch_add(1, Ordering::Relaxed);
        Ok(Request {
            handle,
            index,
            copied: target.copied,
            fence: target.presented,
            interrupt: None,
            metadata: Default::default(),
        })
    }

    /// A timeout or replacement omitted the booked generated output. The
    /// fallback real can leave first. Later acquisitions poll the drain.
    pub(super) fn skip_first(&self, slot: usize) -> Result<()> {
        self.resources
            .first
            .as_ref()
            .ok_or(FAILED)?
            .cancel(&self.owner, slot, Phase::Submitted)
    }

    /// The worker has joined. Cancel unused spares once and poll all
    /// accepted drains without waiting on the resize path. Full retirement
    /// owns any remaining fences and images, including a rejected handoff.
    pub(super) fn retire_spares(&self) -> Result<()> {
        let Some(first) = self.resources.first.as_ref() else {
            return Ok(());
        };
        if self.owner.health.lost() {
            return Ok(());
        }
        for r in &first.reservations {
            let mut ledger = r.ledger.lock().map_err(|_| FAILED)?;
            if let Some(held) = ledger.held.as_mut().filter(|h| h.phase == Phase::Parked) {
                // The next swapchain uses the same queue. Do not make that
                // wait for an image that the display still has.
                if !r.poll(&self.owner)? {
                    continue;
                }
                first.submit_drain(&self.owner, r, r.acquired)?;
                held.phase = Phase::Draining;
            }
        }
        for r in &first.reservations {
            let mut ledger = r.ledger.lock().map_err(|_| FAILED)?;
            first.reap(&self.owner, &self.pool, r, &mut ledger)?;
        }
        Ok(())
    }

    /// Run after waiting on bridge, source and presentation fences, before
    /// releasing ordinary outstanding copy slots. A handed request can be
    /// outstanding at the same time as an unpublished producer booking.
    pub(super) fn drain_first(&mut self) -> Result<()> {
        let Some(first) = self.resources.first.as_ref() else {
            return Ok(());
        };
        let mut ledger = Ledger::default();
        for reservation in &first.reservations {
            let booking = reservation.ledger.lock().map_err(|_| FAILED)?.held;
            if let Some(held) = booking {
                if held.phase != Phase::Draining {
                    let d = &self.owner.device;
                    // SAFETY: the worker joined. The fence is live and belongs
                    // to the acquisition in this reservation.
                    unsafe { d.wait_for_fences(&[reservation.writable], true, TIMEOUT)? };
                    let signal = held.unconsumed(reservation.acquired, &first.signals)?;
                    first.submit_drain(&self.owner, reservation, signal)?;
                }
                first.retire_image(
                    &self.owner,
                    &self.pool,
                    held.index,
                    &[reservation.drained, reservation.writable],
                )?;
            }
            let mut record = reservation.ledger.lock().map_err(|_| FAILED)?;
            if record.held.take().is_some() {
                record.released += 1;
            }
            if record.booked != record.handed + record.released || record.taken > record.booked {
                return Err(FAILED);
            }
            ledger.booked += record.booked;
            ledger.taken += record.taken;
            ledger.handed += record.handed;
            ledger.skipped += record.skipped;
            ledger.abandoned += record.abandoned;
            ledger.released += record.released;
        }
        if let Some((HANDED, index)) = self.outstanding {
            let target = self.resources.targets.get(index as usize).ok_or(FAILED)?;
            // A rejected present may already have consumed this signal in
            // drain_rejected. wait_submitted checked its fence in that case.
            let rejected = self.drain_fence == Some(target.presented);
            // The reservations above are idle now. A handed request
            // belongs to its image binary, independent of the acquire slot.
            let idle = first.reservations.first().ok_or(FAILED)?;
            if !rejected {
                first.submit_drain(&self.owner, idle, target.copied)?;
            }
            // A handed image has no acquire fence in this idle reservation.
            let pending = if rejected {
                &[][..]
            } else {
                slice::from_ref(&idle.drained)
            };
            first.retire_image(&self.owner, &self.pool, index, pending)?;
            self.outstanding = None;
        }
        let handed = first.handed.load(Ordering::Relaxed);
        log!(
            "framegen-vulkan: first image booked={} taken={} handed={handed} missed={} skipped={} abandoned={} released={}",
            ledger.booked,
            ledger.taken,
            first.missed.load(Ordering::Relaxed),
            ledger.skipped,
            ledger.abandoned,
            ledger.released
        );
        if ledger.handed != handed || ledger.booked != handed + ledger.released {
            return Err(FAILED);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ash::vk::Handle;

    #[test]
    fn an_image_of_a_lost_surface_counts_as_given_back() {
        assert_eq!(released(Status::ERROR_SURFACE_LOST_KHR), Status::SUCCESS);
        for status in [Status::SUCCESS, Status::ERROR_DEVICE_LOST] {
            assert_eq!(released(status), status);
        }
    }

    #[test]
    fn only_a_parked_reservation_can_be_taken_once() {
        let mut ledger = Ledger::default();
        assert_eq!(ledger.take(|| unreachable!()), Ok(None));
        for phase in [Phase::Submitted, Phase::Draining, Phase::Acquired] {
            ledger.held = Some(Booking {
                phase,
                index: 2,
                ready: false,
            });
            assert_eq!(ledger.take(|| unreachable!()), Ok(None));
            assert!(ledger.held.is_some_and(|x| x.phase == phase));
        }
        ledger.held = None;
        ledger.book(5);
        assert_eq!(ledger.take(|| Ok(true)), Ok(Some(5)));
        assert_eq!(ledger.take(|| unreachable!()), Ok(None));
        assert!(ledger.held.is_some_and(|x| x.phase == Phase::Acquired));
        assert_eq!((ledger.booked, ledger.taken), (1, 1));
    }

    #[test]
    fn a_reused_index_needs_new_evidence() {
        let mut l = Ledger::default();
        for _ in 0..2 {
            l.book(3);
            assert_eq!(l.take(|| Ok(false)), Ok(None));
            assert_eq!(l.take(|| Ok(false)), Ok(None));
            assert_eq!(l.take(|| Ok(true)), Ok(Some(3)));
            assert!(l.held.take().unwrap().ready);
        }
        assert_eq!((l.booked, l.taken), (2, 2));
    }

    #[test]
    fn a_failed_poll_leaves_the_acquire_signal_owned() {
        let mut l = Ledger::default();
        let error = Status::ERROR_DEVICE_LOST;
        l.book(4);
        assert_eq!(l.take(|| Err(error)), Err(error));
        let b = l.held.unwrap();
        let acquire = vk::Semaphore::from_raw(1);
        assert_eq!(b.unconsumed(acquire, &[]), Ok(acquire));
        assert!(b.phase == Phase::Parked && !b.ready);
        assert_eq!((l.booked, l.taken), (1, 0));
    }

    #[test]
    fn a_drained_binary_does_not_prove_the_acquire_fence_finished() {
        let mut l = Ledger::default();
        l.book(1);
        assert_eq!(l.take(|| Ok(false)), Ok(None));
        let b = l.held.as_mut().unwrap();
        assert_eq!(
            b.releasable(|| unreachable!(), || unreachable!()),
            Ok(false)
        );
        b.phase = Phase::Draining;
        assert_eq!(b.releasable(|| Ok(false), || unreachable!()), Ok(false));
        assert_eq!(b.releasable(|| Ok(true), || Ok(false)), Ok(false));
        assert_eq!(b.releasable(|| Ok(true), || Err(FAILED)), Err(FAILED));
        assert_eq!(b.releasable(|| Ok(true), || Ok(true)), Ok(true));
        assert_eq!(b.releasable(|| Ok(true), || unreachable!()), Ok(true));
    }

    #[test]
    fn cancellation_consumes_exactly_one_signal_for_the_current_phase() {
        let acquired = vk::Semaphore::from_raw(1);
        let copied = [vk::Semaphore::from_raw(2), vk::Semaphore::from_raw(3)];
        let mut booking = Booking {
            index: 1,
            phase: Phase::Acquired,
            ready: true,
        };
        assert_eq!(booking.unconsumed(acquired, &copied), Ok(acquired));
        booking.phase = Phase::Parked;
        assert_eq!(booking.unconsumed(acquired, &copied), Ok(acquired));
        booking.phase = Phase::Submitted;
        assert_eq!(booking.unconsumed(acquired, &copied), Ok(copied[1]));
        booking.phase = Phase::Draining;
        assert_eq!(booking.unconsumed(acquired, &copied), Err(FAILED));
    }
}
