// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! The scheduling thread owns the active exchange and unpublished replacement.
//! On mixed output only snapshots of submitted work cross to the worker.
use super::{Color, Factory, Generator, Result, Setup, FAILED, UNSUPPORTED};
use crate::{
    layer::{
        settings::Settings,
        surface::{Frame, Queue, Refresh},
        swapchain::reflex::Reflex,
    },
    release::{self, Token},
};
use ash::vk;
use fgvk_config::{Entry, Identity};
use fgvk_policy::{
    beat::Pace,
    latency::{catch_up, Predictor, Release},
    lowest::{Lowest, LOOSE, STRICT},
    pacing::{CapMode, Observation, Start},
    profile::{Backend, Context, Device, Drain, Handoff, Profile, Runtime, Startup, Support},
    refresh::{AutoCap, Output},
    resample::{self, Grid, Limits},
    Plan, Pool, Time,
};
use std::{
    io::Write,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, Instant},
};

const MAX_GENERATED: u32 = 4;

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

    pub(super) fn target(&self) -> bool {
        let selected = self.settings.snapshot(true);
        even_grid() && selected.is_some_and(|entry| entry.profile().resources.target > 0)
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
            crate::layer::surface::choose_output(p.startup.output);
            let _ = writeln!(std::io::stderr(), "framegen-vulkan: Rust profile={:?} active={} multiplier={} target={} builtin={} fp16={} scale={} lighter={} output={:?}",
                selected.name, p.active(), p.resources.multiplier as usize, p.resources.target, builtin, p.startup.backend.allow_fp16, p.resources.scale, p.resources.lighter, p.startup.output);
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

/// How one source meets its cap.
#[derive(Clone, Copy)]
pub(in crate::layer::swapchain::direct) struct Turn {
    pub arrival: Instant,
    /// The present returns no earlier. None leaves the cap to the
    /// application's own release wait, or there is no cap.
    pub deadline: Option<Instant>,
    /// Where the application may start its next frame.
    pub release: Time,
    /// No earlier than the predicted end of the GPU's queued work, or zero.
    pub hold: Time,
    /// Counts presents. Names this one's batch to the predictor.
    pub source: u64,
    /// The release controller is on, so an unawaited present ID is ignored.
    pub delayed: bool,
}

/// Which surface and driver limiter this swapchain's cap follows.
#[derive(Default)]
struct Link {
    refresh: Arc<Refresh>,
    reflex: Option<Arc<Reflex>>,
    queue: Option<Queue>,
}

/// A target normally uses whole multiples and a source cap that divides it, so
/// every real frame is shown. FGVK_TARGET_GRID=1 leaves the source uncapped
/// and shows only the real frames that meet an even grid.
pub(super) fn even_grid() -> bool {
    static GRID: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *GRID.get_or_init(|| std::env::var_os("FGVK_TARGET_GRID").is_some_and(|v| v == "1"))
}

/// The worker already waits for each batch before it spaces the outputs. The
/// return of a wait that had to block marks the end of the batch.
#[derive(Default)]
pub(in crate::layer::swapchain::direct) struct Finished(Mutex<Option<(u64, Time)>>);

impl Finished {
    pub(in crate::layer::swapchain::direct) fn set(&self, source: u64, at: Time) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = Some((source, at));
    }
    fn take(&self) -> Option<(u64, Time)> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).take()
    }
}

impl Latency {
    /// The predicted GPU release of the next source, or zero.
    fn gpu(&mut self, arrival: Time, interval: u64, returned: Option<Time>) -> Time {
        let armed = std::mem::take(&mut self.armed);
        let previous = std::mem::replace(&mut self.previous, arrival);
        let finished = self.finished.take();
        if interval == 0 {
            self.predictor = None;
            return Time::ZERO;
        }
        let frame = interval as i64;
        let predictor = self.predictor.get_or_insert_with(|| Predictor::new(frame));
        // The release of this frame lies between the two arrivals.
        if let Some(at) = returned.filter(|&at| at > previous && at <= arrival) {
            let (at, arrival) = (at.ns() as i64, arrival.ns() as i64);
            predictor.arrival(self.source, at, arrival, frame, armed);
        }
        if let Some((source, at)) = finished {
            predictor.batch_end(source, at.ns() as i64, frame);
        }
        let release = predictor.release(self.source + 1);
        self.armed = release.is_some();
        release.map_or(Time::ZERO, |at| Time::from_ns(at.max(0) as u64))
    }
}

#[derive(Default)]
struct Latency {
    release: Release,
    predictor: Option<Predictor>,
    /// The latest batch that the output worker watched finish.
    finished: Arc<Finished>,
    source: u64,
    previous: Time,
    armed: bool,
    gated: u64,
    delayed: u64,
}

pub(in crate::layer::swapchain::direct) struct Live {
    pub(in crate::layer::swapchain::direct) runtime: Runtime<'static, Generator>,
    profiles: Profiles,
    selected: Option<Arc<Entry>>,
    color: Color,
    revision: u64,
    counts: Counts,
    link: Link,
    auto: AutoCap,
    // The effective source cap of the latest present, or zero.
    cap: f64,
    logged: (f64, f64),
    latency: Latency,
    grid: Grid,
    /// Finds the multiplier for a target that `grid` cannot serve.
    lowest: Lowest,
    /// Outputs per source outside `grid`.
    fixed: usize,
    /// This source's outputs at the target rate, until the provider refuses
    /// them or something else is generated.
    batch: Option<resample::Batch>,
    pub(in crate::layer::swapchain::direct) token: Token,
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
                // The shared worker holds one lower image at a time, however
                // many outputs a source has.
                returned: match factory.sharing {
                    Some(_) => returned.max(app.min_image_count + MAX_GENERATED),
                    None => returned,
                },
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
            revision: 0,
            counts: Counts::default(),
            link: Link::default(),
            auto: AutoCap::default(),
            cap: 0.0,
            logged: (0.0, 0.0),
            latency: Latency::default(),
            grid: Grid::default(),
            lowest: Lowest::default(),
            fixed: profile.resources.multiplier as usize,
            batch: None,
            token: Token::default(),
        })
    }

    pub(in crate::layer::swapchain::direct) fn attach(
        &mut self,
        refresh: Arc<Refresh>,
        reflex: Option<Arc<Reflex>>,
        queue: Option<Queue>,
    ) {
        self.link = Link {
            refresh,
            reflex,
            queue,
        };
    }

    /// What the Live panel shows for this present.
    pub(in crate::layer::swapchain::direct) fn frame(
        &self,
        swapchain: vk::SwapchainKHR,
        mode: vk::PresentModeKHR,
        entered: u64,
    ) -> Frame {
        let applied = self.runtime.applied();
        Frame {
            entered,
            reflex: self.link.reflex.as_ref().map_or(0, |r| r.frame()),
            swapchain,
            multiplier: if applied.active() { self.fixed } else { 0 },
            mode,
        }
    }

    /// Batches that may wait for the output worker.
    pub(in crate::layer::swapchain::direct) fn sets(&self) -> usize {
        self.runtime.active().sets
    }

    pub(in crate::layer::swapchain::direct) fn epoch(&self) -> u64 {
        self.counts.replacements
    }

    pub(in crate::layer::swapchain::direct) fn finished(&self) -> Arc<Finished> {
        self.latency.finished.clone()
    }

    fn log_cap(&mut self, automatic: bool) {
        let hz = self.auto.refresh().unwrap_or(0.0);
        let fps = if automatic { self.cap } else { 0.0 };
        if (hz - self.logged.0).abs() > 0.5 {
            let _ = writeln!(
                std::io::stderr(),
                "framegen-vulkan: uncapped auto cap refresh: hz={hz}"
            );
            self.logged.0 = hz;
        }
        if (fps - self.logged.1).abs() > 0.01 {
            if automatic {
                let _ = writeln!(
                    std::io::stderr(),
                    "framegen-vulkan: uncapped auto cap: fps={fps} configured={} reason=refresh",
                    self.runtime.applied().effective_cap()
                );
            }
            self.logged.1 = fps;
        }
    }

    /// FIFO shows every output, so what a hitch left in the queue would stay
    /// there and delay all later ones. Keep the game in its present until
    /// only the output that is shown next is left.
    pub(in crate::layer::swapchain::direct) fn drain(&self) {
        if let (true, Some(queue)) = (self.runtime.applied().active(), &self.link.queue) {
            queue.wait(1, Duration::from_nanos(release::MAX_DELAY));
        }
    }

    // Reserve on the producer before publishing this source. With `gate`,
    // the application's own release wait can take over the cap. `resample`
    // lets a target rate choose the outputs.
    pub(in crate::layer::swapchain::direct) fn reserve(
        &mut self,
        device: &ash::Device,
        gate: bool,
        resample: bool,
    ) -> Turn {
        let selected = self.profiles.settings.snapshot(false);
        let mut now = release::now();
        self.follow_settings(device, now, selected);
        let p = self.runtime.applied();
        let target = (p.resources.target > 0).then(|| f64::from(p.resources.target));
        let free = resample && even_grid();
        // Without a refresh limit, more than the display shows would wait.
        let shown = target.map(|t| self.auto.refresh().map_or(t, |hz| hz.min(t)));
        // The game starts its frames on the beat. Without its own start time
        // a source goes by its arrival, which says less about its motion.
        let started = shown
            .filter(|_| resample && !free && p.active())
            .and(self.link.reflex.as_ref())
            .and_then(|r| r.started());
        let exact = started.is_some();
        self.fixed = if exact {
            self.lowest = Lowest::default();
            self.lowest.get()
        } else {
            let target = shown.filter(|_| p.active() && !free);
            self.multiplier(now, target, resample)
        };
        let cap = self.auto.step(
            p.effective_cap(),
            Output {
                per_source: if target.is_some() && (free || exact) {
                    1
                } else {
                    self.fixed
                },
                target,
            },
            p.active(),
            || self.link.refresh.hz(),
        );
        self.cap = cap.fps;
        self.log_cap(cap.automatic);
        let reflex = self
            .link
            .reflex
            .as_ref()
            // The driver must wake the game before the beat.
            .is_some_and(|limit| {
                limit.observe(p.active(), cap.fps * if exact { 1.08 } else { 1.0 })
            });
        let interval = self.interval();
        let deadline = self.runtime.pacing.cap(now.ns(), cap.fps, cap.change);
        let gated = gate && self.token.active();
        if gated {
            // The release wait holds at most three intervals.
            if let Some(wake) = catch_up(now.ns(), deadline.return_ns, interval) {
                release::sleep_until(Time::from_ns(wake));
                now = release::now();
            }
            self.latency.gated += 1;
        }
        // A present after its deadline has a negative lead.
        let lead = deadline.return_ns as i64 - now.ns() as i64 - deadline.late_ns as i64;
        // The driver's limiter replaces this one. Never hold a game twice.
        let delayed = gate && interval > 0 && p.active() && !reflex && !exact;
        let delay = self.latency.release.update(delayed, lead, interval as i64);
        let due = Time::from_ns(deadline.return_ns);
        let release = due + delay as u64;
        self.latency.source += 1;
        // The slowest source that still meets the target. Without a target,
        // the cap already is that source.
        let slowest = match target.filter(|_| free) {
            _ if !delayed => 0,
            None => interval,
            Some(_) => interval * p.resources.multiplier as u64,
        };
        let hold = self.latency.gpu(now, slowest, self.token.take_returned());
        self.latency.delayed += u64::from(delay > 0 || hold > release);
        if gate {
            let next = delayed.then(|| release - interval);
            self.token.set_acquire(next, hold);
        }
        let limits = shown
            .filter(|_| resample && p.active())
            .map(|target| Limits {
                target,
                multiplier: if free || exact {
                    p.resources.multiplier as usize
                } else {
                    self.fixed
                },
                capacity: p.demand(),
                whole: !free,
                exact,
            });
        self.batch = self.resample(started.unwrap_or(now), limits);
        self.runtime.pacing.observe(
            now.ns(),
            if p.active() {
                Observation::Released
            } else {
                Observation::Inactive
            },
        );
        Turn {
            arrival: release::instant(now),
            deadline: (interval > 0 && !gated && !exact && due > now)
                .then(|| release::instant(due)),
            release,
            hold,
            source: self.latency.source,
            delayed,
        }
    }

    /// Apply a profile that was edited since the last source.
    fn follow_settings(&mut self, device: &ash::Device, now: Time, selected: Option<Arc<Entry>>) {
        let changed = match (&self.selected, &selected) {
            (Some(a), Some(b)) => !Arc::ptr_eq(a, b),
            (None, None) => false,
            _ => true,
        };
        if !changed {
            return;
        }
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
        let edit = self.runtime.edit(now.ns(), next, self.revision);
        if let Some(unused) = edit.superseded {
            // SAFETY: a superseded candidate has never received a source.
            unsafe { unused.free(device) };
        }
        let p = edit.update.applied;
        let _ = writeln!(std::io::stderr(),
            "framegen-vulkan: live revision={} active={} multiplier={} target={} cap={} restart={} replacement={:?}",
            self.revision, p.active(), p.resources.multiplier as usize, p.resources.target, p.effective_cap(),
            edit.update.restart, edit.update.replacement);
        self.selected = selected;
    }

    /// Outputs per source. The source cap divides the target by it, so every
    /// real frame meets the grid.
    fn multiplier(&mut self, now: Time, target: Option<f64>, resample: bool) -> usize {
        let Some(target) = target else {
            self.lowest = Lowest::default();
            return self.runtime.applied().resources.multiplier as usize;
        };
        let old = self.lowest.get();
        let demand = if resample { LOOSE } else { STRICT };
        let new = self.lowest.source(now, target, demand);
        if new != old {
            self.runtime.pacing.reset_outputs();
            let _ = writeln!(
                std::io::stderr(),
                "framegen-vulkan: target={target} multiplier={new} previous={old}"
            );
        }
        new
    }

    /// This source's outputs at the target rate. The beat goes back to the
    /// limiter, so the game can start its next frame on it.
    fn resample(&mut self, source: Time, limits: Option<Limits>) -> Option<resample::Batch> {
        let link = self.link.reflex.as_ref();
        let Some(limits) = limits else {
            self.grid = Grid::default();
            if let Some(link) = link {
                link.follow(None);
            }
            return None;
        };
        let batch = self.grid.source(source, &limits);
        if let Some(link) = link.filter(|_| limits.whole) {
            let step_ns = (1e9 / limits.target) as u64;
            let least = (limits.target / self.cap.max(1.0) + 0.95) as u64;
            link.follow(self.grid.beat().map(|origin| Pace {
                origin,
                step_ns,
                least,
            }));
        }
        Some(batch)
    }

    // The cap's period in nanoseconds, or zero without a cap.
    fn interval(&self) -> u64 {
        if self.cap > 0.0 {
            (1e9 / self.cap) as u64
        } else {
            0
        }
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
        mut caller: Option<&mut super::Caller<'_>>,
    ) -> Result<usize> {
        let batch = self.batch.take();
        if self.runtime.active().quarantined {
            self.counts.bypassed += 1;
            return Ok(0);
        }
        let setup = owner.backend.as_ref().ok_or(FAILED)?;
        let color = self.color;
        let handoff = self.runtime.poll(
            release::now().ns(),
            |resources| Generator::create(owner, setup, color, extent, resources),
            |old| {
                let signaled = |fence| {
                    // SAFETY: the slot fence remains live until the next copy.
                    let status = unsafe { owner.device.get_fence_status(fence) };
                    status == Ok(true)
                };
                let reached = |timeline, value| {
                    // SAFETY: the mixed release timeline belongs to the
                    // swapchain pool.
                    let done = unsafe { owner.device.get_semaphore_counter_value(timeline) };
                    done.is_ok_and(|done| done >= value)
                };
                let transferred = match previous {
                    super::Previous::Fence(fence) => fence.is_none_or(signaled),
                    super::Previous::Ring {
                        pending,
                        release: (handle, value),
                    } => !pending && (value == 0 || reached(handle, value)),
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
                if let Some(caller) = &mut caller {
                    // The ring is empty and may have become shorter.
                    caller.set = 0;
                }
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
        let requested = batch.map_or_else(
            || {
                let most = self.runtime.plan().samples().len();
                Plan::fixed(most.min(self.fixed - 1)).unwrap_or_default()
            },
            |b| b.samples,
        );
        let Some(plan) = self
            .runtime
            .admission
            .streaming_plan(release::now().ns(), requested)
        else {
            self.counts.bypassed += 1;
            return Ok(0);
        };
        let Some(count) = self
            .runtime
            .active_mut()
            .run(owner, extent, source, plan, fault, caller)?
        else {
            self.runtime.admission.transport_failed(release::now().ns());
            self.counts.bypassed += 1;
            return Ok(0);
        };
        // Recovery and warm-up replace the plan.
        self.batch = batch.filter(|_| plan == requested && count == plan.samples().len());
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

    /// What to show of the last source at a target rate. None shows the
    /// real frame after whatever was generated.
    pub(in crate::layer::swapchain::direct) fn resampled(&mut self) -> Option<resample::Batch> {
        let batch = self.batch.take();
        if batch.is_none() {
            self.grid.shown();
        } else {
            self.runtime.pacing.reset_outputs();
        }
        batch
    }

    // As in beginDeferredPresentBatch, time the batch against its last
    // generated signal. The bounded observation holds no queue lock.
    pub(in crate::layer::swapchain::direct) fn observe_ready(
        &self,
        device: &ash::Device,
        capped: bool,
    ) -> Result<()> {
        let Some(period) = self.runtime.pacing.learned_period_ns() else {
            return Ok(());
        };
        if !self.profiles.launcher || capped {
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
    ) -> ([Instant; 5], bool) {
        let now = release::now();
        let mut targets = [release::instant(now); 5];
        let now = now.ns();
        let cap = self.cap;
        let period = self.interval();
        let pacer = &mut self.runtime.pacing;
        if outputs == 1 {
            pacer.reset_outputs();
            return (targets, false);
        }
        // Only a present ahead of its deadline spaces its outputs inside the
        // cap interval. A slower source keeps its learned cadence.
        let plan = deadline.and_then(|at| {
            pacer.capped(
                now,
                release::time(at).ns(),
                cap * outputs as f64,
                outputs,
                CapMode::DetachedFixed,
            )
        });
        let capped = plan.is_some();
        let plan = plan.or_else(|| pacer.released(now, period, outputs, Start::JustInTime));
        if let Some(batch) = plan {
            for (slot, target) in targets.iter_mut().zip(batch.targets()) {
                *slot = release::instant(Time::from_ns(target));
            }
        }
        (targets, capped)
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
            self.runtime.pacing.complete(release::now().ns(), 0);
        }
    }

    pub(super) unsafe fn free(self, d: &ash::Device) {
        let c = self.counts;
        let _ =
            writeln!(std::io::stderr(),
            "framegen-vulkan: live history={} bypassed={} batches={} generated={} replacements={}",
            c.history, c.bypassed, c.batches, c.generated, c.replacements);
        let _ = writeln!(
            std::io::stderr(),
            "framegen-vulkan: release gate gated={} delayed={} kinds={}",
            self.latency.gated,
            self.latency.delayed,
            self.token.kinds()
        );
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
