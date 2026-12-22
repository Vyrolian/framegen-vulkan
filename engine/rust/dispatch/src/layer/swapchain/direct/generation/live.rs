// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Project a watched profile onto the attached device. The worker owns the
//! active exchange and any unpublished replacement as one movable object.
use super::{Factory, Generator, Result, Setup, FAILED, UNSUPPORTED};
use crate::layer::settings::Settings;
use ash::vk;
use fgvk_config::{Entry, Identity};
use fgvk_policy::{
    pacing::{CapMode, Observation, Start},
    profile::{Backend, Context, Device, Drain, Handoff, Profile, Runtime, Startup, Support},
    source::RateChange,
    Plan, Pool,
};
use std::{
    io::Write,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

pub(super) struct Profiles {
    pub(super) startup: Profile<'static>,
    settings: Arc<Settings>,
}

impl Profiles {
    pub(super) fn open(path: PathBuf) -> Result<Self> {
        let identity =
            Identity::read(Path::new("/proc/self")).with_overrides(|key| std::env::var(key).ok());
        let settings = Arc::new(Settings::open(path, identity).map_err(|_| FAILED)?);
        let selected = settings.snapshot(false).ok_or(UNSUPPORTED)?;
        let p = selected.profile();
        if !p.startup.provisioned
            || p.startup.image_compatibility
            || !p.startup.backend.optical_flow
            || p.startup.backend.allow_fp16
            || p.startup.backend.dll.is_some()
            || p.device.gpu.is_some()
            || p.device.ultra
        {
            return Err(UNSUPPORTED);
        }
        // The attached route accepts no path or device selector. Retain the
        // applied scalar baseline without extending a config snapshot borrow.
        let startup = Profile {
            startup: Startup {
                backend: Backend {
                    dll: None,
                    ..p.startup.backend
                },
                ..p.startup
            },
            device: Device {
                gpu: None,
                ..p.device
            },
            ..p
        };
        Ok(Self { startup, settings })
    }
}

#[derive(Default)]
struct Counts {
    history: u64,
    bypassed: u64,
    batches: u64,
    generated: u64,
    replacements: u64,
}

pub(in crate::layer::swapchain::direct) struct Live {
    pub(super) runtime: Runtime<'static, Generator>,
    settings: Arc<Settings>,
    selected: Option<Arc<Entry>>,
    format: vk::Format,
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
            profile.batch_hold = runtime.batch_hold;
            profile.real_present_lead = runtime.real_present_lead;
        } else {
            profile.enabled = false;
        }
        let context = Context {
            capacity: profile.reserved(),
            pool: Pool {
                minimum: app.min_image_count,
                returned,
            },
            support: Support::Ready,
            retirement_enabled: false,
        };
        let generator = Generator::create(
            factory,
            setup,
            app.image_format,
            app.image_extent,
            profile.resources,
        )?;
        Ok(Self {
            runtime: Runtime::new(profile, context, false, generator),
            settings: profiles.settings.clone(),
            selected,
            format: app.image_format,
            origin: Instant::now(),
            revision: 0,
            counts: Counts::default(),
        })
    }

    fn now(&self) -> u64 {
        self.origin.elapsed().as_nanos() as u64
    }

    // Called by the producer with the previous group back in its possession.
    pub(in crate::layer::swapchain::direct) fn reserve(
        &mut self,
        device: &ash::Device,
    ) -> Option<Instant> {
        let selected = self.settings.snapshot(false);
        let changed = match (&self.selected, &selected) {
            (Some(a), Some(b)) => !Arc::ptr_eq(a, b),
            (None, None) => false,
            _ => true,
        };
        let now = self.now();
        if changed {
            let next = selected.as_ref().map_or_else(
                || Profile {
                    enabled: false,
                    ..self.runtime.applied()
                },
                |entry| entry.profile(),
            );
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

    // The caller waited for the most recent real copy on this private queue,
    // which covers all earlier reads of the single output set.
    pub(super) fn run(
        &mut self,
        owner: &Factory,
        extent: vk::Extent2D,
        source: vk::Image,
    ) -> Result<usize> {
        let setup = owner.backend.as_ref().ok_or(FAILED)?;
        let format = self.format;
        let handoff = self.runtime.poll(
            self.now(),
            |resources| Generator::create(owner, setup, format, extent, resources),
            |old| match old.context.as_ref().map(|c| c.ready()) {
                Some(Ok(true)) => Drain::Idle,
                _ => Drain::BackendBusy,
            },
        );
        match handoff {
            Handoff::Committed { retired, revision } => {
                // SAFETY: the copy fence and provider both established idle.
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
        let plan = if self.runtime.admission.warming_up() {
            Plan::default()
        } else {
            self.runtime.plan()
        };
        let count = self
            .runtime
            .active_mut()
            .run(owner, extent, source, plan, false)?;
        if count == 0 {
            self.runtime.admission.history_submitted();
            self.counts.history += 1;
        } else {
            self.counts.batches += 1;
            self.counts.generated += count as u64;
        }
        Ok(count)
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
                let start = if profile.batch_hold {
                    Start::Chained
                } else {
                    Start::JustInTime
                };
                pacer.released(now, period, outputs, start)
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
