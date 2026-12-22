// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Private swapchain diagnostic. Three copy slots, with a
//! separate presentation fence and binary wait per lower image.
mod batch;
mod entry;
pub(super) use entry::Route;
mod factory;
pub(super) use factory::Factory;
mod generation;
mod gpu;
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
mod support;
mod timing;
mod transfers;
use super::{State, FAILED};
use crate::layer::dmabuf;
use crate::{
    acquire::Deferred,
    copy,
    images::Lane,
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
    io::Write,
    slice,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};

type Result<T> = std::result::Result<T, Status>;
const UNSUPPORTED: Status = Status::ERROR_FEATURE_NOT_PRESENT;
// VK_KHR_present_id2 and VK_KHR_present_wait2 postdate ash 0.38.
const PRESENT_ID2: u32 = 0x40;
const PRESENT_WAIT2: u32 = 0x80;
const PRESENT_TIMING: u32 = 0x200;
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
    ProviderSubmit(u32),
}

pub(super) struct Direct {
    trace: Option<crate::layer::surface::Trace>,
    sampler: Option<crate::layer::surface::Sampler>,
    owner: Arc<Factory>,
    pool: Arc<Pool>,
    resources: Storage,
    registration: Registration,
    worker: Option<Worker>,
    handoffs: u64,
    queue_drains: u64,
    device_drains: u64,
    extent: vk::Extent2D,
    outstanding: Option<(usize, u32)>,
    // No accepted copy waits on the outstanding acquisition yet.
    unconsumed: bool,
    drain_fence: Option<vk::Fence>,
    interrupt: Option<Interrupt>,
    modes: Vec<vk::PresentModeKHR>,
    id2: bool,
    timing: bool,
    copies: u64,
    drained: u64,
    completed: u64,
    failure: Option<Status>,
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
        direct: Option<(&dmabuf::Output, bool)>,
    ) -> Reply {
        if let Some((output, tearing)) = direct {
            let frame = dmabuf::Frame {
                index: self.index,
                copied: self.copied,
                fence: self.fence,
                id: self.metadata.id(),
                tearing,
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
            |info| unsafe { queue.present(present, info, releases.swapchain()) },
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
            if let (Some(gpu), Some(trace)) = (&mut self.resources.gpu, &self.trace) {
                gpu.collect(d, self.drained, trace);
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
    ) -> Result<(CopyTarget, bool)> {
        self.recycle()?;
        let slot = slot_for(self.copies);
        let d = &self.owner.device;
        let r = &mut self.resources.slots[slot];
        r.generated = generated;
        // SAFETY: unused slots start with unsignaled fences. Reuse requires
        // the recycling above. Lower indices own their presentation waits.
        unsafe {
            let mut index = 0;
            let mixed = self.resources.transfer.is_some();
            let access = self.pool.swapchain();
            let begun = std::time::Instant::now();
            // Poll without a timeout. The application's own commands on this
            // swapchain wait for each attempt.
            let status = transfers::poll(
                || {
                    if let Some(output) = &self.resources.direct {
                        return output.acquire(r.acquired, &mut index);
                    }
                    if !mixed {
                        return access.with(|| {
                            acquire(d.handle(), handle, 0, r.acquired, r.ready, &mut index)
                        });
                    }
                    // As in tryAcquireLowerLocked, without a fence. Rollback
                    // drains the semaphore at retirement.
                    let none = vk::Fence::null();
                    self.owner
                        .private
                        .schedule(|_| {
                            Ok(access.with(|| {
                                acquire(d.handle(), handle, 0, r.acquired, none, &mut index)
                            }))
                        })
                        .unwrap_or_else(|error| error)
                },
                || {
                    self.resources.stopping.load(Ordering::Acquire)
                        || !mixed && begun.elapsed().as_nanos() >= u128::from(TIMEOUT)
                },
                std::thread::sleep,
            );
            if !matches!(status, Status::SUCCESS | Status::SUBOPTIMAL_KHR) {
                return Err(status);
            }
            self.outstanding = Some((slot, index));
            self.unconsumed = true;
            if let Some(trace) = &mut self.trace {
                trace.copy_acquired();
            }
            if self.interrupt == Some(Interrupt::Acquired) && self.copies == 3 {
                return Err(Status::ERROR_OUT_OF_DATE_KHR);
            }
            let target = self
                .resources
                .targets
                .get_mut(index as usize)
                .ok_or(FAILED)?;
            if target.pending {
                d.wait_for_fences(&[target.presented], true, TIMEOUT)?;
                d.reset_fences(&[target.presented])?;
                target.pending = false;
                self.completed += 1;
            }
            let record = |cmd, readback: Option<&readback::Readback>| -> Result<()> {
                d.begin_command_buffer(
                    cmd,
                    &vk::CommandBufferBeginInfo::default().flags(if mixed {
                        vk::CommandBufferUsageFlags::empty()
                    } else {
                        vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT
                    }),
                )?;
                if let Some(gpu) = &self.resources.gpu {
                    gpu.begin(d, cmd, slot, generated);
                }
                copy::transfer(
                    d,
                    cmd,
                    source,
                    target.image,
                    self.extent,
                    if self.resources.direct.is_some() {
                        copy::Destination::Foreign(self.owner.family)
                    } else if readback.is_some() {
                        copy::Destination::Readback
                    } else {
                        copy::Destination::Present
                    },
                    copy::Method::output(self.resources.transfer.as_ref(), generated),
                );
                if let Some(gpu) = &self.resources.gpu {
                    gpu.end(d, cmd, slot);
                }
                if let Some(readback) = readback {
                    readback.record(d, cmd, target.image);
                }
                d.end_command_buffer(cmd)?;
                Ok(())
            };
            let command = if mixed {
                r.transfer_command(
                    &self.owner,
                    self.resources.epoch,
                    source,
                    target.image,
                    |cmd| record(cmd, None),
                )?
            } else {
                record(r.command, r.readback.as_ref())?;
                r.command
            };
            Ok((
                CopyTarget {
                    index,
                    command,
                    fence: r.copy,
                    acquired: r.acquired,
                    copied: target.copied,
                },
                status == Status::SUBOPTIMAL_KHR,
            ))
        }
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
        let (request, suboptimal) = match self.copy_job(state.acquire, handle, job, waits) {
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
        if self.resources.transfer.is_some() {
            Lane::Compute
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
    ) -> Result<(Request, bool)> {
        let (copy, suboptimal) = match self.prepare(
            acquire,
            handle,
            self.resources.sources[job.index() as usize],
            false,
        ) {
            Ok(ready) => ready,
            Err(error) => return Err(self.release_failed(job, waits, error, vk::Fence::null())),
        };
        let (index, copied) = (copy.index, copy.copied);
        // SAFETY: prepare proved completion and recorded the copy.
        let result = unsafe { job.copy(self.copy_lane(), waits, copy) };
        if result != Status::SUCCESS {
            return Err(self.stop(result));
        }
        self.copied(handle, index, copied, suboptimal)
    }

    fn copied(
        &mut self,
        handle: vk::SwapchainKHR,
        index: u32,
        copied: vk::Semaphore,
        suboptimal: bool,
    ) -> Result<(Request, bool)> {
        self.copies += 1;
        self.unconsumed = false;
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
            let (_, index) = self.outstanding.take().expect("one acquired lower image");
            self.resources.targets[index as usize].pending = true;
        } else if let Reply::Rejected { drain, .. } = &reply {
            if *drain == Status::SUCCESS {
                let (_, index) = self.outstanding.expect("rejected lower image");
                self.drain_fence = Some(self.resources.targets[index as usize].presented);
            } else {
                let _ = writeln!(
                    std::io::stderr(),
                    "framegen-vulkan: rejected wait drain failed {drain:?}"
                );
            }
        }
        match reply.status() {
            status @ (Status::SUCCESS | Status::SUBOPTIMAL_KHR) => status,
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
        let error = match error {
            Status::TIMEOUT | Status::NOT_READY => Status::ERROR_OUT_OF_DATE_KHR,
            other => other,
        };
        self.owner.health.observe(error);
        self.failure = Some(error);
        self.pool.report(error);
        error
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
