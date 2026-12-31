// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Attached provider for Lossless Scaling and optical flow.
use crate::loader::SetDeviceData;
use ash::vk::{self, Result as Status};
use fgvk_backend::{
    flow,
    lossless::{self, Model, Quality},
    Exchange,
};
use fgvk_policy::Plan;
use std::{mem, path::Path, ptr};
mod native;

pub use fgvk_backend::{
    flow::{Lanes, Support},
    DirectOutput, Encoding,
};

pub struct Attach {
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
    /// An alternative format for Sleet's two sampled HDR10 inputs only.
    pub packed_sources: Option<vk::Format>,
    /// All destinations are writable A2B10G10R10 views.
    pub packed_output: bool,
    /// Feature enabled on the borrowed device, independent of profile intent.
    pub shader_float16: bool,
    pub allow_fp16: bool,
    pub algorithm: Algorithm<'a>,
    /// See `Exchange::converted`.
    pub converted: &'a [vk::Image],
}

impl Options<'_> {
    /// Reject what no provider can open before any I/O.
    fn check(&self) -> Result<(), Status> {
        if self.allow_fp16 && !self.shader_float16 {
            return Err(Status::ERROR_FEATURE_NOT_PRESENT);
        }
        if self.packed_output
            && (self.encoding != Encoding::Hdr10Pq
                || (matches!(self.algorithm, Algorithm::OpticalFlow { .. })
                    && self.packed_sources != Some(vk::Format::A2B10G10R10_UNORM_PACK32))
                || !self.converted.is_empty())
        {
            return Err(Status::ERROR_FORMAT_NOT_SUPPORTED);
        }
        if let Algorithm::Lossless(path) = self.algorithm {
            if self.packed_sources.is_some() {
                return Err(Status::ERROR_FORMAT_NOT_SUPPORTED);
            }
            let bytes = path.as_os_str().as_encoded_bytes();
            if bytes.is_empty() || bytes.contains(&0) {
                return Err(Status::ERROR_INITIALIZATION_FAILED);
            }
        }
        Ok(())
    }
}

/// # Safety
/// Supply matching device handles, resolvers, synchronized queue and family, exchange images
/// in `options.encoding.format()` and a zero timeline. When `packed_sources`
/// is set, both sources use that format and support filtered sampling.
/// With packed_output, all destinations are A2B10G10R10 UNORM storage
/// images. Lossless keeps its RGBA16F sources even then.
/// Set shader_float16 only if enabled at device creation. Keep resources live through close
/// after GPU completion. Any DLL path is needed only during this call.
pub unsafe fn attach(info: &Attach, options: Options<'_>) -> Result<Context, Status> {
    // SAFETY: forwarded from the caller.
    unsafe { attach_direct(info, options, &[]) }
}

/// Attach with optional direct destinations in swapchain enumeration order.
/// Lossless can draw directly only with packed HDR10 output.
///
/// # Safety
/// The contract of `attach` applies. Direct images must remain live until
/// this context closes. Without conversion they require STORAGE usage and
/// the same format as private destinations. With conversion, the usual blit into
/// their format must be supported. The queue must be allowed to write them.
pub unsafe fn attach_direct(
    info: &Attach,
    options: Options<'_>,
    direct: &[vk::Image],
) -> Result<Context, Status> {
    // SAFETY: forwarded from the caller.
    let provider = unsafe { native::open(info, options, direct) }?;
    Ok(Context {
        provider: Box::new(provider),
        cursor: Cursor::default(),
    })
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
    provider: Box<fgvk_backend::Context>,
    cursor: Cursor,
}

// SAFETY: the context is transferable under exclusive ownership. Scheduling
// establishes a new queue scope on the calling thread for each invocation.
unsafe impl Send for Context {}

impl Context {
    pub fn supports_direct(&self) -> bool {
        self.provider.supports_direct()
    }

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
        // SAFETY: ordinary exchange destinations only.
        unsafe { self.schedule_direct(queue, plan, set, None, None, None) }
    }

    /// # Safety
    /// The contract of `schedule` applies. An optional first destination
    /// must be acquired, with its matching acquire semaphore and an idle
    /// presentation semaphore, both binary. Timestamp commands must
    /// satisfy the backend's first and final output recording contract.
    pub unsafe fn schedule_direct(
        &mut self,
        queue: vk::Queue,
        plan: Plan,
        set: u32,
        first: Option<DirectOutput>,
        stamp: Option<vk::CommandBuffer>,
        last_stamp: Option<vk::CommandBuffer>,
    ) -> Result<u64, Status> {
        let next = self
            .cursor
            .advance(Some(plan))
            .ok_or(Status::ERROR_UNKNOWN)?;
        let samples = plan.samples();
        // SAFETY: forwarded from the caller.
        let released = unsafe {
            self.provider
                .schedule_direct(queue, samples, set as usize, first, stamp, last_stamp)
        }
        .map_err(native::report)?;
        debug_assert_eq!(released, next.released);
        self.cursor = next;
        Ok(self.cursor.released)
    }

    /// # Safety
    /// Only after a source submission and failed schedule. The provider
    /// refuses a partial batch. Retire on error without further scheduling.
    pub unsafe fn abandon(&mut self) -> Result<u64, Status> {
        let next = self.cursor.advance(None).ok_or(Status::ERROR_UNKNOWN)?;
        self.provider.abandon().map_err(native::report)?;
        self.cursor = next;
        Ok(self.cursor.released)
    }

    pub fn ready(&self) -> Result<bool, Status> {
        self.provider.ready().map_err(native::report)
    }

    /// Wait for all submitted work. The provider keeps its objects if this
    /// does not prove completion.
    pub fn drain(&mut self, budget: std::time::Duration) -> Result<(), Status> {
        match self.provider.drain(budget) {
            Ok(true) => Ok(()),
            Ok(false) => Err(Status::TIMEOUT),
            Err(error) => Err(error.status),
        }
    }

    /// # Safety
    /// Wait for completion of all work using this context first.
    pub unsafe fn close(self) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONTROL: Options<'static> = Options {
        encoding: Encoding::Sdr8,
        packed_sources: None,
        packed_output: false,
        shader_float16: false,
        allow_fp16: false,
        algorithm: Algorithm::OpticalFlow {
            support: Support::PLAIN,
        },
        converted: &[],
    };

    #[test]
    fn packed_lossless_requires_hdr10_and_no_conversion_or_packed_sources() {
        let packed = Options {
            algorithm: Algorithm::Lossless(Path::new("Lossless.dll")),
            encoding: Encoding::Hdr10Pq,
            packed_output: true,
            ..CONTROL
        };
        assert_eq!(packed.check(), Ok(()));
        let converted = [vk::Image::null()];
        for invalid in [
            Options {
                encoding: Encoding::Sdr8,
                ..packed
            },
            Options {
                converted: &converted,
                ..packed
            },
            Options {
                packed_sources: Some(vk::Format::A2B10G10R10_UNORM_PACK32),
                ..packed
            },
            Options {
                algorithm: CONTROL.algorithm,
                ..packed
            },
        ] {
            assert_eq!(invalid.check(), Err(Status::ERROR_FORMAT_NOT_SUPPORTED));
        }
    }

    #[test]
    fn packed_sources_never_reach_the_dll_model() {
        let options = Options {
            encoding: Encoding::Hdr10Pq,
            algorithm: Algorithm::Lossless(Path::new("Lossless.dll")),
            packed_sources: Some(vk::Format::A2B10G10R10_UNORM_PACK32),
            ..CONTROL
        };
        assert_eq!(options.check(), Err(Status::ERROR_FORMAT_NOT_SUPPORTED));
    }

    #[test]
    fn color_formats_are_independent_of_shader_precision() {
        for encoding in [
            Encoding::Sdr8,
            Encoding::SdrHighPrecision,
            Encoding::ScRgbLinear,
            Encoding::Hdr10Pq,
        ] {
            let format = if encoding == Encoding::Sdr8 {
                vk::Format::R8G8B8A8_UNORM
            } else {
                vk::Format::R16G16B16A16_SFLOAT
            };
            assert_eq!(encoding.format(), format);
            for (shader_float16, allow_fp16) in [(false, false), (true, false), (true, true)] {
                let options = Options {
                    encoding,
                    shader_float16,
                    allow_fp16,
                    ..CONTROL
                };
                assert_eq!(options.check(), Ok(()));
            }
        }
        let unsupported = Options {
            allow_fp16: true,
            ..CONTROL
        };
        assert_eq!(unsupported.check(), Err(Status::ERROR_FEATURE_NOT_PRESENT));
    }

    #[test]
    fn a_lossless_path_may_have_any_bytes_except_nul() {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt};
        for invalid in ["", "truncated\0name"] {
            let options = Options {
                algorithm: Algorithm::Lossless(Path::new(invalid)),
                ..CONTROL
            };
            assert_eq!(options.check(), Err(Status::ERROR_INITIALIZATION_FAILED));
        }
        let path = Path::new(OsStr::from_bytes(b"/game/\xff/selected.dll"));
        let options = Options {
            algorithm: Algorithm::Lossless(path),
            ..CONTROL
        };
        assert_eq!(options.check(), Ok(()));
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
