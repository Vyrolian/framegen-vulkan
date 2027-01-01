// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! Screen images that are written on the application's queue: generated frames
//! are drawn into them, and real ones copied if the profile asks for it. The
//! worker always holds some, and each source carries its reservations through
//! submission, presentation or cancellation. The caller only takes one that is
//! ready, and never waits for it, for an image or for a WSI host lock.
use super::{
    gpu, output, transfers, vk, Arc, AtomicBool, Direct, Factory, Look, Ordering, Origin,
    Outstanding, Pool, ReleaseImages, Request, Result, State, Status, Storage, FAILED, TIMEOUT,
    UNSUPPORTED,
};
use crate::{
    backend::DirectOutput,
    copy,
    layer::surface::Steps,
    transport::{retry_allocation, with_waits},
};
use ash::vk::Handle as _;
use std::{
    slice,
    sync::{atomic::AtomicU64, Mutex, PoisonError},
};

/// Images that the worker waits for. More are only taken when they are free.
const NEEDED: usize = 3;

type Point = (vk::Semaphore, u64);

/// What the images that are held ahead are for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::layer::swapchain) struct Uses {
    /// The first generated frame of a batch is drawn into one.
    pub draws: bool,
    /// The real frame is copied into one on the application's queue.
    pub places: bool,
}

impl Uses {
    pub(super) fn count(self) -> u32 {
        u32::from(self.draws) + u32::from(self.places)
    }
}

/// A target time rules out using an image held ahead. Asking for a report
/// alone leaves both direct drawing and real-frame placement available.
pub(super) fn held_for<'a>(
    images: Option<&'a First>,
    metadata: &output::id::Metadata,
) -> Option<&'a First> {
    images.filter(|_| !metadata.targeted())
}

/// An image that the presenting thread has taken. It is written or abandoned.
#[must_use = "a claimed image is written or abandoned"]
pub(super) struct Claim {
    slot: usize,
    pub output: DirectOutput,
}

/// An image whose write was accepted. The worker shows or skips it, once.
/// After an error `drain_first` finds it in the ledger.
#[must_use = "a written image is shown or skipped"]
pub(super) struct Written {
    slot: usize,
    pub by: Writer,
}

#[derive(Clone, Copy)]
pub(super) enum Writer {
    /// Drew a generated frame. With a trace, the times when it asked for an
    /// image, had it, and had submitted.
    Generator([u64; 3]),
    /// Copied the real frame on the application's queue.
    Copy,
}

/// The outputs of one batch that are already in their screen images. The
/// worker copies all others.
#[derive(Default)]
pub(super) struct Screens {
    /// The first generated output.
    pub generated: Option<Written>,
    pub real: Option<Written>,
}

impl Screens {
    /// The image of this output, if it has one. What is left over after the
    /// last output was not shown.
    pub fn take(&mut self, output: usize, generated: usize) -> Option<Written> {
        match output {
            _ if output == generated => self.real.take(),
            0 => self.generated.take(),
            _ => None,
        }
    }
}

/// A lower swapchain with such images.
#[derive(Clone, Copy, Debug)]
pub(in crate::layer::swapchain) struct Ahead {
    pub count: u32,
    /// Images above the automatic request, eligible for a smaller retry.
    pub extra: u32,
    pub usage: vk::ImageUsageFlags,
    pub slots: usize,
    pub uses: Uses,
    pub packed: bool,
}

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
    real: Option<Real>,
}

/// Copies a real frame into the image of its reservation.
struct Real {
    command: vk::CommandBuffer,
    /// A timeline for this reservation alone. An application can present on
    /// several queues, whose copies do not finish in the order of a common one.
    written: vk::Semaphore,
    /// The value that the last accepted copy signals.
    value: AtomicU64,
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
    release: ReleaseImages,
    stopping: Arc<AtomicBool>,
    draining: Arc<AtomicBool>,
    images: Vec<vk::Image>,
    signals: Vec<vk::Semaphore>,
    reservations: Vec<Reservation>,
    /// The first slots belong exclusively to generated frames.
    generated: usize,
    /// Times the copies of real frames.
    gpu: Option<gpu::Placed>,
    /// Generated claims so far. Real placements rotate separately.
    claims: AtomicU64,
    /// Real frames copied on the application's queue.
    placed: AtomicU64,
    handed: AtomicU64,
    /// Frames that found no image, and are copied by the worker.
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
        let release = factory.release_fn(state).ok_or(UNSUPPORTED)?;
        Self::open(
            factory,
            (factory.acquire_fn(state), release),
            handle,
            storage,
        )
        .map(Some)
    }

    pub(super) fn open(
        factory: &Factory,
        (acquire, release): (vk::PFN_vkAcquireNextImageKHR, ReleaseImages),
        handle: vk::SwapchainKHR,
        storage: &mut Storage,
    ) -> Result<Arc<Self>> {
        let device = &factory.device;
        let slots = factory.first_slots;
        let generated = factory.generated_slots();
        let (mut commands, mut gpu) = (Vec::new(), None);
        if factory.uses.places && slots > generated {
            // SAFETY: a live device. The storage keeps the pools.
            unsafe {
                let pool = storage.handles.commands(
                    device,
                    &vk::CommandPoolCreateInfo::default()
                        .queue_family_index(factory.families.source())
                        .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER),
                )?;
                commands = device.allocate_command_buffers(
                    &vk::CommandBufferAllocateInfo::default()
                        .command_pool(pool)
                        .command_buffer_count((slots - generated) as u32),
                )?;
                for command in &commands {
                    (factory.set_data)(device.handle(), command.as_raw() as *mut _).result()?;
                }
                gpu = factory
                    .clock
                    .as_ref()
                    .and_then(|clock| gpu::Placed::new(&mut storage.handles, device, clock, slots));
            }
        }
        let mut commands = commands.into_iter();
        let mut reservations = Vec::with_capacity(slots);
        for slot in 0..slots {
            // SAFETY: storage retains all handles even on partial allocation.
            let objects = unsafe {
                storage.handles.semaphore(device).and_then(|acquired| {
                    let writable = storage.handles.fence(device)?;
                    let drained = storage.handles.fence(device)?;
                    let real = if slot < generated {
                        None
                    } else {
                        Some(Real {
                            command: commands.next().ok_or(FAILED)?,
                            written: storage.handles.timeline(device)?,
                            value: AtomicU64::default(),
                        })
                    };
                    Ok(Reservation {
                        acquired,
                        writable,
                        drained,
                        ledger: Mutex::default(),
                        real,
                    })
                })
            };
            // An image that no reservation holds would only lengthen the queue
            // of the display, so it is all of them or an ordinary swapchain.
            reservations.push(objects?);
        }
        Ok(Arc::new(Self {
            handle,
            acquire,
            release,
            stopping: storage.stopping.clone(),
            draining: storage.draining.clone(),
            images: storage.targets.iter().map(|t| t.image).collect(),
            signals: storage.targets.iter().map(|t| t.copied).collect(),
            reservations,
            generated,
            gpu,
            claims: AtomicU64::default(),
            placed: AtomicU64::default(),
            handed: AtomicU64::default(),
            missed: AtomicU64::default(),
        }))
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
        self.locked_timed(owner, pool, &Steps::default(), call)
    }

    fn locked_timed(
        &self,
        owner: &Factory,
        pool: &Pool,
        steps: &Steps,
        call: impl FnOnce() -> Status,
    ) -> Status {
        owner
            .private
            .schedule(|_| {
                steps.done("reserve_queue_lock");
                Ok(pool.swapchain().with(|| {
                    steps.done("reserve_swapchain_lock");
                    let result = call();
                    steps.done("driver_acquire");
                    result
                }))
            })
            .unwrap_or_else(|error| error)
    }

    fn claimed(&self, slot: usize, index: u32) -> Result<Claim> {
        let output = DirectOutput {
            index: index as usize,
            acquire: self.reservations[slot].acquired,
            signal: *self.signals.get(index as usize).ok_or(FAILED)?,
        };
        Ok(Claim { slot, output })
    }

    /// The producer is the only claimant. It starts with the reservation that
    /// was filled the longest ago. The packet carries this exact slot, even if
    /// the generator changes or a subsequent source is skipped.
    pub(super) fn claim(&self, owner: &Factory) -> Result<Option<Claim>> {
        let claim = self.claim_from(owner, 0..self.generated, &self.claims)?;
        if claim.is_some() {
            self.claims.fetch_add(1, Ordering::Relaxed);
        }
        Ok(claim)
    }

    fn claim_from(
        &self,
        owner: &Factory,
        slots: std::ops::Range<usize>,
        cursor: &AtomicU64,
    ) -> Result<Option<Claim>> {
        if owner.health.lost() {
            return Err(Status::ERROR_DEVICE_LOST);
        }
        if self.ends() || slots.is_empty() {
            return Ok(None);
        }
        for slot in claim_order(slots, cursor.load(Ordering::Relaxed)) {
            let reservation = &self.reservations[slot];
            let Ok(mut ledger) = reservation.ledger.try_lock() else {
                continue;
            };
            if let Some(index) = ledger.take(|| reservation.poll(owner))? {
                return self.claimed(slot, index).map(Some);
            }
        }
        self.missed.fetch_add(1, Ordering::Relaxed);
        Ok(None)
    }

    /// Copy a real frame on the application's queue, right behind its
    /// generation. `after` tells when that has read the source. Returns the
    /// image, and the point at which this copy has read it too. None leaves
    /// the copy to the worker.
    pub(super) fn place(
        &self,
        owner: &Factory,
        queue: vk::Queue,
        source: (vk::Image, vk::Extent2D),
        after: Point,
    ) -> Result<Option<(Written, Point)>> {
        let Some(claim) = self.claim_from(owner, self.generated..self.capacity(), &self.placed)?
        else {
            return Ok(None);
        };
        let Claim { slot, output } = claim;
        let real = self.reservations[slot].real.as_ref().ok_or(FAILED)?;
        let point = (real.written, real.value.load(Ordering::Relaxed) + 1);
        // SAFETY: the reservation was vacant before this claim, so its last
        // copy has finished.
        let result = unsafe { self.record_real(owner, slot, real.command, source, output.index) }
            .and_then(|()| Self::submit_real(owner, queue, real.command, &output, after, point));
        match result {
            Ok(()) => {}
            Err(Status::ERROR_DEVICE_LOST) => return Err(Status::ERROR_DEVICE_LOST),
            Err(error) => {
                log!("framegen-vulkan: a real frame is copied by the worker ({error:?})");
                self.abandon(owner, claim)?;
                return Ok(None);
            }
        }
        real.value.store(point.1, Ordering::Relaxed);
        self.placed.fetch_add(1, Ordering::Relaxed);
        Ok(Some((self.written(claim, Writer::Copy), point)))
    }

    /// # Safety
    /// The command buffer is not in use.
    unsafe fn record_real(
        &self,
        owner: &Factory,
        slot: usize,
        command: vk::CommandBuffer,
        (source, extent): (vk::Image, vk::Extent2D),
        target: usize,
    ) -> Result<()> {
        let d = &owner.device;
        // SAFETY: both images have this extent and the same format. The source
        // stays until the job that waits for this copy releases it.
        unsafe {
            d.begin_command_buffer(
                command,
                &vk::CommandBufferBeginInfo::default()
                    .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
            )?;
            if let Some(gpu) = &self.gpu {
                gpu.begin(d, command, slot);
            }
            copy::transfer(
                d,
                command,
                source,
                self.images[target],
                extent,
                copy::Destination::Present,
                copy::Method::Image,
            );
            if let Some(gpu) = &self.gpu {
                gpu.end(d, command, slot);
            }
            d.end_command_buffer(command)
        }
    }

    fn submit_real(
        owner: &Factory,
        queue: vk::Queue,
        command: vk::CommandBuffer,
        output: &DirectOutput,
        after: Point,
        written: Point,
    ) -> Result<()> {
        let waits = [output.acquire, after.0];
        let signals = [output.signal, written.0];
        // Binary semaphores ignore their values.
        let (reached, reaches) = ([0, after.1], [0, written.1]);
        let mut timeline = vk::TimelineSemaphoreSubmitInfo::default()
            .wait_semaphore_values(&reached)
            .signal_semaphore_values(&reaches);
        let info = vk::SubmitInfo::default()
            .push_next(&mut timeline)
            .wait_semaphores(&waits)
            .wait_dst_stage_mask(&[vk::PipelineStageFlags::ALL_COMMANDS; 2])
            .command_buffers(slice::from_ref(&command))
            .signal_semaphores(&signals);
        let submit = owner.device.fp_v1_0().queue_submit;
        // SAFETY: the caller holds access to its queue during the present.
        retry_allocation(|| unsafe { submit(queue, 1, &info, vk::Fence::null()) }).result()
    }

    /// The copy into this reservation has finished.
    fn await_real(&self, owner: &Factory, slot: usize) -> Result<()> {
        let reservation = self.reservations.get(slot).ok_or(FAILED)?;
        let real = reservation.real.as_ref().ok_or(FAILED)?;
        let (semaphores, values) = ([real.written], [real.value.load(Ordering::Relaxed)]);
        let info = vk::SemaphoreWaitInfo::default()
            .semaphores(&semaphores)
            .values(&values);
        // SAFETY: the copy was accepted and signals this value.
        unsafe { owner.device.wait_semaphores(&info, TIMEOUT) }.inspect_err(|error| {
            log!("framegen-vulkan: real placement failed step=timeline slot={slot} value={} result={error:?}", values[0]);
        })
    }

    /// The worker runs this before each present. A frame that is about to
    /// leave is replaced by an image for a later one, and the worker's own
    /// copies never get these images. In FIFO, where every image in the queue
    /// waits for its own refresh, the queue is as long as without them.
    pub(super) fn fill(
        &self,
        owner: &Factory,
        pool: &Pool,
        steps: &Steps,
        look: &mut Look<'_>,
    ) -> Result<()> {
        let status = transfers::poll(
            || self.hold_free(owner, pool, steps).unwrap_or_else(|e| e),
            || self.ends(),
            |time| {
                look(&owner.device)?;
                std::thread::sleep(time);
                steps.done("refill_retry");
                Ok(())
            },
        );
        match status {
            Status::SUCCESS | Status::TIMEOUT => Ok(()),
            error => Err(error),
        }
    }

    /// Take every image that is free now, without a wait. It is enough if
    /// NEEDED reservations hold one, whichever they are.
    fn hold_free(&self, owner: &Factory, pool: &Pool, steps: &Steps) -> Result<Status> {
        let (mut held, mut free) = (0, true);
        for r in &self.reservations {
            if !free && r.ledger.lock().map_err(|_| FAILED)?.held.is_none() {
                continue;
            }
            match self.hold(owner, pool, r, steps)? {
                Status::SUCCESS => held += 1,
                Status::NOT_READY | Status::TIMEOUT => free = false,
                error => return Err(error),
            }
        }
        Ok(if held >= NEEDED.min(self.capacity()) {
            Status::SUCCESS
        } else {
            Status::NOT_READY
        })
    }

    /// Have an image in this reservation. One attempt, without a wait.
    fn hold(&self, owner: &Factory, pool: &Pool, r: &Reservation, steps: &Steps) -> Result<Status> {
        if owner.health.lost() {
            return Err(Status::ERROR_DEVICE_LOST);
        }
        // The claimant only tries this lock, and holds it for one fence query.
        let mut ledger = r.ledger.lock().map_err(|_| FAILED)?;
        steps.done("reserve_ledger");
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
        steps.done("reserve_reset");
        // SAFETY: only this vacant reservation owns the acquire semaphore.
        // Prior handoff observed the GPU timeline, or cancellation observed
        // its drain fence.
        let status = self.locked_timed(owner, pool, steps, || unsafe {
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

    /// Called immediately after the submission was accepted and before the
    /// producer can publish the corresponding packet.
    pub(super) fn written(&self, claim: Claim, by: Writer) -> Written {
        let slot = claim.slot;
        let mut ledger = self.reservations[slot]
            .ledger
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let held = ledger.held.as_mut().expect("a claim holds an image");
        debug_assert!(held.phase == Phase::Acquired);
        debug_assert!(held.ready);
        held.phase = Phase::Submitted;
        Written { slot, by }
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
        // A placed copy signals the binary and the booking's private timeline
        // in one submit. Neither signal orders the other. Even if releasing
        // the source failed, the drain fence must cover both before reuse.
        // For a later writer the last placement value is already complete.
        let placed = reservation.real.as_ref().and_then(|real| {
            let value = real.value.load(Ordering::Relaxed);
            (signal != reservation.acquired && value != 0).then_some((real.written, value))
        });
        // SAFETY: the slot is fresh or its previous drain completed before
        // releasing the old image. A failed reset leaves the booking owned,
        // with no new wait in flight, so teardown can still consume it.
        unsafe { owner.device.reset_fences(&[reservation.drained])? };
        with_waits(&[signal], [placed, None], |info, values| {
            let mut timeline =
                vk::TimelineSemaphoreSubmitInfo::default().wait_semaphore_values(values);
            let info = if placed.is_some() {
                info.push_next(&mut timeline)
            } else {
                info
            };
            // SAFETY: only this drain consumes the binary. The placement
            // point, if any, belongs to an accepted copy in this reservation.
            retry_allocation(|| unsafe {
                owner.private.submit_acquire(
                    owner.device.fp_v1_0().queue_submit,
                    &info,
                    reservation.drained,
                )
            })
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

    /// No submission accepted the acquire wait.
    pub(super) fn abandon(&self, owner: &Factory, claim: Claim) -> Result<()> {
        self.cancel(owner, claim.slot, Phase::Acquired)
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

    /// Present an image that was written on the application's queue. Its
    /// write has to finish before the reservation can be used again: the
    /// worker has observed the generated image's timeline value, and waits
    /// here for a real copy. That proves that the acquisition wait completed.
    /// Presentation still waits for the image's own binary signal.
    pub(super) fn written_request(
        &mut self,
        handle: vk::SwapchainKHR,
        image: Written,
        steps: &Steps,
    ) -> Result<Request> {
        let first = self.resources.first.clone().ok_or(FAILED)?;
        let slot = image.slot;
        if let Writer::Copy = image.by {
            first.await_real(&self.owner, slot)?;
        }
        let request = self.hand_over(&first, handle, slot, steps)?;
        if let (Writer::Copy, Some(gpu), Some(trace)) = (image.by, &first.gpu, &self.trace) {
            let ordinal = self.copies + self.first_count();
            // SAFETY: the copy has finished, and only the next claim of this
            // reservation records another one.
            unsafe { gpu.report(&self.owner.device, slot, ordinal, trace) };
        }
        Ok(request)
    }

    /// Move the image of a reservation to the worker's next present.
    fn hand_over(
        &mut self,
        first: &First,
        handle: vk::SwapchainKHR,
        slot: usize,
        steps: &Steps,
    ) -> Result<Request> {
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
        steps.done("handoff_ledger");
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
                d.wait_for_fences(&[target.presented], true, TIMEOUT).inspect_err(|error| {
                    log!("framegen-vulkan: image handoff failed step=present-wait slot={slot} image={index} result={error:?}");
                })?;
                steps.done("handoff_fence");
                d.reset_fences(&[target.presented]).inspect_err(|error| {
                    log!("framegen-vulkan: image handoff failed step=present-reset slot={slot} image={index} result={error:?}");
                })?;
            }
            steps.done("handoff_reset");
            target.pending = false;
            self.completed += 1;
        }
        let mut ledger = reservation.ledger.lock().map_err(|_| FAILED)?;
        if ledger.held != Some(booking) {
            return Err(FAILED);
        }
        self.outstanding = Some(Outstanding {
            index,
            origin: Origin::Booking,
        });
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

    /// A timeout or replacement omitted the booked output. The
    /// fallback real can leave first. Later acquisitions poll the drain.
    pub(super) fn skip(&self, image: Written) -> Result<()> {
        let first = self.resources.first.as_ref().ok_or(FAILED)?;
        first.cancel(&self.owner, image.slot, Phase::Submitted)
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
        if let Some(Outstanding {
            index,
            origin: Origin::Booking,
        }) = self.outstanding
        {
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
            "framegen-vulkan: first image booked={} taken={} placed={} handed={handed} missed={} skipped={} abandoned={} released={}",
            ledger.booked,
            ledger.taken,
            first.placed.load(Ordering::Relaxed),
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

fn claim_order(slots: std::ops::Range<usize>, cursor: u64) -> impl Iterator<Item = usize> {
    let oldest = slots.start + (cursor % slots.len().max(1) as u64) as usize;
    (oldest..slots.end).chain(slots.start..oldest)
}

#[cfg(test)]
mod tests {
    #[test]
    fn real_claims_never_wrap_into_generated_reservations() {
        for cursor in 0..12 {
            let generated = super::claim_order(0..3, cursor).collect::<Vec<_>>();
            let real = super::claim_order(3..5, cursor).collect::<Vec<_>>();
            assert_eq!(generated.len(), 3);
            assert!(generated.iter().all(|&slot| slot < 3));
            assert_eq!(real, if cursor % 2 == 0 { [3, 4] } else { [4, 3] });
            assert_eq!(super::claim_order(3..3, cursor).next(), None);
        }
    }

    use super::*;

    #[test]
    fn an_image_of_a_lost_surface_counts_as_given_back() {
        assert_eq!(released(Status::ERROR_SURFACE_LOST_KHR), Status::SUCCESS);
        for status in [Status::SUCCESS, Status::ERROR_DEVICE_LOST] {
            assert_eq!(released(status), status);
        }
    }

    #[test]
    fn each_written_image_belongs_to_one_output_or_is_left_over() {
        let written = |slot, by| Some(Written { slot, by });
        for generated in 0..=2 {
            let mut screens = Screens {
                generated: written(4, Writer::Generator([0; 3])),
                real: written(5, Writer::Copy),
            };
            let taken = [0, 1, 2].map(|i| screens.take(i, generated).map(|w| w.slot));
            let mut expected = [None; 3];
            expected[0] = Some(4);
            expected[generated] = Some(5);
            assert_eq!(taken, expected);
            // Without generated outputs the image drawn for one is skipped.
            assert_eq!(screens.generated.is_some(), generated == 0);
            assert!(screens.real.is_none());
        }
        assert!(Screens::default().take(0, 1).is_none());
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
