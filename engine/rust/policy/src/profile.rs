// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Policy projection after the configuration owner validates and matches a
//! profile. Names, paths and GPU identifiers borrow the owner's snapshots.
mod transition;
use crate::Plan;
pub use transition::{Drain, Edit, Handoff, Runtime};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Multiplier {
    Two = 2,
    Three,
    Four,
    Five,
}

/// How finished frames reach the window system.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Output {
    /// Compute queue presentation, then DMA-BUF, then the graphics queue.
    #[default]
    Auto,
    /// Prefer compute, omit DMA-BUF from the normal fallback order.
    Compute,
    /// DMA-BUF, then the graphics queue.
    Dmabuf,
    Graphics,
}

impl Output {
    /// The profile supplies each default. A set FGVK_COMPUTE_PRESENT decides.
    pub fn compute(self, environment: Option<bool>) -> bool {
        environment.unwrap_or(matches!(self, Self::Auto | Self::Compute))
    }

    /// As above for FGVK_DMABUF.
    pub fn direct(self, environment: Option<bool>) -> bool {
        environment.unwrap_or(matches!(self, Self::Auto | Self::Dmabuf))
    }
}

/// Copy queue for compute presentation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CopyMode {
    #[default]
    Auto,
    Transfer,
    Compute,
    /// Real frames on the game's queue, everything else on compute.
    Graphics,
    Encode,
}

impl CopyMode {
    pub fn with_override(self, value: Option<&str>) -> Self {
        match value {
            Some("compute") => Self::Compute,
            Some("transfer") => Self::Transfer,
            Some("graphics") => Self::Graphics,
            Some("encode") => Self::Encode,
            _ => self,
        }
    }

    pub fn mesa_transfer(self) -> bool {
        matches!(self, Self::Auto | Self::Transfer)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Startup {
    pub provisioned: bool,
    pub image_compatibility: bool,
    /// The device enables its FP16 features at creation.
    pub allow_fp16: bool,
    /// Fixed for the process. A later edit waits for a restart without
    /// holding back other changes.
    pub output: Output,
    /// Copy every output, and never generate one in a screen image. Fixed for
    /// the process as well.
    pub compatibility: bool,
    pub copy_queue: CopyMode,
    pub buffer_copy: Option<bool>,
    /// Allow a separate logical device for RADV presentation.
    pub isolate_output: bool,
    /// Offer the next generation a gap between isolated presentations.
    pub isolated_overlap: bool,
    /// Substitute MAILBOX for IMMEDIATE on supported RADV Wayland surfaces.
    pub prefer_mailbox: bool,
    pub anti_lag_target: bool,
    pub tuning: crate::tuning::Tuning,
}

/// Identity of the constructed device, which outlives swapchain recreation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Device<'a> {
    pub gpu: Option<&'a str>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Resources {
    /// The built-in model, or Lossless Scaling's.
    pub optical_flow: bool,
    /// Which Lossless.dll. The owner of the paths numbers them, so that this
    /// stays plain data. It has no effect on the built-in model.
    pub dll: u32,
    pub multiplier: Multiplier,
    pub scale: f32,
    pub lighter: bool,
    /// Outputs per second, or zero for the fixed multiplier. With a target
    /// the multiplier is the most that the models can make, and the renderer
    /// uses only what the target needs.
    pub target: u32,
}

/// What makes one model another one. Settings that this model does not use are
/// not part of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Model {
    Builtin,
    Lossless(u32),
}

impl Resources {
    fn model(self) -> Model {
        if self.optical_flow {
            Model::Builtin
        } else {
            Model::Lossless(self.dll)
        }
    }

    /// Generated images of one batch. With a target, a batch need not
    /// include its source, so all its outputs can be generated.
    pub fn capacity(self) -> usize {
        let multiplier = self.multiplier as usize;
        if self.target > 0 {
            multiplier.min(crate::plan::MAX)
        } else {
            multiplier - 1
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Profile<'a> {
    pub startup: Startup,
    pub device: Device<'a>,
    pub resources: Resources,
    pub enabled: bool,
    pub base_fps_cap: u32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Pending {
    pub gpu: bool,
    pub provisioning: bool,
    pub image_compatibility: bool,
    pub fp16: bool,
}

#[derive(Debug)]
#[must_use]
pub struct Projection<'a> {
    pub runtime: Profile<'a>,
    pub pending: Pending,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Key {
    model: Model,
    scale: f32,
    lighter: bool,
    capacity: usize,
    /// Even output needs room for one more batch.
    target: bool,
}

impl<'a> Profile<'a> {
    pub fn project(self, startup: Startup, current: Option<Self>) -> Projection<'a> {
        let mut runtime = Self { startup, ..self };
        let mut pending = Pending {
            provisioning: startup.provisioned != self.startup.provisioned,
            image_compatibility: startup.image_compatibility != self.startup.image_compatibility,
            fp16: startup.allow_fp16 != self.startup.allow_fp16,
            ..Pending::default()
        };
        if let Some(current) = current {
            runtime.device = current.device;
            pending.gpu = self.device.gpu != current.device.gpu;
        }
        Projection { runtime, pending }
    }

    pub fn active(self) -> bool {
        self.startup.provisioned && self.enabled
    }
    /// The saved manual limit belongs to fixed multipliers. Target FPS sets
    /// its own source rate, including while switching presentation modes.
    pub fn effective_cap(self) -> u32 {
        if self.active() && self.resources.target == 0 {
            self.base_fps_cap
        } else {
            0
        }
    }
    pub fn reserved(self) -> usize {
        if self.startup.provisioned {
            self.resources.capacity()
        } else {
            0
        }
    }
    pub fn demand(self) -> usize {
        if self.active() {
            self.reserved()
        } else {
            0
        }
    }

    fn key(self) -> Key {
        Key {
            model: self.resources.model(),
            capacity: self.reserved(),
            scale: self.resources.scale,
            lighter: self.resources.lighter,
            target: self.resources.target > 0,
        }
    }

    /// Inputs are the current swapchain profile and the process-projected
    /// request, and the generated images that the active resources hold. The
    /// output worker takes one lower image at a time, so growth never depends
    /// on the lower swapchain. Keep pending resource changes separate from live fields.
    pub fn update(self, next: Profile<'_>, capacity: usize) -> Update<'a> {
        let projected = next.project(self.startup, Some(self));
        // Only the startup snapshot is retained. A temporary parsed reload
        // may be dropped immediately after this edit, even during a handoff.
        let mut applied = Self {
            startup: self.startup,
            device: self.device,
            resources: projected.runtime.resources,
            enabled: next.enabled,
            base_fps_cap: next.base_fps_cap,
        };
        let old = self.key();
        let new = applied.key();
        // Images follow the shape. A target of zero and any other one need
        // different ones.
        let shape_changed = old.model != new.model
            || old.scale != new.scale
            || old.lighter != new.lighter
            || old.target != new.target;
        let growth = next.demand() > capacity;
        // A field that needs new resources keeps its old value until the
        // replacement is committed.
        if old.model != new.model {
            applied.resources.optical_flow = self.resources.optical_flow;
            applied.resources.dll = self.resources.dll;
        }
        if old.scale != new.scale {
            applied.resources.scale = self.resources.scale;
        }
        if old.lighter != new.lighter {
            applied.resources.lighter = self.resources.lighter;
        }
        // The target and its generation capacity belong to the same plan.
        if old.target != new.target || applied.demand() > capacity {
            applied.resources.multiplier = self.resources.multiplier;
            applied.resources.target = self.resources.target;
        }
        Update {
            applied,
            enable_changed: self.enabled != applied.enabled,
            multiplier_changed: self.resources.multiplier != applied.resources.multiplier
                || self.resources.target != applied.resources.target,
            cap_changed: self.effective_cap() != applied.effective_cap(),
            replacement: if shape_changed || growth {
                Replacement::Private
            } else {
                Replacement::None
            },
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Replacement {
    None,
    Private,
}

#[derive(Debug)]
#[must_use]
pub struct Update<'a> {
    pub applied: Profile<'a>,
    pub enable_changed: bool,
    pub multiplier_changed: bool,
    pub cap_changed: bool,
    pub replacement: Replacement,
}

impl Profile<'_> {
    pub fn plan(self, capacity: usize) -> Plan {
        let fixed = self.demand().min(self.resources.multiplier as usize - 1);
        Plan::fixed(fixed.min(capacity)).expect("validated multiplier fits the inline plan")
    }
}
