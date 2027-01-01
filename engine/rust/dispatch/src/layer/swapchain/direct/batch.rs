// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! One worker owns lower output. The mixed producer can keep three submitted
//! batches in flight. The serial probes hand over the whole group.
use super::super::ids::Delivery;
use super::{
    aim::Due,
    first::{Screens, Writer, Written},
    generation::{Exchange, Handed},
    output::{id::Metadata, Mailbox, TIMING_QUEUE_FULL},
    slots::{Last, Slots, MAX},
    timing::{wait_until, Clock, INTERVAL},
    Direct, Interrupt, Job, Request, Result, State, FAILED, UNSUPPORTED,
};
use crate::{
    images::Held,
    layer::{
        dmabuf,
        surface::{Skip, Steps, Trace},
    },
    present, release,
};
use ash::vk::{self, Result as Status};
use fgvk_policy::{
    lateness::Lateness,
    resample::{Batch, Display, Tail},
    steady::Steady,
};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

// The application array is already live for the entire submission. Only
// the matching stage masks need storage, including one for an empty-list
// bridge. Allocate any spill before the first submission of the source.
fn with_stages<T>(
    count: usize,
    stage: impl FnOnce(&[vk::PipelineStageFlags]) -> Result<T>,
) -> Result<T> {
    const ALL: vk::PipelineStageFlags = vk::PipelineStageFlags::ALL_COMMANDS;
    const INLINE: [vk::PipelineStageFlags; 3] = [ALL; 3];
    let count = count.max(1);
    if let Some(masks) = INLINE.get(..count) {
        return stage(masks);
    }
    let mut masks = Vec::new();
    masks
        .try_reserve_exact(count)
        .map_err(|_| Status::ERROR_OUT_OF_HOST_MEMORY)?;
    masks.resize(count, ALL);
    stage(&masks)
}

struct Group {
    direct: Direct,
    acquire: vk::PFN_vkAcquireNextImageKHR,
    present: vk::PFN_vkQueuePresentKHR,
    handle: vk::SwapchainKHR,
    jobs: [Option<Job>; MAX],
    /// A real image that is copied, but not back with the application.
    source: Option<Held>,
    len: usize,
    clock: Clock,
    previous: Option<Last>,
    deadline: Option<Instant>,
    delayed: bool,
    operation: &'static str,
    mode: vk::PresentModeKHR,
    metadata: Metadata,
    submitted_modes: u64,
    submitted_ids: u64,
    /// Only the shared worker returns presents before their IDs settle.
    ids: Option<Arc<Delivery>>,
    /// Output times at a target rate.
    display: Display,
    /// The usual gap between frames, for a fixed multiplier.
    steady: Steady,
    /// How long the presents of outputs take in the driver.
    calls: Lateness,
    watched: pipeline::Watched,
}

/// What one source shows.
struct Show {
    generated: usize,
    /// Remaining generation to check after the first present.
    tail: Option<Instant>,
    /// The real frame follows the generated ones.
    real: bool,
    resampled: Option<Batch>,
    /// None paces by the clock.
    slots: Option<Slots>,
}

impl Show {
    fn outputs(&self, sources: usize) -> usize {
        self.generated + if self.real { sources } else { 0 }
    }

    /// A placed real releases the source on the private lane. Its preceding
    /// worker copy must cover the read on the copy lane, including when a
    /// later image may still time out. A successful last copy signals again.
    fn releases_copy(&self, index: usize, outputs: usize, placed: bool) -> bool {
        let copies = outputs - usize::from(self.real && placed);
        // This is called only for worker copies. Even the first can be the
        // last read if the real is placed and the second sample times out.
        index + 1 == copies || (placed && self.tail.is_some())
    }

    /// Keep the original output indices for the real frame and its source
    /// job. Only the number of generated images actually shown changes.
    fn advance(&mut self, next: usize, progress: pipeline::Progress) -> usize {
        match progress {
            pipeline::Progress::Next => return 0,
            pipeline::Progress::Complete => self.tail = None,
            pipeline::Progress::Timeout => {
                self.tail = None;
                let skipped = self.generated - next;
                self.generated = next;
                return skipped;
            }
        }
        0
    }
}

impl Group {
    fn stage(&mut self, call: present::Managed<'_>, entered: u64) -> Result<()> {
        let d = &mut self.direct;
        if !d.owner.queues.contains(&call.queue) || (!d.owner.independent && call.waits.len() != 1)
        {
            return Err(UNSUPPORTED);
        }
        self.operation = "stage";
        self.metadata = d.metadata(&call)?;
        let marker = match &d.resources.generator {
            Some(Exchange::Live(live)) => live.take_marker(),
            _ => 0,
        };
        if let Some(trace) = &mut d.trace {
            let frame = match &d.resources.generator {
                Some(Exchange::Live(live)) => {
                    let mode = self.metadata.mode().unwrap_or(self.mode);
                    live.frame(call.swapchain, mode, entered, marker)
                }
                _ => Default::default(),
            };
            trace.source_at(Trace::arrival_time(), frame);
        }
        // The virtual presentation owns the source until release. The caller
        // may destroy its waits once this submission has consumed them.
        let fence = self.metadata.take_fence();
        let job = with_stages(call.waits.len(), |masks| {
            let (job, bridge) = d.take_source(&call)?;
            let waits = if bridge.is_some() {
                bridge.as_slice()
            } else {
                call.waits
            };
            let submit = vk::SubmitInfo::default()
                .wait_semaphores(waits)
                .wait_dst_stage_mask(masks);
            // SAFETY: private source and output copies follow these waits on graphics.
            let status = crate::transport::retry_allocation(|| unsafe {
                d.owner
                    .private
                    .submit(d.owner.device.fp_v1_0().queue_submit, &submit, fence)
            });
            if status != Status::SUCCESS {
                return Err(d.stop(status));
            }
            Ok(job)
        })?;
        call.hand_off();
        self.jobs[self.len] = Some(job);
        self.len += 1;
        Ok(())
    }

    /// Returns the number of generated outputs presented. `written` has those
    /// that are already in their screen images.
    fn deliver(&mut self, frame: Option<&pipeline::Plan>, mut written: Screens) -> Result<usize> {
        self.inject_delay();
        self.operation = "generation";
        let mut show = match frame {
            Some(plan) => self.prepare(plan)?,
            None => self.generate()?,
        };
        let generated = show.generated;
        let outputs = show.outputs(self.len);
        if !show.real {
            // Generation read its own copy of the source, which has no output
            // of its own.
            self.release_source()?;
            if outputs == 0 {
                self.settle(self.metadata.id(), false);
            }
        }
        let mut targets = show
            .slots
            .is_none()
            .then(|| self.clock.targets(self.spacing(outputs), outputs));
        let asked = self.metadata.timing();
        let due = match (&mut self.direct.aim, &mut show.slots, frame) {
            (Some(aim), Some(slots), Some(plan)) if outputs > 0 => {
                aim.plan(slots, plan.pace(&self.steady), outputs, asked)
            }
            _ => None,
        };
        // An output with a display time does not leave at its slot. Every other
        // one leaves right at it, but not every present takes as long.
        if let (Some(slots), None) = (&mut show.slots, &due) {
            slots.adjust_center(generated, self.calls.difference(), self.steady.rules());
        }
        let placed = written.real.is_some();
        let mut tail = Tail::default();
        for index in 0..outputs {
            if index >= show.generated && index < generated {
                continue;
            }
            let steps = Steps::begin(self.direct.trace.as_ref());
            let slot = match &mut show.slots {
                Some(slots) => Some(self.next_slot(slots, index)?),
                None => None,
            };
            steps.done("recycle");
            let (mut request, suboptimal) = match written.take(index, generated) {
                Some(image) => (self.written_output(image, &steps)?, false),
                None => self.copy_output(
                    frame,
                    index,
                    generated,
                    show.releases_copy(index, outputs, placed),
                )?,
            };
            steps.done("prepare_image");
            self.hold_ahead(frame, &steps)?;
            steps.done("refill");
            // Everything is ready ahead of the slot, before the game's next work
            // can hold it up. Only the present waits, without queue locks.
            if let Some(target) = slot.filter(|_| due.is_none()) {
                self.wait_until_slot(frame, target, &steps)?;
            }
            // The application gets its image back when the frame is due, not when
            // it was copied. Where the images set its pace, one that is back sooner
            // only lets its frames wait longer.
            self.source = None;
            let target = self.address(&mut request, index, slot, due.as_ref());
            if let Some(targets) = &mut targets {
                self.clock.dispatch(targets.next().ok_or(FAILED)?);
            }
            let real = index >= generated;
            self.operation = if real {
                "real-present"
            } else {
                "generated-present"
            };
            // The first real output, or the last one where there is none.
            if index == if show.real { generated } else { outputs - 1 } {
                self.sample();
            }
            let ordinal = if real { 0 } else { index + 1 };
            self.present_output(request, suboptimal, ordinal, target, slot, &steps)?;
            // A late producer can still meet a later gap at 3× and above.
            // The first successful grant closes this batch's window.
            if !real && index + 1 < outputs {
                if let Some(plan) = frame {
                    plan.between_outputs();
                }
            }
            if let Some(deadline) = show.tail {
                self.operation = "readiness";
                let plan = frame.ok_or(FAILED)?;
                let next = index + 1;
                let (progress, seen) =
                    plan.next_image(&self.direct.owner.device, &self.watched, next, deadline)?;
                if let (Some(at), Some(slots)) = (seen, &show.slots) {
                    tail.observe(release::time(slots.last(next + 1)), at);
                }
                let skipped = show.advance(next, progress);
                if skipped > 0 {
                    tail = Tail::default();
                    self.steady.interrupt();
                    if let Some(trace) = &mut self.direct.trace {
                        trace.skipped(skipped, Skip::Readiness);
                    }
                }
            }
        }
        self.skip(written)?;
        if let Some(Exchange::Live(live)) = &mut self.direct.resources.generator {
            live.delivered(show.generated);
        }
        if frame.is_some() {
            self.note_display(show.resampled, outputs, tail);
        }
        Ok(show.generated)
    }

    /// Where the next batch at a target rate continues.
    fn note_display(&mut self, resampled: Option<Batch>, outputs: usize, tail: Tail) {
        let Some(at) = self.previous.map(|p| release::time(p.left)) else {
            return;
        };
        match resampled {
            Some(batch) if outputs > 0 => self.display.sent_with_tail(at, batch.step_ns, tail),
            Some(_) => {}
            None => self.display.shown(at),
        }
    }

    fn inject_delay(&mut self) {
        let d = &self.direct;
        if !self.delayed && d.interrupt == Some(Interrupt::Late) && d.copies > 0 {
            if let Some(deadline) = self.deadline {
                wait_until(deadline + Duration::from_nanos(INTERVAL * 2));
                self.delayed = true;
            }
        }
    }

    /// One output alone has nothing to space.
    fn spacing(&self, outputs: usize) -> Option<Instant> {
        self.deadline.filter(|_| outputs != 1)
    }

    /// Generate and schedule on this thread.
    fn generate(&mut self) -> Result<Show> {
        let d = &mut self.direct;
        let generated = if d.resources.generator.is_some() {
            let source = self.jobs[0].as_ref().ok_or(FAILED)?.index();
            d.generate(source, None)?
        } else {
            0
        };
        let mut show = Show {
            generated,
            tail: None,
            real: true,
            resampled: None,
            slots: None,
        };
        let outputs = show.outputs(self.len);
        let deadline = self.spacing(outputs);
        let d = &mut self.direct;
        if let Some(Exchange::Live(live)) = &mut d.resources.generator {
            let steady = &mut self.steady;
            if generated > 0 {
                self.operation = "readiness";
                live.observe_ready(&d.owner.device, deadline.is_some(), steady)?;
                steady.finished(release::now());
            } else {
                steady.reset();
            }
            let capped = live.capped(deadline, outputs);
            let times = capped.unwrap_or_else(|| {
                let step = match outputs {
                    1 => None,
                    _ => steady.step(live.interval(), outputs),
                };
                let (now, step) = (Instant::now(), Duration::from_nanos(step.unwrap_or(0)));
                std::array::from_fn(|i| now + step * i as u32)
            });
            let released = capped.is_none();
            show.slots = Some(Slots::tuned(
                times,
                outputs,
                released,
                self.previous,
                false,
                steady.rules(),
            ));
        }
        Ok(show)
    }

    /// Schedule a batch that the producer already submitted.
    fn prepare(&mut self, plan: &pipeline::Plan) -> Result<Show> {
        self.operation = "readiness";
        let outcome = plan.prepare(
            &self.direct.owner.device,
            self.previous,
            &mut self.display,
            &mut self.steady,
            &self.watched,
            self.direct.trace.as_ref(),
        )?;
        let mut skipped = |skip| {
            if let Some(trace) = &mut self.direct.trace {
                trace.skipped(plan.count, skip);
            }
        };
        let real = plan.resampled.is_none_or(|batch| batch.real);
        Ok(match outcome {
            pipeline::Outcome::Show(slots, tail) => Show {
                generated: plan.count,
                tail,
                real,
                resampled: plan.resampled,
                slots: Some(slots),
            },
            pipeline::Outcome::CatchUp(slots, real_batch) => {
                skipped(Skip::Replaced);
                Show {
                    generated: 0,
                    tail: None,
                    real,
                    resampled: Some(real_batch),
                    slots: Some(slots),
                }
            }
            pipeline::Outcome::RealOnly => {
                skipped(Skip::Readiness);
                let slots = Slots::new([Instant::now(); MAX], 1, false, None);
                Show {
                    generated: 0,
                    tail: None,
                    real: true,
                    resampled: None,
                    slots: Some(slots),
                }
            }
        })
    }

    /// Give the source back without showing it.
    fn release_source(&mut self) -> Result<()> {
        let job = self.jobs[0].take().ok_or(FAILED)?;
        // SAFETY: no copy of this source has started. The job owns the source
        // dependency and any graphics handoff.
        unsafe { job.release(&[], vk::Fence::null()) }.result()
    }

    fn next_slot(&mut self, slots: &mut Slots, index: usize) -> Result<Instant> {
        self.operation = "recycle";
        let d = &mut self.direct;
        d.recycle()?;
        let target = slots.target(index, self.previous.map(|p| p.left));
        let target = slots.floor(index).map_or(target, |floor| target.max(floor));
        if let Some(trace) = &mut d.trace {
            trace.scheduled(target);
        }
        Ok(target)
    }

    fn wait_until_slot(
        &mut self,
        frame: Option<&pipeline::Plan>,
        target: Instant,
        steps: &Steps,
    ) -> Result<()> {
        if let Some(plan) = frame {
            let d = &self.direct;
            plan.watch(&d.owner.device, target, d.owner.lateness, &mut self.watched)?;
        }
        steps.done("slot_watch");
        wait_until(target);
        steps.done("slot_sleep");
        Ok(())
    }

    /// Replace the screen image that is about to leave.
    fn hold_ahead(&mut self, frame: Option<&pipeline::Plan>, steps: &Steps) -> Result<()> {
        let d = &self.direct;
        let Some(first) = &d.resources.first else {
            return Ok(());
        };
        // Once the driver refuses an image, nothing more is shown on this
        // swapchain. NVIDIA rejects such a present and never signals its
        // fence, so retirement would wait for it in vain.
        self.operation = "reserve-next";
        let watched = &mut self.watched;
        first.fill(&d.owner, &d.pool, steps, &mut |device| match frame {
            Some(plan) => plan.look(device, watched),
            None => Ok(()),
        })
    }

    /// Give the output what the application attached to its present, and its
    /// display time, which this returns. Zero is none.
    fn address(
        &mut self,
        request: &mut Request,
        index: usize,
        slot: Option<Instant>,
        due: Option<&Due>,
    ) -> u64 {
        request.metadata = self.metadata.output(index);
        let d = &mut self.direct;
        let mut target = 0;
        if let Some(aim) = &mut d.aim {
            let (from, timing) = aim.stamp(due, index, slot, self.metadata.timing());
            target = from;
            request.metadata.aim(timing);
        }
        if let Some(trace) = &mut d.trace {
            trace.targeted(target);
        }
        target
    }

    /// Timeout or catch-up. An image that was written and not presented
    /// retires its acquire and signal after the real output.
    fn skip(&mut self, left: Screens) -> Result<()> {
        for (operation, image) in [("direct-skip", left.generated), ("real-skip", left.real)] {
            if let Some(image) = image {
                self.operation = operation;
                self.direct.skip(image)?;
            }
        }
        Ok(())
    }

    /// An output that is already in its screen image. Never read the unused
    /// private output of a generated one.
    fn written_output(&mut self, image: Written, steps: &Steps) -> Result<Request> {
        let d = &mut self.direct;
        let by = image.by;
        self.operation = match by {
            Writer::Generator(_) => "direct-first",
            Writer::Copy => "real-placed",
        };
        if let Some(trace) = &mut d.trace {
            match by {
                Writer::Generator(times) => trace.direct_first(times),
                Writer::Copy => trace.real_placed(),
            }
        }
        let request = d.written_request(self.handle, image, steps)?;
        if let Writer::Copy = by {
            self.operation = "real-placed-release";
            let job = self.jobs[0].take().ok_or(FAILED)?;
            // SAFETY: the job waits for the copy that read the source.
            let (status, held) = unsafe { job.release_held() };
            status.result()?;
            self.source = Some(held);
        }
        Ok(request)
    }

    fn copy_output(
        &mut self,
        frame: Option<&pipeline::Plan>,
        index: usize,
        generated: usize,
        end: bool,
    ) -> Result<(Request, bool)> {
        let d = &mut self.direct;
        if let Some(trace) = &mut d.trace {
            trace.copy_begin();
        }
        // In FIFO the worker can stay here for long. The next batches finish
        // meanwhile.
        let watched = &mut self.watched;
        let mut look = |device: &ash::Device| match frame {
            Some(plan) => plan.look(device, watched),
            None => Ok(()),
        };
        let copied = if index < generated {
            self.operation = "generated-copy";
            d.copy_generated(
                self.acquire,
                self.handle,
                index,
                frame.map(|p| &p.generated),
                end,
                &mut look,
            )?
        } else {
            self.operation = "real-copy";
            let job = self.jobs[index - generated].take().ok_or(FAILED)?;
            let (request, suboptimal, held) =
                d.copy_job(self.acquire, self.handle, job, &[], &mut look)?;
            self.source = frame.map(|_| held);
            (request, suboptimal)
        };
        if let Some(trace) = &mut d.trace {
            trace.copy_submitted();
        }
        Ok(copied)
    }

    /// The sampler stands in for a trace that sees the display.
    fn sample(&mut self) {
        let d = &mut self.direct;
        if !d.trace.as_ref().is_some_and(|t| t.observes()) {
            if let Some(sampler) = &mut d.sampler {
                sampler.before_present(d.aim.is_some());
            }
        }
    }

    /// `ordinal` counts the generated outputs from one. Zero is the real one.
    /// `from` is the display time of the output, or zero.
    fn present_output(
        &mut self,
        mut request: Request,
        suboptimal: bool,
        ordinal: usize,
        from: u64,
        slot: Option<Instant>,
        steps: &Steps,
    ) -> Result<()> {
        let d = &mut self.direct;
        let metadata = request.metadata;
        if let Some(mode) = metadata.mode() {
            self.mode = mode;
        }
        // Keep the game mode and the original metadata for subsequent
        // outputs. Only the private mode node goes to the driver.
        if d.prefer_mailbox {
            request.metadata.prefer_mailbox();
            if let Some(trace) = &mut d.trace {
                trace.set_output_mode_override(Some(super::mailbox::translate(self.mode)));
            }
        }
        let trace = d.trace.take();
        let show = match self.mode {
            vk::PresentModeKHR::IMMEDIATE => dmabuf::Show::Tearing,
            vk::PresentModeKHR::FIFO => dmabuf::Show::Ordered(from),
            _ => dmabuf::Show::Newest,
        };
        let copies = d.copies + d.first_count();
        let submit = || {
            let output = d.resources.direct.as_deref();
            let called = Instant::now();
            // Feedback dispatch can block before this closure runs. An early
            // timed submission still belongs to its scheduled slot.
            if let Some(slot) = slot {
                self.previous = Some(Last {
                    slot,
                    left: slot.max(called),
                });
            }
            let reply = request.on_private_timed(
                &d.owner.private,
                &d.pool,
                self.present,
                output.map(|o| (o, show)),
                steps,
            );
            self.calls
                .left(ordinal == 0, called.elapsed().as_nanos() as u64);
            if reply.enqueued() {
                self.submitted_ids += u64::from(metadata.identified());
                self.submitted_modes += u64::from(metadata.has_mode());
            }
            d.record(reply)
        };
        let status = match &trace {
            Some(t) => t.present_timed(copies, ordinal, steps, submit),
            None => submit(),
        };
        d.trace = trace;
        if let (Some(ids), Some(id)) = (&self.ids, metadata.id()) {
            if matches!(status, Status::SUCCESS | Status::SUBOPTIMAL_KHR) {
                ids.settle(id, true);
            }
        }
        if status == TIMING_QUEUE_FULL {
            // The application does not collect its reports. This output is
            // lost, as it would be without frame generation.
            self.settle(metadata.id(), false);
            return Ok(());
        }
        let d = &mut self.direct;
        if status == Status::SUBOPTIMAL_KHR || (status == Status::SUCCESS && suboptimal) {
            d.pool.report(Status::SUBOPTIMAL_KHR);
            Ok(())
        } else {
            status.result()
        }
    }

    fn settle(&self, id: Option<u64>, presented: bool) {
        if let (Some(ids), Some(id)) = (&self.ids, id) {
            ids.settle(id, presented);
        }
    }

    fn abort(&mut self, error: Status) -> Status {
        log!(
            "framegen-vulkan: batch failed operation={} copies={} result={error:?} handed={}",
            self.operation,
            self.direct.copies,
            self.direct.first_count()
        );
        let mut error = self.direct.stop(error);
        for slot in &mut self.jobs[..self.len] {
            if let Some(job) = slot.take() {
                if error == Status::ERROR_DEVICE_LOST {
                    // The pool is stopped. Dropping the pending token keeps
                    // the image unavailable without submitting to a lost GPU.
                    continue;
                }
                // SAFETY: staging consumed the binary waits. The job carries
                // a source timeline dependency if staging ran on the caller.
                let status = unsafe { job.release(&[], vk::Fence::null()) };
                if status == Status::ERROR_DEVICE_LOST {
                    error = self.direct.stop(status);
                }
                if status != Status::SUCCESS {
                    log!("framegen-vulkan: batch release failed {status:?}");
                }
            }
        }
        self.len = 0;
        if let Some(ids) = &self.ids {
            ids.fail(error);
        }
        error
    }
}

mod pipeline;
use pipeline::{Producer, Reply, Task};

pub(in crate::layer::swapchain) struct Scheduled {
    size: usize,
    worker: Option<Mailbox<Task, Reply>>,
    group: Option<Box<Group>>,
    producer: Option<Box<Producer>>,
    trace: bool,
    /// Direct output with the modes that a present may select.
    direct: Option<(Arc<dmabuf::Output>, Vec<vk::PresentModeKHR>)>,
}

impl Scheduled {
    pub fn new(size: usize, mixed: bool) -> Result<Self> {
        Ok(Self {
            size,
            worker: Some(pipeline::start(mixed)?),
            group: None,
            producer: None,
            trace: false,
            direct: None,
        })
    }

    pub fn attach(
        mut self,
        mut direct: Direct,
        state: &State,
        handle: vk::SwapchainKHR,
        mode: vk::PresentModeKHR,
        forced: Option<vk::PresentModeKHR>,
    ) -> Self {
        self.trace = direct.trace.is_some();
        self.direct = direct
            .resources
            .direct
            .clone()
            .map(|output| (output, direct.modes.clone()));
        let tuning = direct
            .owner
            .backend
            .as_ref()
            .map(|setup| setup.tuning())
            .unwrap_or_default();
        let shared = direct.owner.families.caller;
        let ids = shared.then(|| state.ids.track(handle));
        if let Some(ids) = &ids {
            let producer = Producer::take(&mut direct, mode, ids.clone(), forced);
            self.producer = Some(Box::new(producer));
        }
        self.group = Some(Box::new(Group {
            acquire: direct.owner.acquire_fn(state),
            present: direct.owner.present_fn(state),
            direct,
            handle,
            jobs: std::array::from_fn(|_| None),
            source: None,
            len: 0,
            clock: Clock::new(),
            previous: None,
            deadline: None,
            delayed: false,
            operation: "stage",
            mode,
            metadata: Metadata::default(),
            submitted_modes: 0,
            submitted_ids: 0,
            ids,
            display: Display::configured(tuning.rules),
            steady: Steady::configured(tuning),
            calls: Lateness::configured(tuning),
            watched: Default::default(),
        }));
        self
    }

    /// The release state of the producer that owns the application's thread.
    pub fn token(&self) -> Option<&crate::release::Token> {
        self.producer.as_ref().map(|p| p.token())
    }

    pub fn resolve(&mut self, block: bool) -> Status {
        if let Some(p) = &mut self.producer {
            let Some(worker) = self.worker.as_mut() else {
                return FAILED;
            };
            return p.collect(worker, block, 0);
        }
        if self.group.is_none() {
            let Some(worker) = self.worker.as_mut() else {
                return FAILED;
            };
            match worker.receive(block) {
                Ok(Some(Reply::Group(group))) => self.group = Some(group),
                Ok(None) if worker.pending() => return Status::NOT_READY,
                _ => return FAILED,
            }
        }
        self.group
            .as_ref()
            .unwrap()
            .direct
            .failure
            .unwrap_or(Status::SUCCESS)
    }

    fn send(&mut self) -> Result<()> {
        let worker = self.worker.as_mut().ok_or(FAILED)?;
        let mut group = self.group.take().ok_or(FAILED)?;
        group.deadline = match &mut group.direct.resources.generator {
            Some(Exchange::Live(live)) => {
                live.reserve(&group.direct.owner.device, false, false, Handed::default())?
                    .deadline
            }
            Some(Exchange::Scripted(g)) if group.len + g.count() == self.size => {
                Some(group.clock.reserve(self.size))
            }
            None if group.len == self.size => Some(group.clock.reserve(self.size)),
            _ => None,
        };
        let deadline = group.deadline;
        worker.submit(Task::serial(group))?;
        if let Some(deadline) = deadline {
            wait_until(deadline);
        }
        Ok(())
    }

    /// The layer's own commits have no other modes. Ask for a new swapchain,
    /// which the driver then presents.
    fn refuses(&self, call: &present::Managed<'_>) -> bool {
        let Some((output, modes)) = &self.direct else {
            return false;
        };
        // SAFETY: the original chain is live during this present.
        let mode = unsafe { Metadata::read(call.chain, modes, true) }
            .ok()
            .and_then(Metadata::mode);
        let refused = mode.is_some_and(|mode| {
            !matches!(
                mode,
                vk::PresentModeKHR::IMMEDIATE
                    | vk::PresentModeKHR::MAILBOX
                    | vk::PresentModeKHR::FIFO
            )
        });
        if refused {
            output.transport().decline();
        }
        refused
    }

    pub fn present(&mut self, call: present::Managed<'_>) -> Status {
        // Before any wait of this call, where the panel's latency starts.
        let entered = if self.trace { Trace::arrival_time() } else { 0 };
        let at = release::now();
        let refused = self.refuses(&call);
        if let Some(producer) = &mut self.producer {
            let Some(worker) = self.worker.as_mut() else {
                return FAILED;
            };
            let status = if refused || producer.foreign(&call) {
                Status::ERROR_OUT_OF_DATE_KHR
            } else {
                producer.admit(worker)
            };
            if status != Status::SUCCESS {
                if self.join().is_err() {
                    return FAILED;
                }
                return self.group.as_mut().unwrap().direct.reject(call, status);
            }
            return producer.present(worker, &mut self.group, call, entered, at);
        }
        let mut previous = self.resolve(true);
        let Some(group) = self.group.as_mut() else {
            return FAILED;
        };
        if previous == Status::SUCCESS && group.direct.owner.foreign(&call) {
            previous = Status::ERROR_OUT_OF_DATE_KHR;
        }
        if previous != Status::SUCCESS {
            return group.direct.reject(call, previous);
        }
        if let Err(error) = group.stage(call, entered) {
            // Independent calls stage exactly one source per group. A
            // preflight rejection leaves that source and its waits intact.
            if group.direct.owner.independent && group.direct.failure.is_none() {
                return error;
            }
            return group.abort(error);
        }
        let synchronous = group.metadata.identified() || group.metadata.timed();
        if group.direct.resources.generator.is_some() || group.len == self.size {
            if let Err(error) = self.send() {
                return error;
            }
            // Wait commands bypass this worker. Publish the real ID to
            // the driver before a caller can wait for it.
            if synchronous {
                return self.resolve(true);
            }
        }
        Status::SUCCESS
    }

    pub fn flush(&mut self) {
        if self.group.as_ref().is_some_and(|group| group.len > 0) {
            let _ = self.send();
        }
        // A hidden surface may never return an image. Bound only an idle
        // drain. During ordinary play the worker can still wait indefinitely.
        let draining = self.producer.as_ref().map(|p| p.draining.clone());
        if let Some(flag) = &draining {
            flag.store(true, std::sync::atomic::Ordering::Release);
        }
        let _ = self.resolve(true);
        if let Some(flag) = draining {
            flag.store(false, std::sync::atomic::Ordering::Release);
        }
    }

    pub fn join(&mut self) -> Result<()> {
        if let Some(producer) = &self.producer {
            producer
                .stopping
                .store(true, std::sync::atomic::Ordering::Release);
        }
        self.flush();
        if let Some(producer) = self.producer.take() {
            let worker = self.worker.as_mut().ok_or(FAILED)?;
            if self.group.is_none() {
                worker.submit(Task::retrieve())?;
                let Some(Reply::Group(group)) = worker.receive(true)? else {
                    return Err(FAILED);
                };
                self.group = Some(group);
            }
            producer.restore(&mut self.group.as_mut().ok_or(FAILED)?.direct);
        }
        drop(self.worker.take());
        self.group.as_ref().map(|_| ()).ok_or(FAILED)
    }

    pub(super) fn joined(&mut self) -> Result<&mut Direct> {
        if self.worker.is_some() {
            return Err(FAILED);
        }
        self.group
            .as_mut()
            .map(|group| &mut group.direct)
            .ok_or(FAILED)
    }

    pub fn finish(mut self) -> Result<Direct> {
        self.join()?;
        let group = self.group.take().ok_or(FAILED)?;
        if group.direct.owner.independent {
            log!(
                "framegen-vulkan: submitted presentation modes={}",
                group.submitted_modes
            );
        }
        if group.submitted_ids != 0 {
            log!(
                "framegen-vulkan: real presentation IDs={}",
                group.submitted_ids
            );
        }
        if !matches!(group.direct.resources.generator, Some(Exchange::Live(_))) {
            group.clock.report(self.size);
        }
        Ok(group.direct)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn late_third_image_still_uses_the_shared_generation_budget() {
        let start = Instant::now();
        let ms = |n| start + Duration::from_millis(n);
        let mut slots = Slots::from_first([ms(4), ms(8), ms(12), ms(16), ms(20)], 4, None);
        let mut show = Show {
            generated: 3,
            tail: Some(ms(50)),
            real: true,
            resampled: None,
            slots: None,
        };
        assert_eq!(show.advance(1, pipeline::Progress::Next), 0);
        assert_eq!(show.tail, Some(ms(50)));
        assert!(show.releases_copy(1, 4, true));
        let third = ms(18);
        assert!(third > slots.last(4) && third < show.tail.unwrap());
        assert_eq!(show.advance(2, pipeline::Progress::Complete), 0);
        assert_eq!(show.generated, 3);
        assert_eq!(show.tail, None);
        assert!(!show.releases_copy(1, 4, true));
        assert!(show.releases_copy(2, 4, true));
        assert_eq!(slots.target(2, Some(ms(8))), ms(12));
        assert_eq!(slots.target(3, Some(third)), ms(22));
    }

    #[test]
    fn a_partial_four_keeps_the_real_and_releases_every_worker_read() {
        use pipeline::Progress::{Complete, Next, Timeout};
        let deadline = Instant::now();
        for placed in [false, true] {
            for (second, third, delivered) in [
                (Complete, None, 3),
                (Timeout, None, 1),
                (Next, Some(Timeout), 2),
                (Next, Some(Complete), 3),
            ] {
                let mut show = Show {
                    generated: 3,
                    real: true,
                    resampled: None,
                    slots: None,
                    tail: Some(deadline),
                };
                let outputs = show.outputs(1);
                let mut skipped = show.advance(1, second);
                let mut last_read = 0;
                let mut released = 0;
                for index in 1..outputs {
                    if index < 3 && index >= show.generated {
                        continue;
                    }
                    if index < 3 {
                        last_read = index;
                    } else if placed {
                        continue;
                    }
                    if show.releases_copy(index, outputs, placed) {
                        released = index;
                    }
                    if let Some(deadline_left) = show.tail {
                        assert_eq!(deadline, deadline_left);
                        assert_eq!(index, 1);
                        skipped += show.advance(2, third.unwrap());
                    }
                }
                assert_eq!(show.tail, None);
                assert_eq!(show.generated, delivered);
                assert_eq!(skipped, 3 - delivered);
                assert_eq!(last_read, delivered - 1);
                assert_eq!(released, if placed { last_read } else { 3 });
            }
        }
    }

    #[test]
    fn a_target_timeout_keeps_the_real_slot_and_the_last_copy_release() {
        let start = Instant::now();
        let step = Duration::from_micros(6250);
        let times = std::array::from_fn(|i| start + step * i as u32);
        let deadline = start + Duration::from_millis(50);
        for count in 2..=4 {
            let batch = Batch {
                samples: fgvk_policy::Plan::fixed(count).unwrap(),
                real: true,
                step_ns: 6_250_000,
                ..Default::default()
            };
            for sent in 1..count {
                let mut show = Show {
                    generated: count,
                    real: true,
                    resampled: Some(batch),
                    slots: Some(Slots::exact(times)),
                    tail: Some(deadline),
                };
                let outputs = show.outputs(1);
                // On copy fallback, G1 itself can be the last read on this
                // lane if G2 times out and graphics already placed the real.
                assert!(show.releases_copy(0, outputs, true));
                assert!(!show.releases_copy(0, outputs, false));
                for next in 1..sent {
                    assert_eq!(show.advance(next, pipeline::Progress::Next), 0);
                    assert!(show.releases_copy(next, outputs, true));
                }
                assert_eq!(show.tail, Some(deadline));
                assert_eq!(
                    show.advance(sent, pipeline::Progress::Timeout),
                    count - sent
                );
                assert!(show.tail.is_none());
                assert_eq!(show.generated, sent);
                assert!(show.releases_copy(count, outputs, false));
                assert_eq!(show.slots.unwrap().last(outputs), times[count]);
                assert_eq!(show.resampled, Some(batch));
            }
        }
    }

    #[test]
    fn stage_masks_cover_bridge_inline_and_spilled_waits() {
        for count in [0, 1, 2, 3, 4, 16] {
            with_stages(count, |masks| {
                assert_eq!(masks.len(), count.max(1));
                assert!(masks
                    .iter()
                    .all(|&mask| mask == vk::PipelineStageFlags::ALL_COMMANDS));
                Ok(())
            })
            .unwrap();
        }
    }

    #[test]
    fn spill_failure_precedes_source_ownership() {
        assert_eq!(
            with_stages::<()>(usize::MAX, |_| panic!("must not stage waits")),
            Err(Status::ERROR_OUT_OF_HOST_MEMORY)
        );
    }
}
