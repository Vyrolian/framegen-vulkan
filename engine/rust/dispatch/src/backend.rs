// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Attached provider. Lossless Scaling and optical flow run in Rust.
//! Diagnostics can load the legacy C++ backend to compare both.
use crate::loader::SetDeviceData;
use ash::vk::{self, Result as Status};
use fgvk_backend::{
    flow,
    lossless::{self, Model, Quality},
    Exchange,
};
use fgvk_policy::Plan;
use libloading::Library;
use std::{ffi::c_void, io::Write, mem, path::Path, ptr, sync::Arc};
mod native;

pub use fgvk_backend::{
    flow::{Lanes, Support},
    Encoding,
};

type Handle = *mut c_void;
type Open = unsafe extern "C" fn(*const Attach, *const Parameters, *mut Handle) -> Status;
type Schedule = unsafe extern "C" fn(Handle, vk::Queue, *const f32, u32, u32) -> Status;
type Operation = unsafe extern "C" fn(Handle) -> Status;

#[repr(C)]
pub struct Attach {
    pub size: u32,
    pub family: u32,
    pub queue: vk::Queue,
    pub instance: vk::Instance,
    pub physical: vk::PhysicalDevice,
    pub device: vk::Device,
    pub instance_proc: vk::PFN_vkGetInstanceProcAddr,
    pub device_proc: vk::PFN_vkGetDeviceProcAddr,
    pub set_data: Option<SetDeviceData>,
    pub sources: [vk::Image; 2],
    pub destinations: [vk::Image; 16],
    pub timeline: vk::Semaphore,
    pub extent: vk::Extent2D,
    pub capacity: u32,
    pub sets: u32,
    pub flow: f32,
    pub performance: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Algorithm<'a> {
    /// The device has been provisioned with what the support says.
    OpticalFlow {
        support: Support,
    },
    Lossless(&'a Path),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Options<'a> {
    pub encoding: Encoding,
    /// Feature enabled on the borrowed device, independent of profile intent.
    pub shader_float16: bool,
    pub allow_fp16: bool,
    pub algorithm: Algorithm<'a>,
    /// See `Exchange::converted`. The C++ adapter cannot do this.
    pub converted: &'a [vk::Image],
}

#[repr(C)]
struct Parameters {
    size: u32,
    encoding: u32,
    shader_float16: u32,
    allow_fp16: u32,
    algorithm: u32,
    dll: *const u8,
    dll_size: usize,
}

impl Options<'_> {
    // The byte range is borrowed for the synchronous open call only. Preserve
    // Linux filenames byte for byte and reject interior NULs before any I/O.
    fn parameters(self) -> Result<Parameters, Status> {
        if self.allow_fp16 && !self.shader_float16 {
            return Err(Status::ERROR_FEATURE_NOT_PRESENT);
        }
        let (algorithm, dll, dll_size) = match self.algorithm {
            Algorithm::OpticalFlow { .. } => (2, ptr::null(), 0),
            Algorithm::Lossless(path) => {
                let bytes = path.as_os_str().as_encoded_bytes();
                if bytes.is_empty() || bytes.contains(&0) {
                    return Err(Status::ERROR_INITIALIZATION_FAILED);
                }
                (1, bytes.as_ptr(), bytes.len())
            }
        };
        Ok(Parameters {
            size: mem::size_of::<Parameters>() as u32,
            encoding: self.encoding as u32,
            shader_float16: self.shader_float16.into(),
            allow_fp16: self.allow_fp16.into(),
            algorithm,
            dll,
            dll_size,
        })
    }
}

/// The legacy C++ backend behind its v2 ABI.
struct Bridge {
    open: Open,
    schedule: Schedule,
    abandon: Operation,
    ready: Operation,
    close: Operation,
    _library: Library,
}

#[derive(Default)]
pub struct Provider {
    /// Only diagnostics set one.
    bridge: Option<Arc<Bridge>>,
}

impl Provider {
    /// # Safety
    /// The absolute path must name a trusted adapter implementing the v2 ABI.
    pub unsafe fn load(path: &Path) -> Result<Self, libloading::Error> {
        assert!(path.is_absolute());
        // SAFETY: the caller certifies the adapter and signatures. Resolve every
        // entry point before creating any live contexts.
        unsafe {
            let library = Library::new(path)?;
            let bridge = Bridge {
                open: *library.get(b"fgvk_attach_v2")?,
                schedule: *library.get(b"fgvk_schedule_v2")?,
                abandon: *library.get(b"fgvk_abandon_v2")?,
                ready: *library.get(b"fgvk_ready_v2")?,
                close: *library.get(b"fgvk_close_v2")?,
                _library: library,
            };
            Ok(Self {
                bridge: Some(Arc::new(bridge)),
            })
        }
    }

    /// # Safety
    /// Supply matching device handles, resolvers, synchronized queue and family, SDR exchange
    /// images and a zero timeline. Keep all alive through close after idle.
    pub unsafe fn attach(self: &Arc<Self>, info: &Attach) -> Result<Context, Status> {
        let options = Options {
            encoding: Encoding::Sdr8,
            shader_float16: false,
            allow_fp16: false,
            algorithm: Algorithm::OpticalFlow {
                support: Support::PLAIN,
            },
            converted: &[],
        };
        // SAFETY: the controlled SDR diagnostic requires no optional features.
        unsafe { self.attach_with(info, options) }
    }

    /// # Safety
    /// Supply matching device handles, resolvers, synchronized queue and family, exchange images
    /// in `options.encoding.format()` and a zero timeline. Set shader_float16
    /// only if enabled at device creation. Keep resources live through close
    /// after GPU completion. Any DLL path is needed only during this call.
    pub unsafe fn attach_with(
        self: &Arc<Self>,
        info: &Attach,
        options: Options<'_>,
    ) -> Result<Context, Status> {
        // SAFETY: both implementations have the same contract.
        unsafe {
            match native::open(info, options)? {
                Some(context) => Ok(Context {
                    inner: Inner::Native(Box::new(context)),
                    cursor: Cursor::default(),
                }),
                None => self.attach_bridge(info, options),
            }
        }
    }

    /// The C++ adapter, whichever algorithm is selected.
    ///
    /// # Safety
    /// The contract of attach_with.
    pub unsafe fn attach_bridge(
        self: &Arc<Self>,
        info: &Attach,
        options: Options<'_>,
    ) -> Result<Context, Status> {
        let bridge = self.bridge.as_ref();
        let bridge = bridge.ok_or(Status::ERROR_FEATURE_NOT_PRESENT)?;
        if !options.converted.is_empty() {
            return Err(Status::ERROR_FEATURE_NOT_PRESENT);
        }
        let parameters = options.parameters()?;
        let mut handle = ptr::null_mut();
        // SAFETY: caller upholds the borrowed resource contract and the DLL
        // byte range remains live until the adapter has copied it.
        unsafe { (bridge.open)(info, &parameters, &mut handle) }.result()?;
        if handle.is_null() {
            return Err(Status::ERROR_INITIALIZATION_FAILED);
        }
        Ok(Context {
            inner: Inner::Bridge(bridge.clone(), handle),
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

enum Inner {
    Native(Box<fgvk_backend::Context>),
    Bridge(Arc<Bridge>, Handle),
}

#[must_use = "explicitly close after proving GPU completion"]
pub struct Context {
    inner: Inner,
    cursor: Cursor,
}

// SAFETY: both kinds of context are transferable under exclusive ownership. Scheduling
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
        // SAFETY: the caller's contract covers both. Timestamps are borrowed
        // only during this synchronous call.
        unsafe {
            match &mut self.inner {
                Inner::Native(context) => {
                    let released = context
                        .schedule(queue, samples, set as usize)
                        .map_err(native::report)?;
                    debug_assert_eq!(released, next.released);
                }
                Inner::Bridge(provider, handle) => {
                    (provider.schedule)(*handle, queue, samples.as_ptr(), samples.len() as u32, set)
                        .result()?
                }
            }
        }
        self.cursor = next;
        Ok(self.cursor.released)
    }

    /// # Safety
    /// Only after a source submission and failed schedule. The provider
    /// refuses a partial batch. Retire on error without further scheduling.
    pub unsafe fn abandon(&mut self) -> Result<u64, Status> {
        let next = self.cursor.advance(None).ok_or(Status::ERROR_UNKNOWN)?;
        match &mut self.inner {
            Inner::Native(context) => drop(context.abandon().map_err(native::report)?),
            // SAFETY: only the adapter can authorize consuming this source.
            Inner::Bridge(provider, handle) => unsafe { (provider.abandon)(*handle) }.result()?,
        }
        self.cursor = next;
        Ok(self.cursor.released)
    }

    pub fn ready(&self) -> Result<bool, Status> {
        match &self.inner {
            Inner::Native(context) => context.ready().map_err(native::report),
            // SAFETY: the context cannot be shared across threads or scheduled while borrowed.
            Inner::Bridge(provider, handle) => match unsafe { (provider.ready)(*handle) } {
                Status::SUCCESS => Ok(true),
                Status::NOT_READY => Ok(false),
                error => Err(error),
            },
        }
    }

    /// # Safety
    /// Wait for completion of all work using this context first.
    pub unsafe fn close(self) -> Result<(), Status> {
        match self.inner {
            Inner::Native(context) => {
                drop(context);
                Ok(())
            }
            // SAFETY: the caller has established completion. Consumes the handle.
            Inner::Bridge(provider, handle) => unsafe { (provider.close)(handle) }.result(),
        }
    }
}

impl Attach {
    pub const SIZE: u32 = mem::size_of::<Self>() as u32;
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONTROL: Options<'static> = Options {
        encoding: Encoding::Sdr8,
        shader_float16: false,
        allow_fp16: false,
        algorithm: Algorithm::OpticalFlow {
            support: Support::PLAIN,
        },
        converted: &[],
    };

    #[test]
    fn color_tags_and_formats_are_independent_of_shader_precision() {
        for (encoding, tag) in [
            (Encoding::Sdr8, 0),
            (Encoding::SdrHighPrecision, 1),
            (Encoding::ScRgbLinear, 2),
            (Encoding::Hdr10Pq, 3),
        ] {
            let format = if tag == 0 {
                vk::Format::R8G8B8A8_UNORM
            } else {
                vk::Format::R16G16B16A16_SFLOAT
            };
            assert_eq!(encoding.format(), format);
            for (shader_float16, allow_fp16) in [(false, false), (true, false), (true, true)] {
                let p = Options {
                    encoding,
                    shader_float16,
                    allow_fp16,
                    ..CONTROL
                }
                .parameters()
                .unwrap();
                assert_eq!((p.encoding, p.algorithm), (tag, 2));
                assert_eq!(
                    (p.shader_float16, p.allow_fp16),
                    (shader_float16.into(), allow_fp16.into())
                );
                assert!(p.dll.is_null() && p.dll_size == 0);
            }
        }
        assert!(matches!(
            Options {
                allow_fp16: true,
                ..CONTROL
            }
            .parameters(),
            Err(Status::ERROR_FEATURE_NOT_PRESENT)
        ));
    }

    #[test]
    fn explicit_lossless_path_is_a_byte_range_and_cannot_select_builtin() {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt};
        for invalid in ["", "truncated\0name"] {
            let options = Options {
                algorithm: Algorithm::Lossless(Path::new(invalid)),
                ..CONTROL
            };
            assert!(matches!(
                options.parameters(),
                Err(Status::ERROR_INITIALIZATION_FAILED)
            ));
        }
        let bytes = b"/game/\xff/selected.dll";
        let path = Path::new(OsStr::from_bytes(bytes));
        let p = Options {
            algorithm: Algorithm::Lossless(path),
            ..CONTROL
        }
        .parameters()
        .unwrap();
        assert_eq!(p.algorithm, 1);
        assert_eq!((p.dll, p.dll_size), (bytes.as_ptr(), bytes.len()));
    }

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
