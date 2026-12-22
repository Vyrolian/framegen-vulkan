// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! The scheduling thread owns the active exchange and unpublished replacement.
//! On mixed output only snapshots of submitted work cross to the worker.
use super::{Color, Factory, Generator, Result, Setup, FAILED, UNSUPPORTED};
use crate::layer::settings::Settings;
use ash::vk;
use fgvk_config::{Entry, Identity};
use fgvk_policy::{
    pacing::{CapMode, Observation, Start},
    profile::{Backend, Context, Device, Drain, Handoff, Profile, Runtime, Startup, Support},
    source::RateChange,
    Pool,
};
use std::{
    io::Write,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

#[derive(Clone)]
pub(in crate::layer) struct Profiles {
    pub(in crate::layer) sleet: bool,
    pub(in crate::layer) startup: Profile<'static>,
    settings: Arc<Settings>,
    dll: Option<Arc<str>>,
    gpu: Option<Arc<str>>,
    launcher: bool,
}

fn apply_quality(profile: &mut Profile<'_>, builtin: bool) {
    if builtin {
        profile.resources.scale = 1.0;
        profile.resources.lighter = false;
    }
}

impl Profiles {
    pub(in crate::layer) fn system() -> Result<Self> {
        let identity =
            Identity::read(Path::new("/proc/self")).with_overrides(|key| std::env::var(key).ok());
        if identity.excluded() {
            return Err(UNSUPPORTED);
        }
        Self::select(Settings::system(identity).map_err(|_| FAILED)?, true)
    }

    pub(in crate::layer) fn matches(&self, name: Option<&str>) -> bool {
        self.gpu.is_none() || self.gpu.as_deref() == name
    }

    fn builtin(&self) -> bool {
        self.launcher && self.startup.startup.backend.optical_flow
    }

    pub(in crate::layer) fn requested(independent: bool) -> Result<Option<Self>> {
        let path = std::env::var_os(if independent {
            "FGVK_CONFIG"
        } else {
            "FGVK_RUST_PROBE_CONFIG"
        });
        if independent && path.is_none() {
            return Err(UNSUPPORTED);
        }
        path.map(|p| Self::open(p.into())).transpose()
    }

    pub(in crate::layer) fn fp16(&self) -> bool {
        self.startup.startup.backend.allow_fp16
    }

    pub(super) fn algorithm(&self) -> Result<crate::backend::Algorithm<'_>> {
        if self.startup.startup.backend.optical_flow {
            Ok(if self.sleet {
                crate::backend::Algorithm::Sleet
            } else {
                crate::backend::Algorithm::OpticalFlow
            })
        } else {
            let path = self.dll.as_deref().ok_or(UNSUPPORTED)?;
            Ok(crate::backend::Algorithm::Lossless(Path::new(path)))
        }
    }

    fn open(path: PathBuf) -> Result<Self> {
        let identity =
            Identity::read(Path::new("/proc/self")).with_overrides(|key| std::env::var(key).ok());
        Self::select(Settings::open(path, identity).map_err(|_| FAILED)?, false)
    }

    fn select(settings: Settings, launcher: bool) -> Result<Self> {
        let settings = Arc::new(settings);
        let selected = settings.snapshot(false).ok_or(UNSUPPORTED)?;
        let mut p = selected.profile();
        if !p.startup.provisioned
            || p.startup.image_compatibility
            || (!p.startup.backend.optical_flow && p.startup.backend.dll.is_none())
            || (!launcher && p.device.gpu.is_some())
        {
            return Err(UNSUPPORTED);
        }
        if launcher {
            let builtin = p.startup.backend.optical_flow;
            apply_quality(&mut p, builtin);
            let _ = writeln!(std::io::stderr(), "framegen-vulkan: Rust profile={:?} active={} multiplier={} builtin={} fp16={} scale={} lighter={}",
                selected.name, p.active(), p.resources.multiplier as usize, builtin, p.startup.backend.allow_fp16, p.resources.scale, p.resources.lighter);
        }
        // Own the actual path outside the scalar policy. The policy compares
        // path changes on reload without borrowing the old configuration.
        let dll = p.startup.backend.dll.map(Arc::from);
        let startup = Profile {
            startup: Startup {
                backend: Backend {
                    dll: None,
                    ..p.startup.backend
                },
                ..p.startup
            },
            device: Device { gpu: None },
            ..p
        };
        Ok(Self {
            startup,
            sleet: false,
            gpu: p.device.gpu.map(Arc::from),
            launcher,
            settings,
            dll,
        })
    }
}

#[derive(Default)]
struct Counts {
    history: u64,
    bypassed: u64,
    batches: u64,
    generated: u64,
    replacements: u64,
    delivered: u64,
}

pub(in crate::layer::swapchain::direct) struct Live {
    pub(in crate::layer::swapchain::direct) runtime: Runtime<'static, Generator>,
    profiles: Profiles,
    selected: Option<Arc<Entry>>,
    color: Color,
    origin: Instant,
    revision: u64,
    counts: Counts,
}

impl Live {
    pub(super) fn new(
        factory: &Factory,
        setup: &Setup,
        profiles: &Profiles,
        app: &vk::SwapchainCreateInfoKHR<'_>,
        returned: u32,
        color: Color,
    ) -> Result<Self> {
        let selected = profiles.settings.snapshot(true);
        let mut profile = profiles.startup;
        if let Some(entry) = &selected {
            let runtime = entry
                .profile()
                .project(profile.startup, Some(profile))
                .runtime;
            profile.resources = runtime.resources;
            profile.enabled = runtime.enabled;
            profile.base_fps_cap = runtime.base_fps_cap;
            profile.real_present_lead = runtime.real_present_lead;
        } else {
            profile.enabled = false;
        }
        apply_quality(&mut profile, profiles.builtin());
        let context = Context {
            capacity: profile.reserved(),
            pool: Pool {
                minimum: app.min_image_count,
                returned,
            },
            support: Support::Ready,
            retirement_enabled: false,
        };
        let generator =
            Generator::create(factory, setup, color, app.image_extent, profile.resources)?;
        Ok(Self {
            runtime: Runtime::new(profile, context, false, generator),
            profiles: profiles.clone(),
            selected,
            color,
            origin: Instant::now(),
            revision: 0,
            counts: Counts::default(),
        })
    }

    fn now(&self) -> u64 {
        self.origin.elapsed().as_nanos() as u64
    }

    pub(in crate::layer::swapchain::direct) fn epoch(&self) -> u64 {
        self.counts.replacements
    }

    // Reserve on the producer before publishing this source.
    pub(in crate::layer::swapchain::direct) fn reserve(
        &mut self,
        device: &ash::Device,
    ) -> Option<Instant> {
        let selected = self.profiles.settings.snapshot(false);
        let changed = match (&self.selected, &selected) {
            (Some(a), Some(b)) => !Arc::ptr_eq(a, b),
            (None, None) => false,
            _ => true,
        };
        let now = self.now();
        if changed {
            let mut next = selected.as_ref().map_or_else(
                || Profile {
                    enabled: false,
                    ..self.runtime.applied()
                },
                |entry| entry.profile(),
            );
            if selected.is_some() {
                // None in the static baseline represents the original path,
                // even when that path was configured explicitly.
                next.startup.backend.dll =
                    (next.startup.backend.dll != self.profiles.dll.as_deref()).then_some("changed");
                next.device.gpu =
                    (next.device.gpu != self.profiles.gpu.as_deref()).then_some("changed");
                apply_quality(&mut next, self.profiles.builtin());
            }
            self.revision += 1;
            let edit = self.runtime.edit(now, next, self.revision);
            if let Some(unused) = edit.superseded {
                // SAFETY: a superseded candidate has never received a source.
                unsafe { unused.free(device) };
            }
            let p = edit.update.applied;
            let _ = writeln!(std::io::stderr(),
                "framegen-vulkan: live revision={} active={} multiplier={} cap={} restart={} replacement={:?}",
                self.revision, p.active(), p.resources.multiplier as usize, p.effective_cap(),
                edit.update.restart, edit.update.replacement);
            self.selected = selected;
        }
        let p = self.runtime.applied();
        let cap = p.effective_cap();
        let pacer = &mut self.runtime.pacing;
        let deadline = pacer.cap(now, f64::from(cap), RateChange::Restart);
        pacer.observe(
            now,
            if p.active() {
                Observation::Released
            } else {
                Observation::Inactive
            },
        );
        (cap > 0).then(|| self.origin + Duration::from_nanos(deadline.return_ns))
    }

    // Only replacement needs a host observation of the previous transfer.
    // The single-group path uses its real fence. The mixed ring also
    // requires every outstanding worker completion and the last GPU release.
    pub(in crate::layer::swapchain::direct) fn run(
        &mut self,
        owner: &Factory,
        extent: vk::Extent2D,
        source: vk::Image,
        previous: super::Previous,
        fault: Option<super::Interrupt>,
        caller: Option<&mut super::Caller<'_>>,
    ) -> Result<usize> {
        if self.runtime.active().quarantined {
            self.counts.bypassed += 1;
            return Ok(0);
        }
        let setup = owner.backend.as_ref().ok_or(FAILED)?;
        let color = self.color;
        let handoff = self.runtime.poll(
            self.now(),
            |resources| Generator::create(owner, setup, color, extent, resources),
            |old| {
                // SAFETY: the slot fence remains live until the next copy.
                // The mixed release timeline belongs to the swapchain pool.
                let transferred = match previous {
                    super::Previous::Fence(fence) => fence
                        .is_none_or(|f| unsafe { owner.device.get_fence_status(f) } == Ok(true)),
                    super::Previous::Ring {
                        pending,
                        release: (handle, value),
                    } => {
                        !pending
                            && (value == 0
                                || unsafe { owner.device.get_semaphore_counter_value(handle) }
                                    .is_ok_and(|done| done >= value))
                    }
                };
                if transferred && old.context.as_ref().is_some_and(|c| c.ready() == Ok(true)) {
                    Drain::Idle
                } else {
                    Drain::BackendBusy
                }
            },
        );
        match handoff {
            Handoff::Committed { retired, revision } => {
                // SAFETY: the worker and provider have both established idle.
                unsafe { retired.free(&owner.device) };
                self.counts.replacements += 1;
                let _ = writeln!(
                    std::io::stderr(),
                    "framegen-vulkan: live committed revision={revision}"
                );
            }
            Handoff::NativeWhileDraining => {
                self.counts.bypassed += 1;
                return Ok(0);
            }
            Handoff::Retry(error) => {
                let _ = writeln!(
                    std::io::stderr(),
                    "framegen-vulkan: live replacement retry {error:?}"
                );
            }
            Handoff::Running => {}
        }
        if !self.runtime.applied().active() {
            self.counts.bypassed += 1;
            return Ok(0);
        }
        let requested = self.runtime.plan();
        let Some(plan) = self.runtime.admission.streaming_plan(self.now(), requested) else {
            self.counts.bypassed += 1;
            return Ok(0);
        };
        let Some(count) = self
            .runtime
            .active_mut()
            .run(owner, extent, source, plan, fault, caller)?
        else {
            self.runtime.admission.transport_failed(self.now());
            self.counts.bypassed += 1;
            return Ok(0);
        };
        if count == 1 && requested.samples().len() > 1 {
            let _ = writeln!(
                std::io::stderr(),
                "framegen-vulkan: recovery midpoint submitted"
            );
        }
        if count == 0 {
            self.runtime.admission.history_submitted();
            self.counts.history += 1;
        } else {
            self.counts.batches += 1;
            self.counts.generated += count as u64;
        }
        Ok(count)
    }

    // As in beginDeferredPresentBatch, time the batch against its last
    // generated signal. The bounded observation holds no queue lock.
    pub(in crate::layer::swapchain::direct) fn observe_ready(
        &self,
        device: &ash::Device,
    ) -> Result<()> {
        let Some(period) = self.runtime.pacing.learned_period_ns() else {
            return Ok(());
        };
        if !self.profiles.launcher || self.runtime.applied().effective_cap() != 0 {
            return Ok(());
        }
        let active = self.runtime.active();
        let semaphores = [active.timeline];
        let values = [active.outputs.ready()?];
        let wait = vk::SemaphoreWaitInfo::default()
            .semaphores(&semaphores)
            .values(&values);
        // SAFETY: the worker owns the live exchange until delivery completes.
        // The provider already submitted the batch's final signal.
        // A timeout leaves delivery protected by the normal GPU waits.
        match unsafe { device.wait_semaphores(&wait, period.min(50_000_000)) } {
            Err(vk::Result::ERROR_DEVICE_LOST) => Err(vk::Result::ERROR_DEVICE_LOST),
            _ => Ok(()),
        }
    }

    pub(in crate::layer::swapchain::direct) fn targets(
        &mut self,
        deadline: Option<Instant>,
        outputs: usize,
    ) -> [Instant; 5] {
        let now = self.now();
        let mut targets = [self.origin + Duration::from_nanos(now); 5];
        let profile = self.runtime.applied();
        let pacer = &mut self.runtime.pacing;
        let cap = u64::from(profile.effective_cap());
        if outputs == 1 {
            pacer.reset_outputs();
            return targets;
        }
        let plan = deadline
            .and_then(|at| {
                pacer.capped(
                    now,
                    at.duration_since(self.origin).as_nanos() as u64,
                    (cap * outputs as u64) as f64,
                    outputs,
                    CapMode::DetachedFixed,
                )
            })
            .or_else(|| {
                let period = 1_000_000_000u64.checked_div(cap).unwrap_or(0);
                pacer.released(now, period, outputs, Start::JustInTime)
            });
        if let Some(batch) = plan {
            for (slot, target) in targets.iter_mut().zip(batch.targets()) {
                *slot = self.origin + Duration::from_nanos(target);
            }
        }
        targets
    }

    pub(in crate::layer::swapchain::direct) fn delivered(&mut self, generated: usize) {
        if generated > 0 {
            self.counts.delivered += 1;
            if self.profiles.launcher && matches!(self.counts.delivered, 1 | 60 | 300) {
                let _ = writeln!(
                    std::io::stderr(),
                    "framegen-vulkan: Rust delivered generated batches={}",
                    self.counts.delivered
                );
            }
            self.runtime.admission.transport_succeeded();
            self.runtime.pacing.complete(self.now(), 0);
        }
    }

    pub(super) unsafe fn free(self, d: &ash::Device) {
        let c = self.counts;
        let _ =
            writeln!(std::io::stderr(),
            "framegen-vulkan: live history={} bypassed={} batches={} generated={} replacements={}",
            c.history, c.bypassed, c.batches, c.generated, c.replacements);
        let (active, candidate) = self.runtime.into_contexts();
        // SAFETY: the worker joined and all submitted work was drained.
        unsafe {
            active.free(d);
            if let Some(unused) = candidate {
                unused.free(d);
            }
        }
    }
}
