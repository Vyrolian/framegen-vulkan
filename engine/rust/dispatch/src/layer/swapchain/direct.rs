// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Private swapchain diagnostic. Three copy slots, with a
//! separate presentation fence and binary wait per lower image.
mod aim;
mod batch;
mod entry;
pub(super) use entry::Route;
mod factory;
mod first;
pub(super) mod isolation;
pub(super) use factory::Factory;
mod generation;
mod gpu;
pub(super) mod mailbox;
pub(in crate::layer) use generation::Profiles;
mod output;
mod readback;
mod retire;
mod route;
pub(in crate::layer) use route::gamescope;
pub(super) use route::Allow;
mod slots;
mod source;
mod storage;
use storage::{Bridge, CopySlot, Storage};
#[cfg(test)]
mod simulated;
mod support;
mod timing;
mod transfers;
use super::{ReleaseImages, State, FAILED};
use crate::layer::dmabuf;
use crate::{
    copy,
    images::{Held, Lane},
    layout::Registration,
    loader, present,
    private::Private,
    release,
    transport::{CopyTarget, Job, Pool},
    wsi,
};
use ash::vk::{self, Handle, Result as Status};
use batch::Scheduled;
use output::{Reply, Request, Worker};
use std::{
    slice,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};

type Result<T> = std::result::Result<T, Status>;
/// What the thread looks at while it waits for a lower image.
type Look<'a> = dyn FnMut(&ash::Device) -> Result<()> + 'a;
const UNSUPPORTED: Status = Status::ERROR_FEATURE_NOT_PRESENT;
// VK_KHR_present_id2 and VK_KHR_present_wait2 postdate ash 0.38.
const PRESENT_ID2: u32 = 0x40;
const MUTABLE: u32 = vk::SwapchainCreateFlagsKHR::MUTABLE_FORMAT.as_raw();
const PRESENT_WAIT2: u32 = 0x80;
pub(super) const PRESENT_TIMING: u32 = 0x200;
/// Copies in flight.
const SLOTS: usize = 3;
/// Batches in flight at most. See `Generator::sets`.
const BATCHES: usize = 4;
const TIMEOUT: u64 = 2_000_000_000;

#[derive(Clone, Copy, PartialEq)]
enum Interrupt {
    Acquired,
    Copied,
    Cancelled,
    Enqueued,
    Suboptimal,
    Retry,
    Drain,
    Late,
    RejectedBatch,
    SourceAllocation,
    ProviderSubmit,
}

/// The lower image that the worker has, until a present takes it.
#[derive(Clone, Copy)]
struct Outstanding {
    index: u32,
    origin: Origin,
}

/// What an outstanding image still waits for if it is never presented.
#[derive(Clone, Copy)]
enum Origin {
    /// The acquisition in this copy slot, which no accepted copy waits on yet.
    Acquisition(usize),
    /// The accepted copy of this slot.
    Copy(usize),
    /// Written on the application's queue. Only the image's own signal is left.
    Booking,
}

pub(super) struct Direct {
    trace: Option<crate::layer::surface::Trace>,
    sampler: Option<crate::layer::surface::Sampler>,
    /// Present on a compositor that shows outputs at chosen times.
    aim: Option<aim::Aim>,
    owner: Arc<Factory>,
    pool: Arc<Pool>,
    resources: Storage,
    registration: Registration,
    worker: Option<Worker>,
    handoffs: u64,
    queue_drains: u64,
    device_drains: u64,
    extent: vk::Extent2D,
    outstanding: Option<Outstanding>,
    drain_fence: Option<vk::Fence>,
    interrupt: Option<Interrupt>,
    modes: Vec<vk::PresentModeKHR>,
    prefer_mailbox: bool,
    id2: bool,
    timing: bool,
    copies: u64,
    drained: u64,
    completed: u64,
    failure: Option<Status>,
}

/// One output's copy into a lower image.
struct Recording<'a> {
    split_present: bool,
    device: &'a ash::Device,
    gpu: Option<&'a gpu::Queries>,
    transfer: Option<&'a copy::Transfer>,
    /// The queue family that hands the image to the compositor.
    foreign: Option<u32>,
    extent: vk::Extent2D,
    source: vk::Image,
    target: vk::Image,
    slot: usize,
    generated: bool,
}

impl Recording<'_> {
    fn record(
        &self,
        command: vk::CommandBuffer,
        readback: Option<&readback::Readback>,
    ) -> Result<()> {
        let d = self.device;
        // A cached transfer command is submitted again.
        let flags = if self.transfer.is_some() {
            vk::CommandBufferUsageFlags::empty()
        } else {
            vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT
        };
        let destination = match (self.foreign, readback) {
            (Some(family), _) => copy::Destination::Foreign(family),
            (None, Some(_)) => copy::Destination::Readback,
            (None, None) if self.split_present => copy::Destination::Handoff,
            (None, None) => copy::Destination::Present,
        };
        // SAFETY: the caller owns this unused command buffer. Both images
        // stay live until its slot retires.
        unsafe {
            d.begin_command_buffer(command, &vk::CommandBufferBeginInfo::default().flags(flags))?;
            if let Some(gpu) = self.gpu {
                gpu.begin(d, command, self.slot, self.generated);
            }
            copy::transfer(
                d,
                command,
                self.source,
                self.target,
                self.extent,
                destination,
                copy::Method::output(self.transfer, self.generated),
            );
            if let Some(gpu) = self.gpu {
                gpu.end(d, command, self.slot);
            }
            if let Some(readback) = readback {
                readback.record(d, command, self.target);
            }
            d.end_command_buffer(command)
        }
    }
}

fn slot_for(frame: u64) -> usize {
    (frame % SLOTS as u64) as usize
}

impl Request {
    fn on_private(
        self,
        queue: &Private,
        releases: &Pool,
        present: vk::PFN_vkQueuePresentKHR,
        direct: Option<(&dmabuf::Output, dmabuf::Show)>,
    ) -> Reply {
        self.on_private_timed(queue, releases, present, direct, &Default::default())
    }

    fn on_private_timed(
        self,
        queue: &Private,
        releases: &Pool,
        present: vk::PFN_vkQueuePresentKHR,
        direct: Option<(&dmabuf::Output, dmabuf::Show)>,
        steps: &crate::layer::surface::Steps,
    ) -> Reply {
        if let Some((output, show)) = direct {
            let frame = dmabuf::Frame {
                index: self.index,
                copied: self.copied,
                fence: self.fence,
                id: self.metadata.id(),
                show,
            };
            // SAFETY: the copy into this acquired image signals the wait on
            // the same private queue.
            return self.deferred(
                |_| unsafe { output.present(queue, &frame) },
                |error, copied, fence| unsafe { releases.drain_rejected(error, copied, fence) },
            );
        }
        // SAFETY: the private graphics queue shares the presenting family.
        // The owner pins all handles until join. Both allocation errors
        // leave the copy wait and fence untouched for the drain.
        self.deferred(
            |info| unsafe {
                steps.done("present_setup");
                queue.present_timed(present, info, releases.swapchain(), |name| steps.done(name))
            },
            |error, copied, fence| unsafe { releases.drain_rejected(error, copied, fence) },
        )
    }
}

impl Direct {
    fn drain_oldest(&mut self) -> Result<()> {
        let d = &self.owner.device;
        let slot = &self.resources.slots[slot_for(self.drained)];
        // SAFETY: only successful submissions advance copies. The copy fence
        // proves that the acquire signal was consumed. The graphics fallback
        // also attached a fence to its acquisition, which must be reset.
        unsafe {
            let fences = [slot.copy, slot.ready];
            let count = if self.resources.transfer.is_some() {
                1
            } else {
                2
            };
            d.wait_for_fences(&fences[..count], true, TIMEOUT)?;
            let queries = self
                .resources
                .gpu
                .as_mut()
                .filter(|q| q.measures(slot.generated));
            if let (Some(gpu), Some(trace)) = (queries, &self.trace) {
                gpu.collect(d, self.drained, slot.ordinal, trace);
            }
            if let Some(readback) = &slot.readback {
                readback.verify(
                    d,
                    self.drained,
                    self.interrupt == Some(Interrupt::RejectedBatch),
                    slot.generated,
                )?;
            }
        }
        self.drained += 1;
        Ok(())
    }

    /// Retire the copy slot that the next output reuses. A worker calls this
    /// before it waits for the output's deadline. Otherwise the fence, query
    /// and reset calls delay the copy after its slot has already begun.
    fn recycle(&mut self) -> Result<()> {
        if self.copies - self.drained < SLOTS as u64 {
            return Ok(());
        }
        self.drain_oldest()?;
        let d = &self.owner.device;
        let r = &self.resources.slots[slot_for(self.copies)];
        // SAFETY: the drain proved that this slot's last copy has completed.
        unsafe {
            d.reset_fences(&[r.ready, r.copy])?;
            if self.resources.transfer.is_none() {
                d.reset_command_pool(r.commands, vk::CommandPoolResetFlags::empty())?;
            }
        }
        Ok(())
    }

    fn prepare(
        &mut self,
        acquire: vk::PFN_vkAcquireNextImageKHR,
        handle: vk::SwapchainKHR,
        source: vk::Image,
        generated: bool,
        look: &mut Look<'_>,
    ) -> Result<(CopyTarget, bool)> {
        self.recycle()?;
        let number = slot_for(self.copies);
        self.resources.slots[number].generated = generated;
        self.resources.slots[number].ordinal = self.copies + self.first_count();
        let (index, suboptimal) = self.acquire(acquire, handle, number, look)?;
        let d = &self.owner.device;
        let target = self
            .resources
            .targets
            .get_mut(index as usize)
            .ok_or(FAILED)?;
        if target.pending {
            // SAFETY: the accepted presentation of this image signals its
            // fence, and nothing else uses it.
            unsafe {
                d.wait_for_fences(&[target.presented], true, TIMEOUT)?;
                d.reset_fences(&[target.presented])?;
            }
            target.pending = false;
            self.completed += 1;
        }
        let recording = Recording {
            split_present: target.finish.is_some(),
            device: d,
            gpu: self
                .resources
                .gpu
                .as_ref()
                .filter(|q| q.measures(generated)),
            transfer: self.resources.transfer.as_ref(),
            foreign: self
                .resources
                .direct
                .is_some()
                .then_some(self.owner.families.copy()),
            extent: self.extent,
            source,
            target: target.image,
            slot: number,
            generated,
        };
        let slot = &mut self.resources.slots[number];
        let command = if self.resources.transfer.is_some() {
            // SAFETY: recycle retired the last use of this slot.
            unsafe {
                slot.transfer_command(
                    &self.owner,
                    self.resources.epoch,
                    source,
                    target.image,
                    |command| recording.record(command, None),
                )?
            }
        } else {
            recording.record(slot.command, slot.readback.as_ref())?;
            slot.command
        };
        if let Some(gpu) = recording.gpu {
            // SAFETY: recycle retired this slot before the command lookup.
            // Host resets must also run when the command came from the cache.
            unsafe { gpu.reset_host(d, number) };
        }
        let copy = CopyTarget {
            index,
            command,
            fence: slot.copy,
            acquired: slot.acquired,
            copied: target.copied,
        };
        Ok((copy, suboptimal))
    }

    /// Poll without a timeout. The application's own commands on this
    /// swapchain wait for each attempt. `look` runs between two of them.
    fn acquire(
        &mut self,
        acquire: vk::PFN_vkAcquireNextImageKHR,
        handle: vk::SwapchainKHR,
        number: usize,
        look: &mut Look<'_>,
    ) -> Result<(u32, bool)> {
        let d = &self.owner.device;
        let slot = &self.resources.slots[number];
        let mixed = self.resources.transfer.is_some();
        // The shared worker holds nobody up. It can wait for as long as a
        // window is hidden.
        let shared = self.owner.families.caller;
        let access = self.pool.swapchain();
        // As in tryAcquireLowerLocked, mixed output takes no fence. Rollback
        // drains the semaphore at retirement.
        let fence = if mixed { vk::Fence::null() } else { slot.ready };
        let mut index = 0;
        // SAFETY: unused slots start with unsignaled fences. Reuse requires
        // the recycling before this call.
        let lower = |index: &mut u32| unsafe {
            access.with(|| acquire(d.handle(), handle, 0, slot.acquired, fence, index))
        };
        let begun = std::time::Instant::now();
        let status = transfers::poll(
            || {
                if let Some(output) = &self.resources.direct {
                    // SAFETY: as above. This semaphore has no pending signal.
                    return unsafe { output.acquire(slot.acquired, &mut index) };
                }
                if !mixed {
                    return lower(&mut index);
                }
                self.owner
                    .private
                    .schedule(|_| Ok(lower(&mut index)))
                    .unwrap_or_else(|error| error)
            },
            || {
                self.resources.stopping.load(Ordering::Acquire)
                    || output::ending()
                    || (!shared || self.resources.draining.load(Ordering::Acquire))
                        && begun.elapsed().as_nanos() >= u128::from(TIMEOUT)
            },
            |time| {
                look(d)?;
                std::thread::sleep(time);
                Ok(())
            },
        );
        if !matches!(status, Status::SUCCESS | Status::SUBOPTIMAL_KHR) {
            return Err(status);
        }
        self.outstanding = Some(Outstanding {
            index,
            origin: Origin::Acquisition(number),
        });
        if let Some(trace) = &mut self.trace {
            trace.copy_acquired();
        }
        if self.interrupt == Some(Interrupt::Acquired) && self.copies == 3 {
            return Err(Status::ERROR_OUT_OF_DATE_KHR);
        }
        Ok((index, status == Status::SUBOPTIMAL_KHR))
    }

    fn present(&mut self, state: &State, call: present::Managed<'_>) -> Status {
        let previous = self.resolve(true);
        if !matches!(previous, Status::SUCCESS | Status::SUBOPTIMAL_KHR) {
            return self.reject(call, previous);
        }
        if !call.chain.is_null() || !self.owner.queues.contains(&call.queue) {
            return UNSUPPORTED;
        }
        let job = match self.pool.present(call.image) {
            Ok(job) => job,
            Err(error) => return error,
        };
        let (queue, handle, waits) = (call.queue, call.swapchain, call.waits);
        call.hand_off();
        let (request, suboptimal, _) =
            match self.copy_job(state.acquire, handle, job, waits, &mut |_| Ok(())) {
                Ok(data) => data,
                Err(error) => return error,
            };
        let status = if let Some(worker) = &mut self.worker {
            if let Err(error) = worker.submit(request) {
                return self.stop(error);
            }
            self.handoffs += 1;
            Status::SUCCESS
        } else {
            // SAFETY: the caller still owns its queue and all handles.
            self.record(request.run(|info| unsafe { (state.lower.present)(queue, info) }))
        };
        if status == Status::SUCCESS && (suboptimal || previous == Status::SUBOPTIMAL_KHR) {
            Status::SUBOPTIMAL_KHR
        } else {
            status
        }
    }

    fn copy_lane(&self) -> Lane {
        if self.owner.families.caller {
            Lane::Copy
        } else {
            Lane::Private
        }
    }

    fn copy_job(
        &mut self,
        acquire: vk::PFN_vkAcquireNextImageKHR,
        handle: vk::SwapchainKHR,
        job: Job,
        waits: &[vk::Semaphore],
        look: &mut Look<'_>,
    ) -> Result<(Request, bool, Held)> {
        let (copy, suboptimal) = match self.prepare(
            acquire,
            handle,
            self.resources.sources[job.index() as usize],
            false,
            look,
        ) {
            Ok(ready) => ready,
            Err(error) => return Err(self.release_failed(job, waits, error, vk::Fence::null())),
        };
        let (index, copied) = (copy.index, copy.copied);
        // SAFETY: prepare proved completion and recorded the copy.
        let (result, held) = unsafe { job.copy_held(self.copy_lane(), waits, copy) };
        if result != Status::SUCCESS {
            return Err(self.stop(result));
        }
        let (request, suboptimal) = self.copied(handle, index, copied, suboptimal)?;
        Ok((request, suboptimal, held))
    }

    fn copied(
        &mut self,
        handle: vk::SwapchainKHR,
        index: u32,
        copied: vk::Semaphore,
        suboptimal: bool,
    ) -> Result<(Request, bool)> {
        self.outstanding = Some(Outstanding {
            index,
            origin: Origin::Copy(slot_for(self.copies)),
        });
        self.copies += 1;
        let copied = if let Some(finish) = &self.resources.targets[index as usize].finish {
            let submit = vk::SubmitInfo::default()
                .wait_semaphores(slice::from_ref(&copied))
                .wait_dst_stage_mask(&[vk::PipelineStageFlags::ALL_COMMANDS])
                .command_buffers(slice::from_ref(&finish.command))
                .signal_semaphores(slice::from_ref(&finish.ready));
            // SAFETY: this acquired image owns the command and both binaries through retirement.
            let status = crate::transport::retry_allocation(|| unsafe {
                self.owner
                    .private
                    .submit_transition(self.owner.device.fp_v1_0().queue_submit, &submit)
            });
            if status != Status::SUCCESS {
                return Err(self.stop(status));
            }
            finish.ready
        } else {
            copied
        };
        if self.interrupt == Some(Interrupt::Copied) && self.copies == 4 {
            return Err(self.stop(Status::ERROR_OUT_OF_DATE_KHR));
        }
        let request = Request {
            handle,
            index,
            copied,
            interrupt: if self.copies == 4 {
                self.interrupt
            } else {
                None
            },
            fence: self.resources.targets[index as usize].presented,
            metadata: Default::default(),
        };
        Ok((request, suboptimal))
    }

    fn record(&mut self, reply: Reply) -> Status {
        if reply.enqueued() {
            let image = self.outstanding.take().expect("one acquired lower image");
            self.resources.targets[image.index as usize].pending = true;
        } else if let Reply::Rejected { drain, .. } = &reply {
            if *drain == Status::SUCCESS {
                let image = self.outstanding.expect("rejected lower image");
                self.drain_fence = Some(self.resources.targets[image.index as usize].presented);
            } else {
                log!("framegen-vulkan: rejected wait drain failed {drain:?}");
            }
        }
        match reply.status() {
            // Only this output is lost to a full queue.
            status @ (Status::SUCCESS | Status::SUBOPTIMAL_KHR | output::TIMING_QUEUE_FULL) => {
                status
            }
            error => self.stop(error),
        }
    }

    fn resolve(&mut self, block: bool) -> Status {
        if let Some(error) = self.failure {
            return error;
        }
        let Some(worker) = &mut self.worker else {
            return Status::SUCCESS;
        };
        match worker.receive(block) {
            Ok(Some(reply)) => self.record(reply),
            Ok(None) if worker.pending() => Status::NOT_READY,
            Ok(None) => Status::SUCCESS,
            Err(error) => self.stop(error),
        }
    }

    fn flush(&mut self, device: bool) {
        if self.pending() {
            if device {
                self.device_drains += 1;
            } else {
                self.queue_drains += 1;
            }
            let _ = self.complete(u64::MAX);
        }
    }

    fn join(&mut self) -> Result<()> {
        let _ = self.resolve(true);
        let unknown = self.pending();
        drop(self.worker.take());
        if unknown {
            return Err(FAILED);
        }
        Ok(())
    }

    fn stop(&mut self, error: Status) -> Status {
        let error = ended(error);
        self.owner.health.observe(error);
        self.failure = Some(error);
        self.pool.report(error);
        error
    }
}

/// What ends a swapchain. A present that returned a wait of our own that ran
/// out would look like a success to many games.
fn ended(error: Status) -> Status {
    match error {
        Status::TIMEOUT | Status::NOT_READY => Status::ERROR_OUT_OF_DATE_KHR,
        other => other,
    }
}

impl Direct {
    fn pending(&self) -> bool {
        self.worker.as_ref().is_some_and(Worker::pending)
    }
    fn complete(&mut self, timeout: u64) -> Status {
        let status = self.resolve(timeout != 0);
        if status == Status::SUBOPTIMAL_KHR {
            // An idle drain or a timed-out acquisition must not discard the
            // notification. The image ring consumes it only on success.
            self.pool.report(status);
            Status::SUCCESS
        } else {
            status
        }
    }
}
