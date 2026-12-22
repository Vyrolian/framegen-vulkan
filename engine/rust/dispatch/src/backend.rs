// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Attached SDR provider. Only the probe loads a local adapter.
use crate::loader::SetDeviceData;
use ash::vk::{self, Result as Status};
use fgvk_policy::Plan;
use libloading::Library;
use std::{ffi::c_void, mem, path::Path, ptr, sync::Arc};

type Handle = *mut c_void;
type Open = unsafe extern "C" fn(*const Attach, *mut Handle) -> Status;
type Schedule = unsafe extern "C" fn(Handle, vk::Queue, *const f32, u32, u32) -> Status;
type Operation = unsafe extern "C" fn(Handle) -> Status;

#[repr(C)]
pub struct Attach {
    pub size: u32,
    pub family: u32,
    pub instance: vk::Instance,
    pub physical: vk::PhysicalDevice,
    pub device: vk::Device,
    pub instance_proc: vk::PFN_vkGetInstanceProcAddr,
    pub device_proc: vk::PFN_vkGetDeviceProcAddr,
    pub set_data: Option<SetDeviceData>,
    pub sources: [vk::Image; 2],
    pub destinations: [vk::Image; 12],
    pub timeline: vk::Semaphore,
    pub extent: vk::Extent2D,
    pub capacity: u32,
    pub sets: u32,
    pub flow: f32,
    pub performance: u32,
}

pub struct Provider {
    open: Open,
    schedule: Schedule,
    abandon: Operation,
    ready: Operation,
    close: Operation,
    _library: Library,
}

impl Provider {
    /// # Safety
    /// The absolute path must name a trusted adapter implementing the v1 ABI.
    pub unsafe fn load(path: &Path) -> Result<Self, libloading::Error> {
        assert!(path.is_absolute());
        // SAFETY: the caller certifies the adapter and signatures. Resolve every
        // entry point before creating any live contexts.
        unsafe {
            let library = Library::new(path)?;
            Ok(Self {
                open: *library.get(b"fgvk_attach_v1")?,
                schedule: *library.get(b"fgvk_schedule_v1")?,
                abandon: *library.get(b"fgvk_abandon_v1")?,
                ready: *library.get(b"fgvk_ready_v1")?,
                close: *library.get(b"fgvk_close_v1")?,
                _library: library,
            })
        }
    }

    /// # Safety
    /// Supply matching device handles, resolvers, queue family, SDR exchange
    /// images and a zero timeline. Keep all alive through close after idle.
    pub unsafe fn attach(self: &Arc<Self>, info: &Attach) -> Result<Context, Status> {
        let mut handle = ptr::null_mut();
        // SAFETY: caller upholds the borrowed resource contract.
        unsafe { (self.open)(info, &mut handle) }.result()?;
        if handle.is_null() {
            return Err(Status::ERROR_INITIALIZATION_FAILED);
        }
        Ok(Context {
            provider: self.clone(),
            handle,
            cursor: Cursor::default(),
        })
    }
}

#[derive(Default)]
struct Cursor {
    released: u64,
    slot: usize,
}

impl Cursor {
    fn source(&self) -> Option<(usize, u64)> {
        Some((self.slot, self.released.checked_add(1)?))
    }

    fn advance(&self, plan: Option<Plan>) -> Option<Self> {
        let (_, source) = self.source()?;
        let signals = plan.map_or(0, |p| p.samples().len().max(1) as u64);
        Some(Self {
            released: source.checked_add(signals)?,
            slot: self.slot ^ 1,
        })
    }
}

#[must_use = "explicitly close after proving GPU completion"]
pub struct Context {
    provider: Arc<Provider>,
    handle: Handle,
    cursor: Cursor,
}

// SAFETY: v1 contexts are transferable under exclusive ownership. Scheduling
// establishes a new queue scope on the calling thread for each invocation.
unsafe impl Send for Context {}

impl Context {
    /// Reserve enough timeline space for the largest possible batch before
    /// permitting a source submission.
    pub fn source(&self) -> Option<(usize, u64)> {
        self.cursor.released.checked_add(5)?;
        self.cursor.source()
    }

    /// # Safety
    /// Hold exclusive access to this device queue. Signal the current source
    /// exactly once, and retire all previous reads of this set before reuse.
    pub unsafe fn schedule(
        &mut self,
        queue: vk::Queue,
        plan: Plan,
        set: u32,
    ) -> Result<u64, Status> {
        let next = self
            .cursor
            .advance(Some(plan))
            .ok_or(Status::ERROR_UNKNOWN)?;
        let samples = plan.samples();
        // SAFETY: timestamps are borrowed only during this synchronous call.
        unsafe {
            (self.provider.schedule)(
                self.handle,
                queue,
                samples.as_ptr(),
                samples.len() as u32,
                set,
            )
        }
        .result()?;
        self.cursor = next;
        Ok(self.cursor.released)
    }

    /// # Safety
    /// Only after a source submission and schedule rejection with no GPU batch.
    pub unsafe fn abandon(&mut self) -> Result<u64, Status> {
        let next = self.cursor.advance(None).ok_or(Status::ERROR_UNKNOWN)?;
        // SAFETY: the caller established the failure point.
        unsafe { (self.provider.abandon)(self.handle) }.result()?;
        self.cursor = next;
        Ok(self.cursor.released)
    }

    pub fn ready(&self) -> Result<bool, Status> {
        // SAFETY: the context cannot be shared across threads or scheduled while borrowed.
        match unsafe { (self.provider.ready)(self.handle) } {
            Status::SUCCESS => Ok(true),
            Status::NOT_READY => Ok(false),
            error => Err(error),
        }
    }

    /// # Safety
    /// Wait for completion of all work using this context first.
    pub unsafe fn close(self) -> Result<(), Status> {
        // SAFETY: the caller has established completion. Consumes the handle.
        unsafe { (self.provider.close)(self.handle) }.result()
    }
}

impl Attach {
    pub const SIZE: u32 = mem::size_of::<Self>() as u32;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_rejection_and_full_batch_use_distinct_releases() {
        let mut cursor = Cursor::default();
        assert_eq!(cursor.source(), Some((0, 1)));
        cursor = cursor.advance(Some(Plan::default())).unwrap();
        assert_eq!(cursor.source(), Some((1, 3)));
        cursor = cursor.advance(None).unwrap();
        assert_eq!(cursor.source(), Some((0, 4)));
        cursor = cursor.advance(Some(Plan::fixed(4).unwrap())).unwrap();
        assert_eq!(cursor.source(), Some((1, 9)));
        cursor.released = u64::MAX - 4;
        assert!(cursor.advance(Some(Plan::fixed(4).unwrap())).is_none());
        cursor.released = u64::MAX;
        assert!(cursor.advance(None).is_none());
    }
}
