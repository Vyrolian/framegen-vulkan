// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Policy projection after the configuration owner validates and matches a
//! profile. Names, paths and GPU identifiers borrow the owner's snapshots.
mod transition;
use crate::{Plan, Pool};
pub use transition::{Drain, Edit, Handoff, Present, Recreation, Runtime};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Multiplier {
    Two = 2,
    Three,
    Four,
    Five,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Backend<'a> {
    pub dll: Option<&'a str>,
    pub allow_fp16: bool,
    pub optical_flow: bool,
}

/// How finished frames reach the window system.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Output {
    /// Compute queue presentation, then DMA-BUF, then the graphics queue.
    #[default]
    Auto,
    /// DMA-BUF, then the graphics queue.
    Dmabuf,
    Graphics,
}

impl Output {
    /// The profile supplies each default. A set FGVK_COMPUTE_PRESENT decides.
    pub fn compute(self, environment: Option<bool>) -> bool {
        environment.unwrap_or(self == Self::Auto)
    }

    /// As above for FGVK_DMABUF.
    pub fn direct(self, environment: Option<bool>) -> bool {
        environment.unwrap_or(self != Self::Graphics)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Startup<'a> {
    pub provisioned: bool,
    pub image_compatibility: bool,
    pub backend: Backend<'a>,
    /// Fixed for the process. A later edit waits for a restart without
    /// holding back other changes.
    pub output: Output,
}

/// Identity of the constructed device, which outlives swapchain recreation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Device<'a> {
    pub gpu: Option<&'a str>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Resources {
    pub multiplier: Multiplier,
    pub scale: f32,
    pub lighter: bool,
    /// Outputs per second, or zero for the fixed multiplier. With a target
    /// the multiplier is the most that the models can make, and the renderer
    /// uses only what the target needs.
    pub target: u32,
}

impl Resources {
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
    pub startup: Startup<'a>,
    pub device: Device<'a>,
    pub resources: Resources,
    pub enabled: bool,
    pub base_fps_cap: u32,
    pub real_present_lead: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Pending {
    pub gpu: bool,
    pub provisioning: bool,
    pub image_compatibility: bool,
    pub backend: bool,
}

#[derive(Debug)]
#[must_use]
pub struct Projection<'a> {
    pub runtime: Profile<'a>,
    pub pending: Pending,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Key {
    scale: f32,
    lighter: bool,
    capacity: usize,
    /// Even output needs room for one more batch.
    target: bool,
}

impl<'a> Profile<'a> {
    pub fn project(self, startup: Startup<'a>, current: Option<Self>) -> Projection<'a> {
        let mut runtime = Self { startup, ..self };
        let mut pending = Pending {
            provisioning: startup.provisioned != self.startup.provisioned,
            image_compatibility: startup.image_compatibility != self.startup.image_compatibility,
            backend: startup.backend != self.startup.backend,
            ..Pending::default()
        };
        if let Some(current) = current {
            runtime.device = current.device;
            pending.gpu = self.device.gpu != current.device.gpu;
        }
        Projection { runtime, pending }
    }

    pub fn for_existing_backend(self, device: Device<'a>) -> Self {
        Self { device, ..self }
    }

    pub fn active(self) -> bool {
        self.startup.provisioned && self.enabled
    }
    pub fn effective_cap(self) -> u32 {
        if self.active() {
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

    fn key(self, capacity: usize) -> Key {
        Key {
            capacity,
            scale: self.resources.scale,
            lighter: self.resources.lighter,
            target: self.resources.target > 0,
        }
    }
    fn active_key(self) -> Key {
        self.key(self.demand())
    }
    fn private_key(self) -> Key {
        self.key(self.reserved())
    }

    /// Inputs are the current swapchain profile and the process-projected
    /// request. Keep pending resource changes separate from live fields.
    pub fn update(self, next: Profile<'_>, context: Context) -> Update<'a> {
        let projected = next.project(self.startup, Some(self));
        // Only the startup snapshot is retained. A temporary parsed reload
        // may be dropped immediately after this edit, even during a handoff.
        let mut applied = Self {
            startup: self.startup,
            device: self.device,
            resources: projected.runtime.resources,
            enabled: next.enabled,
            base_fps_cap: next.base_fps_cap,
            real_present_lead: next.real_present_lead,
        };
        let mut restart = projected.pending != Pending::default();
        let old = self.private_key();
        let new = applied.private_key();
        let shape_changed = old.scale != new.scale || old.lighter != new.lighter;
        // A target of zero and any other one need different images.
        let shape_changed = shape_changed || old.target != new.target;
        let growth = next.demand() > context.capacity;
        let needs_resources = shape_changed || growth;
        let fits = !growth || context.pool.spare() >= next.demand();
        let replace = needs_resources && !restart && fits && context.support == Support::Ready;
        let mut deferred = false;
        if old.scale != new.scale {
            applied.resources.scale = self.resources.scale;
            deferred = !replace;
        }
        if old.lighter != new.lighter {
            applied.resources.lighter = self.resources.lighter;
            deferred = !replace;
        }
        if old.target != new.target {
            applied.resources.target = self.resources.target;
            deferred = !replace;
        }
        if applied.demand() > context.capacity {
            applied.resources.multiplier = self.resources.multiplier;
            applied.resources.target = self.resources.target;
            deferred |= !replace;
        }
        if !self.enabled
            && next.enabled
            && matches!(context.support, Support::Missing | Support::CreatedOff)
        {
            applied.enabled = false;
            restart = true;
        }
        let enable_changed = self.enabled != applied.enabled;
        let multiplier_changed = self.resources.multiplier != applied.resources.multiplier
            || self.resources.target != applied.resources.target;
        let cap_changed = self.effective_cap() != applied.effective_cap();
        let action = if enable_changed || multiplier_changed || cap_changed || replace {
            Action::Live
        } else if restart {
            Action::Restart
        } else if deferred {
            Action::Recreate
        } else {
            Action::Unchanged
        };
        let replacement = if replace {
            Replacement::Private
        } else if needs_resources
            && !restart
            && context.support == Support::Ready
            && context.retirement_enabled
        {
            Replacement::Guarded
        } else {
            Replacement::None
        };
        Update {
            applied,
            action,
            enable_changed,
            multiplier_changed,
            cap_changed,
            shape_changed,
            growth,
            replacement,
            restart,
            deferred,
        }
    }
}

/// Resources can exist on a path that cannot rebuild a private context.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Support {
    /// No internal application images were allocated at creation.
    CreatedOff,
    Missing,
    Retained,
    Ready,
}

#[derive(Clone, Copy, Debug)]
pub struct Context {
    pub capacity: usize,
    pub pool: Pool,
    pub support: Support,
    pub retirement_enabled: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Unchanged,
    Live,
    Restart,
    Recreate,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Replacement {
    None,
    Private,
    Guarded,
}

#[derive(Debug)]
#[must_use]
pub struct Update<'a> {
    pub applied: Profile<'a>,
    pub action: Action,
    pub enable_changed: bool,
    pub multiplier_changed: bool,
    pub cap_changed: bool,
    pub shape_changed: bool,
    pub growth: bool,
    pub replacement: Replacement,
    pub restart: bool,
    pub deferred: bool,
}

impl Profile<'_> {
    pub fn plan(self, capacity: usize) -> Plan {
        let fixed = self.demand().min(self.resources.multiplier as usize - 1);
        Plan::fixed(fixed.min(capacity)).expect("validated multiplier fits the inline plan")
    }
}
