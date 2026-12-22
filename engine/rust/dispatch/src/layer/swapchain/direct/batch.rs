// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Fixed diagnostic groups of supplied or generated outputs. The same boxed state
//! moves between the producer and the sole lower image owner.
use super::{
    generation::{Caller, Exchange},
    output::{id::Metadata, Mailbox},
    slots::{Slots, MAX},
    timing::{wait_until, Clock, INTERVAL},
    Direct, Interrupt, Job, Result, State, FAILED, UNSUPPORTED,
};
use crate::present;
use ash::vk::{self, Result as Status};
use std::{
    io::Write,
    time::{Duration, Instant},
};

// The application array is already live for the entire submission. Only
// the matching stage masks need storage, including one for an empty-list
// bridge. Allocate any spill before taking ownership of the source.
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
    len: usize,
    clock: Clock,
    previous_start: Option<Instant>,
    deadline: Option<Instant>,
    delayed: bool,
    operation: &'static str,
    // Some(0) means the producer already scheduled history or bypass.
    scheduled: Option<usize>,
    metadata: Metadata,
    submitted_modes: u64,
    submitted_ids: u64,
}

impl Group {
    fn stage(&mut self, call: present::Managed<'_>) -> Result<()> {
        let d = &mut self.direct;
        if !d.owner.queues.contains(&call.queue) || (!d.owner.independent && call.waits.len() != 1)
        {
            return Err(UNSUPPORTED);
        }
        self.operation = "stage";
        self.metadata = d.metadata(&call)?;
        if let Some(trace) = &mut d.trace {
            trace.source();
        }
        // The virtual presentation owns the source until release. The caller
        // may destroy its waits once this submission has consumed them.
        let fence = self.metadata.take_fence();
        let job = with_stages(call.waits.len(), |masks| {
            let (mut job, bridge) = d.take_source(&call)?;
            let waits = if bridge.is_some() {
                bridge.as_slice()
            } else {
                call.waits
            };
            let mut accepted = None;
            if d.owner.sharing.is_some() {
                // Only the producer can borrow the caller queue and waits.
                // A new source cannot overwrite the shared exchange until
                // the preceding private real has released its image.
                let Some(Exchange::Live(live)) = &mut d.resources.generator else {
                    return Err(d.stop(FAILED));
                };
                self.deadline = live.reserve(&d.owner.device);
                self.operation = "caller-generation";
                let mut caller = Caller {
                    queue: call.queue,
                    waits,
                    reuse: d.pool.submitted(super::Lane::Private).ok_or(FAILED)?,
                    accepted: None,
                };
                let count = d
                    .generate(job.index(), Some(&mut caller))
                    .map_err(|e| d.stop(e))?;
                self.scheduled = Some(count);
                accepted = caller.accepted;
                if let Some(point) = accepted {
                    job.after_source(point);
                    if fence == vk::Fence::null() {
                        return Ok(job);
                    }
                }
            }
            // A source submission consumed the binary waits. Signal an
            // application fence only after that submission. Bypass without
            // a source instead consumes the original waits exactly once.
            let mut timeline = vk::TimelineSemaphoreSubmitInfo::default();
            let mut submit = vk::SubmitInfo::default();
            if let Some((semaphore, value)) = &accepted {
                timeline = timeline.wait_semaphore_values(std::slice::from_ref(value));
                submit = submit
                    .push_next(&mut timeline)
                    .wait_semaphores(std::slice::from_ref(semaphore))
                    .wait_dst_stage_mask(&masks[..1]);
            } else {
                submit = submit.wait_semaphores(waits).wait_dst_stage_mask(masks);
            }
            // SAFETY: both paths use live handles through this synchronous call.
            let status = crate::transport::retry_allocation(|| unsafe {
                d.owner.private.submit(
                    d.owner.device.fp_v1_0().queue_submit,
                    &submit,
                    fence,
                    crate::private::Tag::default(),
                )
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

    fn deliver(&mut self) -> Result<()> {
        let d = &mut self.direct;
        if !self.delayed && d.interrupt == Some(Interrupt::Late) && d.copies > 0 {
            if let Some(deadline) = self.deadline {
                wait_until(deadline + Duration::from_nanos(INTERVAL * 2));
                self.delayed = true;
            }
        }
        self.operation = "generation";
        let generated = if let Some(count) = self.scheduled.take() {
            count
        } else if d.resources.generator.is_some() {
            let source = self.jobs[0].as_ref().ok_or(FAILED)?.index();
            d.generate(source, None)?
        } else {
            0
        };
        let outputs = self.len + generated;
        let deadline = if outputs == 1 { None } else { self.deadline };
        let mut slots = if let Some(Exchange::Live(live)) = &mut d.resources.generator {
            if generated > 0 {
                self.operation = "readiness";
                live.observe_ready(&d.owner.device)?;
            }
            Some(Slots::new(
                live.targets(deadline, outputs),
                outputs,
                deadline.is_none(),
                self.previous_start,
            ))
        } else {
            None
        };
        let mut targets = slots
            .is_none()
            .then(|| self.clock.targets(deadline, outputs));
        for index in 0..outputs {
            // A live deadline starts acquisition. Keep the semaphore-backed
            // copy adjacent to its present, including the final real image.
            if let Some(slots) = slots.as_mut() {
                wait_until(slots.target(index, self.previous_start));
            }
            if let Some(trace) = &mut d.trace {
                trace.copy_begin();
            }
            let (mut request, suboptimal) = if index < generated {
                self.operation = "generated-copy";
                d.copy_generated(self.acquire, self.handle, index)?
            } else {
                self.operation = "real-copy";
                let job = self.jobs[index - generated].take().ok_or(FAILED)?;
                d.copy_job(self.acquire, self.handle, job, &[])?
            };
            if let Some(trace) = &mut d.trace {
                trace.copy_submitted();
            }
            let metadata = self.metadata.output(index, generated);
            request.metadata = metadata;
            if let Some(targets) = &mut targets {
                self.clock.dispatch(targets.next().ok_or(FAILED)?);
            } else {
                self.previous_start = Some(Instant::now());
            }
            self.operation = if index < generated {
                "generated-present"
            } else {
                "real-present"
            };
            let trace = d.trace.take();
            let ordinal = d.copies;
            let submit = || {
                let reply = request.on_private(&d.owner.private, &d.pool, self.present);
                if reply.enqueued() {
                    self.submitted_ids += u64::from(metadata.identified());
                    self.submitted_modes += u64::from(metadata.has_mode());
                }
                d.record(reply)
            };
            let status = match &trace {
                Some(t) => t.present(
                    ordinal,
                    if index < generated { index + 1 } else { 0 },
                    submit,
                ),
                None => submit(),
            };
            d.trace = trace;
            if status == Status::SUBOPTIMAL_KHR || (status == Status::SUCCESS && suboptimal) {
                d.pool.report(Status::SUBOPTIMAL_KHR);
            } else {
                status.result()?;
            }
        }
        if let Some(Exchange::Live(live)) = &mut d.resources.generator {
            live.delivered(generated);
        }
        Ok(())
    }

    fn abort(&mut self, error: Status) -> Status {
        let _ = writeln!(
            std::io::stderr(),
            "framegen-vulkan: batch failed operation={} copies={} result={error:?}",
            self.operation,
            self.direct.copies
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
                    let _ = writeln!(
                        std::io::stderr(),
                        "framegen-vulkan: batch release failed {status:?}"
                    );
                }
            }
        }
        self.len = 0;
        error
    }
}

pub(in crate::layer::swapchain) struct Scheduled {
    size: usize,
    worker: Option<Mailbox<Box<Group>, Box<Group>>>,
    group: Option<Box<Group>>,
}

impl Scheduled {
    pub fn new(size: usize) -> Result<Self> {
        let worker = Mailbox::start(|mut group: Box<Group>| {
            if let Err(error) = group.deliver() {
                let _ = group.abort(error);
            }
            group.len = 0;
            group
        })?;
        Ok(Self {
            size,
            worker: Some(worker),
            group: None,
        })
    }

    pub fn attach(mut self, direct: Direct, state: &State, handle: vk::SwapchainKHR) -> Self {
        self.group = Some(Box::new(Group {
            direct,
            acquire: state.acquire,
            present: state.lower.present,
            handle,
            jobs: std::array::from_fn(|_| None),
            len: 0,
            clock: Clock::new(),
            previous_start: None,
            deadline: None,
            delayed: false,
            operation: "stage",
            scheduled: None,
            metadata: Metadata::default(),
            submitted_modes: 0,
            submitted_ids: 0,
        }));
        self
    }

    pub fn pending(&self) -> bool {
        self.worker.as_ref().is_some_and(Mailbox::pending)
    }

    pub fn resolve(&mut self, block: bool) -> Status {
        if self.group.is_none() {
            let Some(worker) = self.worker.as_mut() else {
                return FAILED;
            };
            match worker.receive(block) {
                Ok(Some(group)) => self.group = Some(group),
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
            Some(Exchange::Live(_)) if group.scheduled.is_some() => group.deadline,
            Some(Exchange::Live(live)) => live.reserve(&group.direct.owner.device),
            Some(Exchange::Scripted(g)) if group.len + g.count() == self.size => {
                Some(group.clock.reserve(self.size))
            }
            None if group.len == self.size => Some(group.clock.reserve(self.size)),
            _ => None,
        };
        let deadline = group.deadline;
        worker.submit(group)?;
        if let Some(deadline) = deadline {
            wait_until(deadline);
        }
        Ok(())
    }

    pub fn present(&mut self, call: present::Managed<'_>) -> Status {
        let previous = self.resolve(true);
        let Some(group) = self.group.as_mut() else {
            return FAILED;
        };
        if previous != Status::SUCCESS {
            return group.direct.reject(call, previous);
        }
        if let Err(error) = group.stage(call) {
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
        let _ = self.resolve(true);
    }

    pub fn join(&mut self) -> Result<()> {
        self.flush();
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
            let _ = writeln!(
                std::io::stderr(),
                "framegen-vulkan: submitted presentation modes={}",
                group.submitted_modes
            );
        }
        if group.submitted_ids != 0 {
            let _ = writeln!(
                std::io::stderr(),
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
