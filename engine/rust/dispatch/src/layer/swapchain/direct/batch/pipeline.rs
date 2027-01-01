// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! The presenting thread owns the exchange and borrows the caller queue.
//! Only the worker touches lower images. One completion reserves one set
//! until the worker has submitted the last read and returned its release.
use super::super::{
    ended,
    first::{held_for, First, Screens},
    generation::{Caller, Exchange, Generated, Handed, Live, Previous, Turn},
    Bridge, Direct, Factory, Job, Lane, Pool, BATCHES,
};
use super::{
    present, wait_until, with_stages, Delivery, Group, Last, Mailbox, Metadata, Result, Slots,
    Status, FAILED, MAX, UNSUPPORTED,
};
use crate::{
    layer::surface::{Frame, Trace},
    release::{self, Kind, Owner, GATE},
};
use ash::vk::{self, Handle};
use fgvk_policy::{predictor::Slept, profile::Multiplier, resample, Time};
use std::{
    mem,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

mod readiness;
mod window;
pub(super) use readiness::{Outcome, Progress};

type Worker = Mailbox<Task, Reply>;
type Published = Arc<[Publication; BATCHES]>;

/// History-only packets finish GPU work but cannot replace an output.
#[derive(Default)]
struct Publication {
    end: AtomicU64,
    visible: AtomicBool,
    window: window::Window,
}

impl Publication {
    fn publish(&self, end: u64, batch: Option<resample::Batch>) {
        self.visible
            .store(batch.is_none_or(|b| b.outputs() > 0), Ordering::Relaxed);
        self.end.store(end, Ordering::Release);
    }

    fn replacement(&self) -> u64 {
        // The worker clears the entry before the producer can reuse this set.
        let end = self.end.load(Ordering::Acquire);
        if end != 0 && self.visible.load(Ordering::Relaxed) {
            end
        } else {
            0
        }
    }
}

impl Plan {
    pub(super) fn between_outputs(&self) {
        if self.window {
            self.published[self.set].window.offer();
        }
    }
}

/// A batch can offer the gap after a generated present only when
/// another image remains to be acquired by the worker.
fn has_gap(generated: usize, real: bool) -> bool {
    generated >= 2 || generated == 1 && real
}

impl Drop for Plan {
    fn drop(&mut self) {
        // Also release a waiting producer on skips and failed deliveries.
        if self.window {
            self.published[self.set].window.close();
        }
    }
}

pub(super) struct Plan {
    window: bool,
    pub count: usize,
    pub generated: Generated,
    /// Schedule from the first generated image and check later images individually.
    per_image: bool,
    epoch: u64,
    /// Output times inside the cap's interval.
    capped: Option<[Instant; MAX]>,
    /// The least that a source can take, for the cap.
    least: u64,
    arrival: Instant,
    set: usize,
    sets: usize,
    /// Set in FIFO, where every output is shown.
    pub fifo: bool,
    /// Strict FIFO at a cap of one output per fixed refresh.
    refresh_paced: bool,
    published: Published,
    source: u64,
    /// Learns when the batches finish.
    token: Arc<Owner>,
    /// Outputs at a target rate.
    pub resampled: Option<resample::Batch>,
}

/// Batches that finished while the worker showed an earlier one.
#[derive(Default)]
pub(super) struct Watched {
    /// Latest known complete, including batches with an unknown finish time.
    source: u64,
    /// The batch after it, at the last look that found it unfinished.
    running: (u64, Time),
    /// By source, as many as can wait and more.
    ends: [(u64, Time); 2 * BATCHES],
}

impl Watched {
    /// When this batch finished, if someone looked.
    fn end(&self, source: u64) -> Option<Time> {
        let (of, at) = self.ends[source as usize % self.ends.len()];
        (of == source).then_some(at)
    }
}

struct Staged {
    count: usize,
    set: usize,
    written: Screens,
}

struct Packet {
    job: Job,
    written: Screens,
    plan: Plan,
    metadata: Metadata,
    arrival_ns: u64,
    frame: Frame,
}

pub(super) struct Task {
    // On mixed output this moves to the worker once, then stays there.
    group: Option<Box<Group>>,
    packet: Option<Packet>,
}

impl Task {
    pub fn serial(group: Box<Group>) -> Self {
        Self {
            group: Some(group),
            packet: None,
        }
    }
    pub fn retrieve() -> Self {
        Self {
            group: None,
            packet: None,
        }
    }
}

pub(super) enum Reply {
    Group(Box<Group>),
    Done {
        set: usize,
        generated: usize,
        release: u64,
        slot: Option<Instant>,
        status: Status,
    },
}

pub(super) fn start(mixed: bool) -> Result<Worker> {
    let mut retained = None;
    Mailbox::bounded(if mixed { BATCHES } else { 1 }, move |task: Task| {
        let Some(packet) = task.packet else {
            if let Some(mut group) = task.group {
                if let Err(error) = group.deliver(None, Screens::default()) {
                    let _ = group.abort(error);
                }
                group.len = 0;
                return Reply::Group(group);
            }
            return Reply::Group(retained.take().expect("worker owns the lower swapchain"));
        };
        if let Some(group) = task.group {
            group.direct.resources.report_transfer(group.direct.extent);
            retained = Some(group);
        }
        let group = retained
            .as_mut()
            .expect("first packet supplies the lower swapchain");
        let set = packet.plan.set;
        packet.plan.published[set].end.store(0, Ordering::Release);
        group.direct.resources.epoch = packet.plan.epoch;
        group.len = 1;
        group.metadata = packet.metadata;
        group.jobs[0] = Some(packet.job);
        if let Some(trace) = &mut group.direct.trace {
            trace.source_at(packet.arrival_ns, packet.frame);
        }
        let result = match group.direct.failure {
            Some(error) => Err(error),
            None if group.direct.owner.health.lost() => Err(Status::ERROR_DEVICE_LOST),
            None => group.deliver(Some(&packet.plan), packet.written),
        };
        let (generated, status) = match result {
            Ok(count) => (count, Status::SUCCESS),
            Err(error) => (0, group.abort(error)),
        };
        group.len = 0;
        // Only this worker submits on this pool's compute lane. The release of
        // the last output covers all preceding generated reads on that queue.
        let release = group.direct.pool.submitted(Lane::Copy).map_or(0, |p| p.1);
        // A whole batch ends on its real frame. A batch with no output
        // would otherwise pass on the previous batch's slot.
        let slot = match packet.plan.resampled {
            Some(batch) if batch.real => group.previous.map(|last| last.slot),
            _ => None,
        };
        Reply::Done {
            set,
            generated,
            release,
            slot,
            status,
        }
    })
}

/// The game's selection persists across presents. Mesa can pin the output
/// to a different mode for the lifetime of the swapchain.
struct PresentMode {
    requested: vk::PresentModeKHR,
    forced: Option<vk::PresentModeKHR>,
}

impl PresentMode {
    /// Whether this present changes the game's mode.
    fn update(&mut self, next: Option<vk::PresentModeKHR>) -> bool {
        let previous = self.requested;
        self.requested = next.unwrap_or(previous);
        self.requested != previous
    }

    fn output(&self) -> vk::PresentModeKHR {
        self.forced.unwrap_or(self.requested)
    }

    fn immediate_or_mailbox(&self) -> bool {
        matches!(
            self.output(),
            vk::PresentModeKHR::IMMEDIATE | vk::PresentModeKHR::MAILBOX
        )
    }

    fn paced_output(&self) -> bool {
        self.immediate_or_mailbox() || ordered(self.output())
    }

    fn fixed_timing(&self, target: u32) -> bool {
        target == 0 && self.paced_output()
    }

    /// Shifting a late capped pair together puts all the variation in the
    /// gap after the previous real. Let the worker space both gaps instead.
    /// A recovery midpoint can also have one generated output at 3× or above.
    fn spread_pair(&self, generated: usize, multiplier: Multiplier, target: u32) -> bool {
        generated == 1
            && multiplier == Multiplier::Two
            && target == 0
            && self.immediate_or_mailbox()
    }

    /// Direct and copied images have the same per-output timeline values.
    /// A single sample already signals the end. On a partial timeout the
    /// real output must still own its original source job and final slot.
    fn per_image(
        &self,
        generated: usize,
        multiplier: Multiplier,
        target: u32,
        resampled: Option<&resample::Batch>,
        worker_timed: bool,
    ) -> bool {
        if generated < 2 {
            return false;
        }
        match resampled {
            Some(batch) => {
                // FIFO can assign display times to all slots when G1 is ready.
                // Only the image being submitted must have finished by then.
                batch.real
                    && !batch.restart
                    && batch.outputs() == generated + 1
                    && (ordered(self.output()) || worker_timed && self.immediate_or_mailbox())
            }
            None => generated == multiplier as usize - 1 && self.fixed_timing(target),
        }
    }

    // A strict FIFO consumes one output per refresh. Leave partial batches
    // and paced targets on their normal slots even if the counts coincide.
    fn full_fifo(&self, generated: usize, multiplier: Multiplier, target: u32) -> bool {
        self.output() == vk::PresentModeKHR::FIFO
            && target == 0
            && generated == multiplier as usize - 1
    }
}

pub(super) struct Producer {
    owner: Arc<Factory>,
    pool: Arc<Pool>,
    sources: Vec<vk::Image>,
    bridges: Vec<Bridge>,
    live: Box<Live>,
    extent: vk::Extent2D,
    modes: Vec<vk::PresentModeKHR>,
    mode: PresentMode,
    /// Screen images that this thread may write.
    first: Option<Arc<First>>,
    id2: bool,
    timing: bool,
    /// Neither application timing nor driver/compositor display times apply.
    worker_timed: bool,
    trace: bool,
    published: Published,
    next: usize,
    releases: [u64; BATCHES],
    failure: Option<Status>,
    depth: usize,
    joins: u64,
    /// Last slot of the batch that unblocked this admission, if any.
    waited_for: Option<Instant>,
    /// Batches that may be unfinished when the next one is admitted.
    ahead: usize,
    isolated_overlap: bool,
    overlapped: u64,
    window: Option<usize>,
    ids: Arc<Delivery>,
    pub stopping: Arc<AtomicBool>,
    pub draining: Arc<AtomicBool>,
}

impl Producer {
    pub fn take(
        d: &mut Direct,
        mode: vk::PresentModeKHR,
        ids: Arc<Delivery>,
        forced: Option<vk::PresentModeKHR>,
    ) -> Self {
        let Some(Exchange::Live(live)) = d.resources.generator.take() else {
            unreachable!("mixed output requires the live attached provider")
        };
        Self {
            owner: d.owner.clone(),
            pool: d.pool.clone(),
            sources: d.resources.sources.clone(),
            bridges: mem::take(&mut d.resources.bridges),
            live,
            extent: d.extent,
            modes: d.modes.clone(),
            mode: PresentMode {
                requested: mode,
                forced,
            },
            first: d.resources.first.clone(),
            id2: d.id2,
            timing: d.timing,
            worker_timed: d.aim.is_none() && !d.timing,
            trace: d.trace.is_some(),
            published: Arc::default(),
            next: 0,
            releases: [0; BATCHES],
            failure: None,
            depth: 0,
            joins: 0,
            waited_for: None,
            ahead: 0,
            isolated_overlap: d.pool.crossing.is_some()
                && std::env::var_os("FGVK_ISOLATED_OVERLAP").is_some_and(|s| s == "1"),
            overlapped: 0,
            window: None,
            ids,
            stopping: d.resources.stopping.clone(),
            draining: d.resources.draining.clone(),
        }
    }

    pub fn foreign(&self, call: &present::Managed<'_>) -> bool {
        self.owner.foreign(call)
    }

    pub fn token(&self) -> &release::Token {
        &self.live.token
    }

    pub fn restore(self, d: &mut Direct) {
        if self.isolated_overlap {
            log!(
                "framegen-vulkan: separate presentation device overlapped_submissions={}",
                self.overlapped
            );
        }
        if self.depth > 0 || self.failure.is_some() {
            log!(
                "framegen-vulkan: mixed render sets={} peak_pending={} oldest_joins={}",
                self.live.sets(),
                self.depth,
                self.joins
            );
        }
        d.resources.generator = Some(Exchange::Live(self.live));
        d.resources.bridges = self.bridges;
        if let Some(error) = self.failure {
            let _ = d.stop(error);
        }
    }

    fn fail(&mut self, error: Status) -> Status {
        let error = ended(error);
        self.owner.health.observe(error);
        self.pool.report(error);
        self.ids.fail(error);
        if error == Status::ERROR_DEVICE_LOST {
            self.failure = Some(error);
        }
        *self.failure.get_or_insert(error)
    }

    pub fn collect(&mut self, worker: &mut Worker, block: bool, retain: usize) -> Status {
        while worker.depth() > retain {
            match worker.receive(block) {
                Ok(Some(Reply::Done {
                    set,
                    generated,
                    release,
                    slot,
                    status,
                })) => {
                    if block {
                        self.waited_for = slot;
                    }
                    self.releases[set] = release;
                    if status == Status::SUCCESS {
                        self.live.delivered(generated);
                    } else {
                        let _ = self.fail(status);
                    }
                }
                Ok(None) => return self.failure.unwrap_or(Status::NOT_READY),
                _ => return self.fail(FAILED),
            }
        }
        self.failure.unwrap_or(Status::SUCCESS)
    }

    pub fn admit(&mut self, worker: &mut Worker) -> Status {
        self.waited_for = None;
        let result = self.collect(worker, false, 0);
        if result != Status::NOT_READY {
            return result;
        }
        // A target set in a running game has no extra application image. More
        // batches than images would only stall the game's next acquire.
        let sets = self.live.sets().min(self.sources.len());
        let ahead = self.ahead.min(sets.saturating_sub(1));
        if worker.depth() > ahead {
            self.joins += u64::from(self.ahead > 0);
            return self.collect(worker, true, ahead);
        }
        Status::SUCCESS
    }

    pub fn present(
        &mut self,
        worker: &mut Worker,
        group: &mut Option<Box<Group>>,
        call: present::Managed<'_>,
        entered: u64,
        at: Time,
    ) -> Status {
        if !self.owner.queues.contains(&call.queue) {
            return UNSUPPORTED;
        }
        // Taken before any work of this present submits.
        let (mark, blocked) = release::enter_present(call.queue);
        let work = self.owner.feed.at_present(call.queue, at, |first| {
            self.live.token.held_during_work(first, at)
        });
        // SAFETY: read the original singleton chain only during this call.
        let mut metadata = match unsafe { Metadata::read(call.chain, &self.modes, self.id2) } {
            Ok(value) if !value.timed() || self.timing => value,
            Ok(_) => return UNSUPPORTED,
            Err(error) => return error,
        };
        let fence = metadata.take_fence();
        // A changed mode must reach the driver with this frame's output, and
        // a target rate can leave a frame without one.
        let resample = !self.mode.update(metadata.mode());
        let mode = self.mode.requested;
        let arrival_ns = if self.trace { Trace::arrival_time() } else { 0 };
        self.live.token.begin_present();
        let marker = self.live.take_marker();
        let turn = match self.live.reserve(
            &self.owner.device,
            true,
            resample,
            Handed {
                at,
                fifo: ordered(self.mode.output()),
                waited_for: self.waited_for.map(release::time),
                blocked,
                work,
                marker,
            },
        ) {
            Ok(turn) => turn,
            Err(error) => return self.fail(error),
        };
        self.owner.feed.follow(
            call.queue,
            turn.delayed || turn.measure_rate || self.live.token.predicting_input(),
        );
        // Recorded before any sleep below. The game may already wait on it.
        self.record_mark(mark, &turn);
        let (queue, swapchain) = (call.queue, call.swapchain);
        // Admission limits this path to one earlier packet. If it is
        // still running, the previous set controls when we can submit.
        let prior = self
            .window
            .take()
            .filter(|_| worker.pending())
            .map(|set| (self.published.clone(), set));
        let window = prior.as_ref().and_then(|(sets, set)| {
            sets[*set]
                .window
                .enter(self.can_overlap() && !metadata.targeted())
        });
        let mut job = match self.pool.present(call.image) {
            Ok(job) => job,
            Err(error) => return self.fail(error),
        };
        // Fail before the job goes. A dropped one ends the swapchain as well,
        // but the application's acquires would not get this error.
        let Staged {
            count,
            set,
            written,
        } = match self.stage(&mut job, worker.pending(), call, fence, &metadata) {
            Ok(staged) => staged,
            Err(error) => return self.fail(error),
        };
        let overlapped = window.is_some();
        drop(window);
        if overlapped {
            self.overlapped += 1;
        }
        let behind = turn.deadline.is_some() && behind(worker.depth(), self.mode.output());
        // Keep the source deadline for the present wait below.
        let within = turn.deadline.filter(|_| {
            let p = self.live.runtime.applied().resources;
            !behind && !self.mode.spread_pair(count, p.multiplier, p.target)
        });
        let mut plan = self.plan(count, set, &turn, within);
        if self.isolated_overlap
            && self.can_overlap()
            && has_gap(count, plan.resampled.is_none_or(|batch| batch.real))
            && !metadata.targeted()
            && written.real.is_none()
        {
            self.published[set].window.arm();
            plan.window = true;
            self.window = Some(set);
        }
        // A FIFO present can wait for the preceding frame callback. Permit
        // the next source to start generation during that wait, one set only.
        let refresh_paced = plan.refresh_paced;
        let overlap = plan.released() || plan.resampled.is_some() || refresh_paced;
        let next_ahead = ahead(overlap, behind || refresh_paced);
        if overlap || overlapped {
            // The worker sees by this value that the next batch has finished.
            // A capped successor submitted in a gap is also observable,
            // even if it won't allow another early admission itself.
            let end = match plan.resampled {
                Some(_) => plan.generated.finished(),
                None => plan.generated.ready().unwrap_or(0),
            };
            self.published[set].publish(end, plan.resampled);
        }
        let frame = if self.trace {
            self.live.frame(swapchain, mode, entered, marker)
        } else {
            Frame::default()
        };
        // DXVK gives every present an ID but waits on one only in FIFO modes.
        let id = metadata.id().filter(|_| {
            !turn.delayed
                || !matches!(
                    mode,
                    vk::PresentModeKHR::IMMEDIATE | vk::PresentModeKHR::MAILBOX
                )
        });
        if let Some(id) = metadata.id() {
            self.ids.accept(id);
        }
        let packet = Packet {
            job,
            written,
            plan,
            metadata,
            arrival_ns,
            frame,
        };
        if let Err(error) = worker.submit(Task {
            group: group.take(),
            packet: Some(packet),
        }) {
            return self.fail(error);
        }
        // Acquired WSI images on RADV can inherit every submission on the
        // display device. Only allow one successor, and only if the
        // worker can submit it between two lower images.
        self.ahead = if self.pool.crossing.is_some() {
            usize::from(self.window.is_some())
        } else {
            next_ahead
        };
        self.next = (set + 1) % self.live.sets();
        self.depth = self.depth.max(worker.depth());
        // Generation can overlap the previous FIFO callback. Let the game
        // start another frame once only the batch just sent is outstanding.
        // Waiting at the next present instead would age its input by a batch.
        if refresh_paced && worker.depth() > 1 {
            self.joins += 1;
            let status = self.collect(worker, true, 1);
            if status != Status::SUCCESS {
                return status;
            }
        }
        let mut present_wait = 0;
        if let Some(deadline) = turn.deadline {
            let now = Instant::now();
            if deadline > now {
                self.live.token.slept(Slept::Deadline);
                present_wait = (deadline - now).as_nanos() as u64;
                self.live.present_wait(present_wait);
                wait_until(deadline);
            }
        }
        // Actual present IDs are still tracked above for Vulkan correctness.
        // No release token may extend a game's own wait in cap-only mode.
        if !self.live.optimize_waits() {
            return Status::SUCCESS;
        }
        let token = &self.live.token;
        // Arm last. The application's next submission or ID wait follows.
        match id {
            _ if token.tells() || token.input_held() => {}
            Some(id) => GATE.record(
                token,
                Kind::PresentId,
                swapchain.as_raw(),
                id,
                turn.release,
                release::now(),
            ),
            None => release::arm(token, queue, turn.release),
        }
        if release::holds_in_present() {
            token.hold(present_wait);
        }
        Status::SUCCESS
    }

    fn can_overlap(&self) -> bool {
        let p = self.live.runtime.applied();
        p.active() && self.mode.paced_output() && !self.live.runtime.replacing()
    }

    /// The last submission before a present stands for the frame, until the
    /// application waits on something more exact.
    fn record_mark(&self, mark: Option<(vk::Semaphore, u64)>, turn: &Turn) {
        let token = &self.live.token;
        let exact = Kind::Semaphore as u32 | Kind::PresentId as u32;
        if let Some((semaphore, value)) =
            mark.filter(|_| turn.delayed && token.kinds() & exact == 0 && !token.tells())
        {
            GATE.record(
                token,
                Kind::LastSubmit,
                semaphore.as_raw(),
                value,
                turn.release,
                release::now(),
            );
        }
    }

    /// Submit the source and its generation. Returns the outputs and the set
    /// that holds them.
    fn stage(
        &mut self,
        job: &mut Job,
        pending: bool,
        call: present::Managed<'_>,
        fence: vk::Fence,
        metadata: &Metadata,
    ) -> Result<Staged> {
        with_stages(call.waits.len(), |masks| {
            let crossing = self.pool.crossing.as_ref();
            let submit = self.owner.device.fp_v1_0().queue_submit;
            let bridge = if let Some(link) = crossing {
                link.begin(&call, &self.owner.private, submit)?;
                None
            } else {
                Direct::bridge(&self.owner, &mut self.bridges, &call)?
            };
            let waits = if crossing.is_some() || bridge.is_some() {
                bridge.as_slice()
            } else {
                call.waits
            };
            let release = self.pool.submitted(Lane::Copy).ok_or(FAILED)?;
            let held = held_for(self.first.as_deref(), metadata);
            let uses = self.owner.uses;
            let p = self.live.runtime.applied().resources;
            let mut caller = Caller {
                queue: if crossing.is_some() {
                    self.owner.private.schedule(Ok)?
                } else {
                    call.queue
                },
                waits,
                reuse: (release.0, self.releases[self.next]),
                set: self.next,
                accepted: None,
                screen: held.filter(|_| uses.draws),
                trace: self.trace,
                time_first: self.mode.fixed_timing(p.target),
                time_last: self.live.planned().is_some_and(|batch| {
                    let count = batch.samples.samples().len();
                    count > 1
                        && !self.mode.per_image(
                            count,
                            p.multiplier,
                            p.target,
                            Some(batch),
                            self.worker_timed,
                        )
                }),
                drawn: None,
            };
            let run = self.live.run(
                &self.owner,
                self.extent,
                self.sources[job.index() as usize],
                Previous::Ring {
                    pending,
                    pool: &self.pool,
                },
                None,
                Some(&mut caller),
            );
            if caller.accepted.is_some() {
                call.consume_waits();
            }
            let count = run?;
            // The caller may wait on its fence as soon as this call returns,
            // so no later submission may name it. Everything it covers is
            // consumed here, because the presented image belongs to the layer.
            let queue = call.queue;
            if let Some(link) = crossing {
                if let Some(point) = caller.accepted {
                    job.after_source(point);
                } else {
                    // SAFETY: the acquire command already consumed the external signal.
                    unsafe { job.stage_for_compute(&[], &[], vk::Fence::null()) }.result()?;
                }
                link.finish(call, &self.owner.private, submit, fence)?;
            } else if let Some(point) = caller.accepted {
                job.after_source(point);
                // SAFETY: the caller owns this queue and its present fence.
                unsafe { call.signal_source(self.owner.device.fp_v1_0().queue_submit, fence)? };
            } else {
                // SAFETY: no source submission consumed these binaries.
                unsafe { job.stage_for_compute(waits, masks, fence) }.result()?;
                call.hand_off();
            }
            // A real frame that will be shown goes right behind its generation,
            // where no other work on the GPU can come between.
            let mut real = None;
            let images =
                held.filter(|_| uses.places && self.live.may_place_real(self.owner.unadvertised));
            if let (Some(images), Some(after)) = (images, caller.accepted) {
                let source = (self.sources[job.index() as usize], self.extent);
                if let Some((image, point)) = images.place(&self.owner, queue, source, after)? {
                    job.after_source(point);
                    real = Some(image);
                }
            }
            Ok(Staged {
                count,
                set: caller.set,
                written: Screens {
                    generated: caller.drawn,
                    real,
                },
            })
        })
    }

    /// What the worker needs to show this batch. `within` is the deadline of
    /// a batch that has to fit into the cap's interval.
    fn plan(&mut self, count: usize, set: usize, turn: &Turn, within: Option<Instant>) -> Plan {
        let generated = self.live.runtime.active().snapshot(set);
        let resampled = self.live.resampled();
        let capped = match &resampled {
            Some(_) => None,
            None => self.live.capped(within, count + 1),
        };
        let p = self.live.runtime.applied().resources;
        Plan {
            window: false,
            per_image: self.mode.per_image(
                count,
                p.multiplier,
                p.target,
                resampled.as_ref(),
                self.worker_timed,
            ),
            epoch: self.live.epoch(),
            count,
            generated,
            capped,
            least: self.live.interval(),
            arrival: turn.arrival,
            set,
            sets: self.live.sets(),
            fifo: ordered(self.mode.output()),
            refresh_paced: self.worker_timed
                && self.mode.full_fifo(count, p.multiplier, p.target)
                && self.live.matches_refresh(count + 1),
            published: self.published.clone(),
            source: turn.release.source,
            token: self.live.token.clone(),
            resampled,
        }
    }
}

/// Whether an early present comes too soon for the cap's interval. Behind
/// unfinished batches this one cannot finish within it. It would lose its
/// generated outputs, and the next present would wait for all of it. VSync
/// shows every output.
fn behind(outstanding: usize, mode: vk::PresentModeKHR) -> bool {
    outstanding > 0 && !ordered(mode)
}

/// How many batches the next present may leave unfinished. One keeps the GPU
/// busy. A game that presents early would fill the whole queue, and every
/// batch in it is latency.
fn ahead(overlap: bool, limit_to_one: bool) -> usize {
    match (overlap, limit_to_one) {
        (false, _) => 0,
        (true, true) => 1,
        (true, false) => usize::MAX,
    }
}

/// Modes that show every image in order.
fn ordered(mode: vk::PresentModeKHR) -> bool {
    matches!(
        mode,
        vk::PresentModeKHR::FIFO | vk::PresentModeKHR::FIFO_RELAXED
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_gap_requires_a_generated_output_and_a_following_image() {
        for generated in 0..MAX {
            for real in [false, true] {
                assert_eq!(has_gap(generated, real), generated + usize::from(real) >= 2);
            }
        }
        for (mode, _) in per_image_modes() {
            assert!(mode.paced_output());
        }
        assert!(!PresentMode {
            requested: vk::PresentModeKHR::FIFO,
            forced: Some(vk::PresentModeKHR::SHARED_DEMAND_REFRESH),
        }
        .paced_output());
    }

    #[test]
    fn history_only_successor_can_be_watched_but_cannot_replace() {
        let slot = Publication::default();
        let limits = resample::Limits {
            target: 100.0,
            multiplier: 2,
            capacity: 2,
            whole: false,
            exact: false,
        };
        let mut grid = resample::Grid::default();
        let mut present = |ms: u64| grid.source(Time::from_ns(ms * 1_000_000), &limits);
        for ms in (0..=100).step_by(20) {
            present(ms);
        }
        let pair = present(120);
        assert_eq!(pair.outputs(), 2);
        slot.publish(11, Some(pair));
        assert_eq!(slot.replacement(), 11);
        slot.end.store(0, Ordering::Release);
        assert_eq!(slot.replacement(), 0);
        slot.publish(13, Some(present(124)));
        assert_eq!(slot.end.load(Ordering::Acquire), 13);
        assert_eq!(slot.replacement(), 0);
        slot.publish(15, Some(present(130)));
        assert_eq!(slot.replacement(), 15);
    }

    #[test]
    fn output_override_survives_game_mode_changes_in_both_directions() {
        use vk::PresentModeKHR as Mode;
        for (requested, forced) in [(Mode::MAILBOX, Mode::FIFO), (Mode::FIFO, Mode::MAILBOX)] {
            let mut mode = PresentMode {
                requested,
                forced: Some(forced),
            };
            assert_eq!(ordered(mode.output()), forced == Mode::FIFO);
            assert_eq!(behind(1, mode.output()), forced == Mode::MAILBOX);
            assert!(mode.update(Some(Mode::IMMEDIATE)));
            assert!(!mode.update(None));
            assert!(!mode.update(Some(Mode::IMMEDIATE)));
            assert_eq!(mode.requested, Mode::IMMEDIATE);
            assert_eq!(mode.output(), forced);
        }
    }

    #[test]
    fn unforced_output_tracks_the_last_requested_mode() {
        let mut mode = PresentMode {
            requested: vk::PresentModeKHR::MAILBOX,
            forced: None,
        };
        assert!(behind(1, mode.output()));
        assert!(mode.update(Some(vk::PresentModeKHR::FIFO)));
        assert!(!mode.update(None));
        assert!(ordered(mode.output()));
        assert!(!behind(1, mode.output()));
    }

    #[test]
    fn only_complete_fixed_batches_use_the_fifo_lead() {
        use vk::PresentModeKHR as Mode;
        use Multiplier::*;
        for (multiplier, expected) in [(Two, 1), (Three, 2), (Four, 3), (Five, 4)] {
            for output in [
                Mode::FIFO,
                Mode::FIFO_RELAXED,
                Mode::MAILBOX,
                Mode::IMMEDIATE,
            ] {
                let mode = PresentMode {
                    requested: if output == Mode::FIFO {
                        Mode::MAILBOX
                    } else {
                        Mode::FIFO
                    },
                    forced: Some(output),
                };
                for count in 0..=4 {
                    assert_eq!(
                        mode.full_fifo(count, multiplier, 0),
                        output == Mode::FIFO && count == expected
                    );
                    assert!(!mode.full_fifo(count, multiplier, 170));
                }
            }
        }
    }

    // Override the game's preference in both directions.
    fn per_image_modes() -> [(PresentMode, bool); 4] {
        use vk::PresentModeKHR as Mode;
        [
            (Mode::IMMEDIATE, false),
            (Mode::MAILBOX, false),
            (Mode::FIFO, true),
            (Mode::FIFO_RELAXED, true),
        ]
        .map(|(output, fifo)| {
            let mode = PresentMode {
                requested: if fifo { Mode::IMMEDIATE } else { Mode::FIFO },
                forced: Some(output),
            };
            (mode, fifo)
        })
    }

    #[test]
    fn target_checks_later_samples_only_when_the_batch_ends_on_a_real() {
        use resample::Batch;
        for count in 0..=4 {
            for exact in [false, true] {
                let batch = Batch {
                    samples: fgvk_policy::Plan::fixed(count).unwrap(),
                    exact,
                    real: true,
                    ..Default::default()
                };
                for (mode, fifo) in per_image_modes() {
                    for worker_timed in [false, true] {
                        let per_image = |b| {
                            mode.per_image(count, Multiplier::Five, 160, Some(&b), worker_timed)
                        };
                        assert_eq!(per_image(batch), count > 1 && (fifo || worker_timed));
                        assert!(!per_image(Batch {
                            restart: true,
                            ..batch
                        }));
                        assert!(!per_image(Batch {
                            real: false,
                            ..batch
                        }));
                        assert!(!per_image(Batch {
                            samples: Default::default(),
                            ..batch
                        }));
                    }
                }
            }
        }
    }

    #[test]
    fn only_full_fixed_batches_with_multiple_samples_wait_per_image() {
        use Multiplier::*;
        for multiplier in [Two, Three, Four, Five] {
            let samples = multiplier as usize - 1;
            for (mode, _) in per_image_modes() {
                assert!(mode.fixed_timing(0));
                assert!(!mode.fixed_timing(240));
                for worker_timed in [false, true] {
                    for count in 0..=4 {
                        assert_eq!(
                            mode.per_image(count, multiplier, 0, None, worker_timed),
                            count == samples && count >= 2
                        );
                        assert!(!mode.per_image(count, multiplier, 240, None, worker_timed));
                    }
                }
            }
        }
    }

    #[test]
    fn only_fixed_pairs_spread_outside_the_cap_on_immediate_and_mailbox() {
        use vk::PresentModeKHR as Mode;
        let mut mode = PresentMode {
            requested: Mode::FIFO,
            forced: None,
        };
        for output in [Mode::IMMEDIATE, Mode::MAILBOX] {
            mode.forced = Some(output);
            assert!(mode.spread_pair(1, Multiplier::Two, 0));
            assert!(!mode.spread_pair(0, Multiplier::Two, 0));
            assert!(!mode.spread_pair(1, Multiplier::Two, 170));
            for mult in [Multiplier::Three, Multiplier::Four, Multiplier::Five] {
                assert!(!mode.spread_pair(1, mult, 0));
                assert!(!mode.spread_pair(mult as usize - 1, mult, 0));
            }
        }
        mode.requested = Mode::IMMEDIATE;
        for output in [Mode::FIFO, Mode::FIFO_RELAXED] {
            mode.forced = Some(output);
            assert!(!mode.spread_pair(1, Multiplier::Two, 0));
        }
        mode.forced = None;
        assert!(mode.spread_pair(1, Multiplier::Two, 0));
        mode.update(Some(Mode::FIFO));
        assert!(!mode.spread_pair(1, Multiplier::Two, 0));
    }

    #[test]
    fn an_early_present_at_a_full_gpu_keeps_its_generated_outputs() {
        let immediate = vk::PresentModeKHR::IMMEDIATE;
        // The outstanding batch limit is independent of the spacing rule.
        assert!(!behind(0, immediate));
        assert!(behind(1, immediate) && behind(2, vk::PresentModeKHR::MAILBOX));
        assert!(!behind(1, vk::PresentModeKHR::FIFO));
        assert!(!behind(1, vk::PresentModeKHR::FIFO_RELAXED));
        // The next present waits for the queue, but not for all of it.
        assert_eq!(ahead(true, true), 1);
        assert_eq!(ahead(true, false), usize::MAX);
        assert_eq!(ahead(false, true), 0);
        assert_eq!(ahead(false, false), 0);
    }
}
