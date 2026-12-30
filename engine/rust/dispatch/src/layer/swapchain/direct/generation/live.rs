// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! The scheduling thread owns the active exchange and unpublished replacement.
//! On mixed output only snapshots of submitted work cross to the worker.
use super::{Algorithm, Color, Factory, Generator, Result, Setup, FAILED, UNSUPPORTED};
use crate::{
    feed::Work,
    hold::Point,
    layer::{
        settings::Settings,
        surface::{Frame, Refresh, Trace, Wait},
        swapchain::reflex::Reflex,
    },
    release::{self, Token},
};
use ash::vk;
use fgvk_config::{Entry, Identity};
use fgvk_policy::{
    beat::{source_period, supports_cap, Pace},
    holder::Holder,
    latency::{catch_up, Release},
    lowest::{whole_divisor, Lowest},
    predictor::{Arrival, Slept},
    profile::{CopyMode, Device, Drain, Handoff, Pending, Profile, Resources, Runtime},
    refresh::{AutoCap, Output},
    resample::{self, Grid, Limits},
    source::RateChange,
    steady::Steady,
    Plan, Time,
};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Instant,
};

#[derive(Clone)]
pub(in crate::layer) struct Profiles {
    /// None if the device cannot run the built-in model.
    pub(in crate::layer) sleet: Option<crate::backend::Support>,
    pub(in crate::layer) startup: Profile<'static>,
    settings: Arc<Settings>,
    dll: Option<Arc<str>>,
    gpu: Option<Arc<str>>,
    launcher: bool,
}

/// The built-in model runs at one quality.
fn apply_quality(profile: &mut Profile<'_>, launcher: bool) {
    if launcher && profile.resources.optical_flow {
        profile.resources.scale = 1.0;
        profile.resources.lighter = false;
    }
}

/// The same outputs from another model at that model's quality.
fn with_model(resources: Resources, model: Resources) -> Resources {
    Resources {
        multiplier: resources.multiplier,
        target: resources.target,
        ..model
    }
}

/// During a resize the application can replace many swapchains before
/// presenting once. Keep probes, DLLs and edited models eager so a failed
/// model change can still fall back to the one selected at launch.
fn at_creation(
    algorithm: Algorithm<'_>,
    launcher: bool,
    startup: Resources,
) -> Option<Algorithm<'_>> {
    match algorithm {
        Algorithm::OpticalFlow { .. } if launcher && startup.optical_flow => None,
        _ => Some(algorithm),
    }
}

/// The paths that the profile has named so far. The policy knows each one by
/// its number.
#[derive(Default)]
struct Dlls(Vec<Arc<str>>);

impl Dlls {
    fn number(&mut self, path: &str) -> u32 {
        let known = self.0.iter().position(|p| **p == *path);
        known.unwrap_or_else(|| {
            self.0.push(path.into());
            self.0.len() - 1
        }) as u32
    }

    /// Name the profile's DLL, and return whether its model has one to use.
    fn resolve(&mut self, resources: &mut Resources, path: Option<&str>) -> bool {
        resources.dll = path.map_or(0, |path| self.number(path));
        resources.optical_flow || path.is_some()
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

    /// The model that is selected now can draw into screen images. Frame
    /// generation may still be off, and starts with the next edit.
    pub(super) fn draws_first(&self) -> bool {
        let selected = self.settings.snapshot(true);
        self.sleet.is_some()
            && !self.startup.startup.compatibility
            && selected.is_some_and(|entry| entry.profile().resources.optical_flow)
    }

    /// Where the profile or the environment wants frames copied.
    pub(in crate::layer) fn copy_queue(&self) -> CopyMode {
        let value = std::env::var("FGVK_COPY_QUEUE").ok();
        let chosen = self.startup.startup.copy_queue;
        chosen.with_override(value.as_deref())
    }

    pub(super) fn startable(&self) -> bool {
        let selected = self.settings.snapshot(true);
        self.sleet.is_some()
            || !self.startup.resources.optical_flow
            || !selected.is_some_and(|entry| entry.profile().resources.optical_flow)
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
        self.startup.startup.allow_fp16
    }

    fn algorithm<'a>(
        &self,
        resources: Resources,
        dlls: &'a Dlls,
    ) -> Result<crate::backend::Algorithm<'a>> {
        use crate::backend::Algorithm;
        Ok(match (resources.optical_flow, self.sleet) {
            (true, Some(support)) => Algorithm::OpticalFlow { support },
            (true, None) => return Err(UNSUPPORTED),
            (false, _) => {
                let dll = dlls.0.get(resources.dll as usize).ok_or(UNSUPPORTED)?;
                Algorithm::Lossless(Path::new(dll.as_ref()))
            }
        })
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
            || (!p.resources.optical_flow
                && selected.dll().is_none()
                && !crate::layer::swapchain::watching())
            || (!launcher && p.device.gpu.is_some())
        {
            return Err(UNSUPPORTED);
        }
        if launcher {
            apply_quality(&mut p, true);
            crate::layer::surface::choose_output(p.startup.output);
            log!("framegen-vulkan: Rust profile={:?} active={} multiplier={} target={} builtin={} fp16={} scale={} lighter={} output={:?} compatibility={}",
                selected.name, p.active(), p.resources.multiplier as usize, p.resources.target, p.resources.optical_flow, p.startup.allow_fp16, p.resources.scale, p.resources.lighter, p.startup.output, p.startup.compatibility);
        }
        let dll = selected.dll().map(Arc::from);
        let startup = Profile {
            device: Device { gpu: None },
            ..p
        };
        Ok(Self {
            startup,
            sleet: None,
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

impl Counts {
    /// With NVIDIA's unadvertised compute presentation, keep the initial
    /// history burst on the worker. Forced graphics placement during this
    /// burst coincided with device loss. Once interpolation starts, even
    /// real-only target-rate batches can use the requested graphics queue.
    fn placement_ready(&self, unadvertised: bool) -> bool {
        !unadvertised || self.batches != 0
    }
}

/// How the game handed a source over.
#[derive(Clone, Copy, Default)]
pub(in crate::layer::swapchain::direct) struct Handed {
    /// When its present began, before any wait of the layer.
    pub at: Time,
    /// The effective output mode keeps every image in order.
    pub fifo: bool,
    /// Last scheduled slot of the batch that freed the output set.
    pub waited_for: Option<Time>,
    /// How long the driver blocked its submissions, in ns.
    pub blocked: u64,
    /// When its work came, where the submissions are followed.
    pub work: Option<Work>,
    pub marker: u64,
}

impl Handed {
    /// Waiting for an output set can turn steady presents into alternating
    /// long and short intervals. The source already existed before that wait.
    fn source_time(&self, started: Option<Time>) -> Time {
        started.unwrap_or(self.at)
    }

    /// Only the overlap of a blocked present and late output delivery.
    /// Counting the wait before the slot can hide GPU-limited frames.
    fn overdue(&self, admitted: Time) -> u64 {
        self.waited_for
            .map_or(0, |slot| admitted.since(slot.max(self.at)))
    }
}

/// How one source meets its cap.
#[derive(Clone, Copy)]
pub(in crate::layer::swapchain::direct) struct Turn {
    pub arrival: Instant,
    /// The present returns no earlier. None leaves the cap to the
    /// application's own release wait, or there is no cap.
    pub deadline: Option<Instant>,
    /// Where the application may start its next frame.
    pub release: Point,
    /// The release controller is on, so an unawaited present ID is ignored.
    pub delayed: bool,
}

/// What a target rate asks of one source.
struct Goal {
    target: Option<f64>,
    /// The target, but no more than the display shows.
    shown: Option<f64>,
    /// `Grid` chooses the outputs instead of a fixed multiplier.
    free: bool,
    /// When this frame started, if the beat held it.
    started: Option<Time>,
}

/// Which surface and driver limiter this swapchain's cap follows.
#[derive(Default)]
struct Link {
    refresh: Arc<Refresh>,
    reflex: Option<Arc<Reflex>>,
}

/// A target normally uses whole multiples and a source cap that divides it, so
/// every real frame is shown. FGVK_TARGET_GRID=1 leaves the source uncapped
/// and shows only the real frames that meet an even grid.
pub(super) fn even_grid() -> bool {
    static GRID: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *GRID.get_or_init(|| std::env::var_os("FGVK_TARGET_GRID").is_some_and(|v| v == "1"))
}

#[derive(Default)]
struct Latency {
    release: Release,
    /// Counts presents. Names each one's batch to the predictor.
    source: u64,
    previous: Time,
    /// The latest arrival, for the trace.
    wait: Wait,
    gated: u64,
    delayed: u64,
}

impl Latency {
    /// Tell the predictor about this source. An interval of zero stops it.
    fn arrived(&mut self, token: &Token, arrival: Time, handed: Handed, interval: u64) {
        let previous = std::mem::replace(&mut self.previous, arrival);
        let returned = token.take_returned();
        self.wait = Wait::default();
        if interval == 0 {
            token.gpu.stop();
            return;
        }
        let signed = |at: Time| at.ns() as i64;
        // Another thread may have presented the source before.
        let blocked = handed.blocked.min(handed.at.since(previous));
        let ready = signed(handed.at) - blocked as i64;
        let work = handed.work;
        // A game that prepares several frames at once went on for a later
        // source by now. Its own release can lie before the previous arrival.
        let returned = returned.filter(|r| r.at > previous && r.at <= arrival);
        let arrival = Arrival {
            source: self.source,
            ready,
            first: work.map_or(ready, |w| signed(w.first)),
            dry: work.and_then(|w| w.dry).map_or(0, signed),
            after: returned.and_then(|r| r.prediction?.after(signed(r.at))),
            slept: returned.map_or(Slept::Not, |r| r.slept),
        };
        let time = |ns: i64| ns.max(0) as u64;
        let (last, end) = token.gpu.last().unwrap_or((self.source, 0));
        self.wait = Wait {
            ready: time(ready),
            first: time(arrival.first),
            dry: time(arrival.dry),
            returned: returned.map_or(0, |r| r.at.ns()),
            release: returned
                .and_then(|r| r.prediction)
                .map_or(0, |p| time(p.release)),
            slept: arrival.slept,
            behind: self.source.saturating_sub(last),
            end: time(end),
        };
        token.gpu.arrival(arrival, interval);
    }
}

pub(in crate::layer::swapchain::direct) struct Live {
    pub(in crate::layer::swapchain::direct) runtime: Runtime<'static, Generator>,
    first: Option<Arc<super::First>>,
    profiles: Profiles,
    selected: Option<Arc<Entry>>,
    dlls: Dlls,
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
        color: Color,
        first: Option<Arc<super::First>>,
    ) -> Result<Self> {
        let selected = profiles.settings.snapshot(true);
        let mut dlls = Dlls::default();
        let mut startup = profiles.startup;
        // Checked when the process started.
        dlls.resolve(&mut startup.resources, profiles.dll.as_deref());
        let mut profile = startup;
        if let Some(entry) = &selected {
            let runtime = entry
                .profile()
                .project(profile.startup, Some(profile))
                .runtime;
            profile.resources = runtime.resources;
            if !dlls.resolve(&mut profile.resources, entry.dll()) {
                profile.resources = with_model(profile.resources, startup.resources);
            }
            profile.enabled = runtime.enabled;
            profile.base_fps_cap = runtime.base_fps_cap;
        } else {
            profile.enabled = false;
        }
        apply_quality(&mut profile, profiles.launcher);
        let build = |resources| {
            let algorithm = profiles.algorithm(resources, &dlls)?;
            let extent = app.image_extent;
            let eager = at_creation(algorithm, profiles.launcher, startup.resources);
            Generator::create(
                factory,
                setup,
                color,
                extent,
                resources,
                eager,
                first.clone(),
            )
        };
        let mut generator = build(profile.resources);
        let model = |r: Resources| (r.optical_flow, r.dll);
        if generator.is_err() && model(profile.resources) != model(startup.resources) {
            // An edited model must not cost the game its swapchain.
            log!("framegen-vulkan: the selected model does not start, using the one from the start of the game");
            profile.resources = with_model(profile.resources, startup.resources);
            generator = build(profile.resources);
        }
        let generator = generator?;
        Ok(Self {
            runtime: Runtime::new(profile, profile.reserved(), generator),
            first,
            profiles: profiles.clone(),
            selected,
            dlls,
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
    ) {
        self.link = Link { refresh, reflex };
    }

    /// Consume the ordinary marker once, even when nobody is recording.
    pub(in crate::layer::swapchain::direct) fn take_marker(&self) -> u64 {
        self.link.reflex.as_ref().map_or(0, |r| r.frame())
    }

    /// What the Live panel shows for this present.
    pub(in crate::layer::swapchain::direct) fn frame(
        &self,
        swapchain: vk::SwapchainKHR,
        mode: vk::PresentModeKHR,
        entered: u64,
        reflex: u64,
    ) -> Frame {
        let applied = self.runtime.applied();
        let clock = Trace::arrival_time().saturating_sub(release::now().ns());
        Frame {
            entered,
            reflex,
            swapchain,
            multiplier: if applied.active() { self.fixed } else { 0 },
            mode,
            wait: self.latency.wait.moved(clock),
        }
    }

    /// Batches that may wait for the output worker.
    pub(in crate::layer::swapchain::direct) fn sets(&self) -> usize {
        self.runtime.active().sets
    }

    pub(in crate::layer::swapchain::direct) fn epoch(&self) -> u64 {
        self.counts.replacements
    }

    fn log_cap(&mut self, automatic: bool) {
        let hz = self.auto.refresh().unwrap_or(0.0);
        let fps = if automatic { self.cap } else { 0.0 };
        if (hz - self.logged.0).abs() > 0.5 {
            log!("framegen-vulkan: uncapped auto cap refresh: hz={hz}");
            self.logged.0 = hz;
        }
        if (fps - self.logged.1).abs() > 0.01 {
            if automatic {
                log!(
                    "framegen-vulkan: uncapped auto cap: fps={fps} configured={} reason=refresh",
                    self.runtime.applied().effective_cap()
                );
            }
            self.logged.1 = fps;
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
        handed: Handed,
    ) -> Turn {
        let selected = self.profiles.settings.snapshot(false);
        let admitted = release::now();
        let mut now = admitted;
        self.follow_settings(device, now, selected);
        let p = self.runtime.applied();
        let goal = self.goal(resample, handed.marker);
        let change = self.limit(now, &goal, resample);
        let waits = self.token.active() || self.token.tells();
        let holder = self.holder(goal.started.is_some(), waits);
        let interval = self.interval();
        let deadline = self.runtime.pacing.cap(now.ns(), self.cap, change);
        let gated = gate && (holder == Holder::Driver || waits);
        if gated {
            // The release wait holds at most three intervals.
            if let Some(wake) = catch_up(now.ns(), deadline.return_ns, interval) {
                self.token.slept(Slept::Deadline);
                release::sleep_until(Time::from_ns(wake));
                now = release::now();
            }
            self.latency.gated += 1;
        }
        // A present after its deadline has a negative lead.
        let lead = deadline.return_ns as i64 - now.ns() as i64 - deadline.late_ns as i64;
        let delayed = gate && holder.layer() && interval > 0 && p.active();
        let delay = self.latency.release.update(delayed, lead, interval as i64);
        let due = Time::from_ns(deadline.return_ns);
        let release = due + delay as u64;
        self.latency.source += 1;
        // The slowest source that still meets the target. Without a target,
        // the cap already is that source.
        let slowest = match goal.target.filter(|_| goal.free) {
            _ if !delayed => 0,
            None => interval,
            Some(_) => interval * p.resources.multiplier as u64,
        };
        self.latency.arrived(&self.token, now, handed, slowest);
        let point = Point {
            deadline: release,
            source: self.latency.source,
        };
        self.latency.delayed += u64::from(delay > 0 || self.token.gpu.at(point, now) > release);
        if gate {
            self.token.set_acquire(delayed.then(|| Point {
                deadline: release - interval,
                ..point
            }));
            self.token.set_input(delayed.then_some(point), interval);
        }
        let limits = self.limits(&goal, resample);
        self.batch = self.resample(
            handed.source_time(goal.started),
            handed.overdue(admitted),
            limits,
            handed.fifo.then_some(handed.at),
        );
        Turn {
            arrival: release::instant(now),
            deadline: (interval > 0 && !(gate && holder.elsewhere()) && due > now)
                .then(|| release::instant(due)),
            release: point,
            delayed,
        }
    }

    fn goal(&self, resample: bool, marker: u64) -> Goal {
        let p = self.runtime.applied();
        let target = (p.resources.target > 0).then(|| f64::from(p.resources.target));
        let free = resample && even_grid();
        // Without a refresh limit, more than the display shows would wait.
        let shown = target.map(|t| self.auto.refresh().map_or(t, |hz| hz.min(t)));
        // The game starts its frames on the beat. Without its own start time
        // a source goes by its arrival, which says less about its motion.
        let started = shown
            .filter(|_| resample && !free && p.active() && supports_cap(p.effective_cap()))
            .and(self.link.reflex.as_ref())
            .and_then(|r| r.started(marker));
        Goal {
            target,
            shown,
            free,
            started,
        }
    }

    /// The multiplier and the cap of this source.
    fn limit(&mut self, now: Time, goal: &Goal, resample: bool) -> RateChange {
        let p = self.runtime.applied();
        let exact = goal.started.is_some();
        self.fixed = if exact {
            self.lowest = Lowest::default();
            self.lowest.get()
        } else {
            let target = goal.shown.filter(|_| p.active() && !goal.free);
            self.multiplier(now, target)
        };
        let cap = self.auto.step(
            p.effective_cap(),
            Output {
                per_source: if exact {
                    goal.shown
                        .and_then(|target| whole_divisor(target, p.effective_cap()))
                        .unwrap_or(1)
                } else if goal.target.is_some() && goal.free {
                    1
                } else if resample && goal.target.is_some() && p.active() {
                    self.lowest.cap_multiplier()
                } else {
                    self.fixed
                },
                target: goal.target,
            },
            p.active(),
            || self.link.refresh.hz(),
        );
        self.cap = cap.fps;
        self.log_cap(cap.automatic);
        cap.change
    }

    /// Gives the driver's limiter the cap, and finds who holds the game to it.
    fn holder(&self, beat: bool, waits: bool) -> Holder {
        let sleeps = self.link.reflex.as_ref().is_some_and(|reflex| {
            // The driver must wake the game before the beat.
            let cap = self.cap * if beat { 1.08 } else { 1.0 };
            reflex.observe(self.runtime.applied().active(), cap) && reflex.sleeping()
        });
        Holder::find(sleeps, beat, waits)
    }

    fn limits(&self, goal: &Goal, resample: bool) -> Option<Limits> {
        let p = self.runtime.applied();
        let exact = goal.started.is_some();
        let target = goal.shown.filter(|_| resample && p.active())?;
        Some(Limits {
            target,
            multiplier: if goal.free || exact {
                p.resources.multiplier as usize
            } else {
                self.fixed
            },
            capacity: p.demand(),
            whole: !goal.free,
            exact,
        })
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
        let applied = self.runtime.applied();
        let mut pending = Pending::default();
        if let Some(entry) = &selected {
            // The baseline has no name for the GPU that the game started on.
            next.device.gpu =
                (next.device.gpu != self.profiles.gpu.as_deref()).then_some("changed");
            if !self.dlls.resolve(&mut next.resources, entry.dll()) {
                log!("framegen-vulkan: the profile has no Lossless.dll, keeping the current model");
                next.resources.optical_flow = applied.resources.optical_flow;
                next.resources.dll = applied.resources.dll;
            }
            apply_quality(&mut next, self.profiles.launcher);
            let projection = next.project(applied.startup, Some(applied));
            next = projection.runtime;
            pending = projection.pending;
        }
        self.revision += 1;
        let edit = self.runtime.edit(now.ns(), next, self.revision);
        if let Some(unused) = edit.superseded {
            // SAFETY: a superseded candidate has never received a source.
            unsafe { unused.free(device) };
        }
        let p = edit.update.applied;
        if p.resources.target != 0 && edit.update.cap_changed {
            // A live edit can invalidate the minimum divisor and an active trial.
            self.lowest = Lowest::default();
        }
        log!("framegen-vulkan: live revision={} active={} multiplier={} target={} cap={} restart={} replacement={:?} builtin={}",
            self.revision, p.active(), p.resources.multiplier as usize, p.resources.target, p.effective_cap(),
            pending != Pending::default(), edit.update.replacement, next.resources.optical_flow);
        self.selected = selected;
    }

    /// Outputs per source. The source cap divides the target by it, so every
    /// real frame meets the grid.
    fn multiplier(&mut self, now: Time, target: Option<f64>) -> usize {
        let Some(target) = target else {
            self.lowest = Lowest::default();
            return self.runtime.applied().resources.multiplier as usize;
        };
        let old = self.lowest.get();
        let new = self
            .lowest
            .source_capped(now, target, self.runtime.applied().effective_cap());
        if new != old {
            self.runtime.pacing.reset_outputs();
            log!("framegen-vulkan: target={target} multiplier={new} previous={old}");
        }
        new
    }

    /// This source's outputs at the target rate. The beat goes back to the
    /// limiter, so the game can start its next frame on it.
    fn resample(
        &mut self,
        source: Time,
        wait_ns: u64,
        limits: Option<Limits>,
        fifo_present: Option<Time>,
    ) -> Option<resample::Batch> {
        let link = self.link.reflex.as_ref();
        let Some(limits) = limits else {
            self.grid = Grid::default();
            if let Some(link) = link {
                link.follow(None, false);
            }
            return None;
        };
        let user = self.runtime.applied().effective_cap();
        let steady = limits.exact && whole_divisor(limits.target, user).is_some();
        if let Some(period) = source_period(limits.target, user).filter(|_| limits.exact && !steady)
        {
            // Even five outputs cannot reach this target within the user's cap.
            if let Some(link) = link {
                link.follow_source(period);
            }
            return Some(self.grid.capped_source(source, &limits));
        }
        let batch = self
            .grid
            .with_cap(source, wait_ns, &limits, self.lowest.cap_multiplier());
        if let Some(link) = link.filter(|_| limits.whole) {
            if !supports_cap(user) {
                // A single interval exceeds the beat's 250 ms budget.
                // The ordinary source limiter handles these caps.
                link.follow(None, false);
                return Some(batch);
            }
            let step_ns = (1e9 / limits.target) as u64;
            let least = (limits.target / self.cap.max(1.0) + 0.95) as u64;
            let pace = self.grid.beat().map(|origin| Pace {
                origin,
                step_ns,
                least,
            });
            if let (Some(pace), Some(present)) =
                (pace, fifo_present.filter(|_| steady && !batch.restart))
            {
                if let Some(origin) = link.follow_fifo(pace, source, present) {
                    self.grid.resume_at(origin);
                }
            } else {
                let learn = steady && !batch.restart && fifo_present.is_none() && user == 0;
                link.follow(pace, learn);
            }
        }
        Some(if steady {
            let end = batch.ending_on_real();
            if user == 0 && fifo_present.is_none() {
                end.even_samples()
            } else {
                end
            }
        } else {
            batch
        })
    }

    // The cap's period in nanoseconds, or zero without a cap.
    pub(in crate::layer::swapchain::direct) fn interval(&self) -> u64 {
        if self.cap > 0.0 {
            (1e9 / self.cap) as u64
        } else {
            0
        }
    }

    pub(in crate::layer::swapchain::direct) fn matches_refresh(&self, outputs: usize) -> bool {
        self.link
            .refresh
            .grid()
            .is_some_and(|grid| grid.fills(self.interval(), outputs))
    }

    // Only replacement needs a host observation of the previous transfer.
    // The single-group path uses its real fence. The mixed ring also
    // requires every outstanding worker completion and the last GPU release.
    pub(in crate::layer::swapchain::direct) fn run(
        &mut self,
        owner: &Factory,
        extent: vk::Extent2D,
        source: vk::Image,
        previous: super::Previous<'_>,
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
        let (profiles, dlls) = (&self.profiles, &self.dlls);
        let first = &self.first;
        let handoff = self.runtime.poll(
            release::now().ns(),
            |resources| {
                let algorithm = profiles.algorithm(resources, dlls)?;
                Generator::create(
                    owner,
                    setup,
                    color,
                    extent,
                    resources,
                    Some(algorithm),
                    first.clone(),
                )
            },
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
                    super::Previous::Ring { pending, pool } => {
                        use crate::images::Lane;
                        // A skipped real image can still wait on the old generator
                        // on the private lane after all copies have completed.
                        !pending
                            && [Lane::Copy, Lane::Private].into_iter().all(|lane| {
                                pool.submitted(lane).is_none_or(|(handle, value)| {
                                    value == 0 || reached(handle, value)
                                })
                            })
                    }
                };
                if transferred && old.ready() {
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
                log!("framegen-vulkan: live committed revision={revision}");
            }
            Handoff::NativeWhileDraining => {
                self.counts.bypassed += 1;
                return Ok(0);
            }
            Handoff::Retry(error) => {
                log!("framegen-vulkan: live replacement retry {error:?}");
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
        let resources = self.runtime.applied().resources;
        let generator = self.runtime.active_mut();
        let count = if generator.ensure_attached(|g| {
            let algorithm = profiles.algorithm(resources, dlls)?;
            g.attach(owner, setup, color, extent, resources, algorithm)
        })? {
            generator.run(owner, extent, source, plan, fault, caller)?
        } else {
            None
        };
        let Some(count) = count else {
            self.runtime.admission.transport_failed(release::now().ns());
            self.counts.bypassed += 1;
            return Ok(0);
        };
        // Recovery and warm-up replace the plan.
        self.batch = batch.filter(|_| plan == requested && count == plan.samples().len());
        if count == 1 && requested.samples().len() > 1 {
            log!("framegen-vulkan: recovery midpoint submitted");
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

    /// Whether to place the real frame of the batch that was just submitted.
    pub(in crate::layer::swapchain::direct) fn may_place_real(&self, unadvertised: bool) -> bool {
        self.counts.placement_ready(unadvertised)
            && self.batch.as_ref().is_none_or(|batch| batch.real)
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
        steady: &Steady,
    ) -> Result<()> {
        let Some(period) = steady.usual() else {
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

    /// Output times inside the cap's interval, for a present ahead of its
    /// deadline. None spreads the outputs over the usual gap instead, because
    /// a slower source keeps its own pace.
    pub(in crate::layer::swapchain::direct) fn capped(
        &mut self,
        deadline: Option<Instant>,
        outputs: usize,
    ) -> Option<[Instant; 5]> {
        let pacer = &mut self.runtime.pacing;
        let Some(deadline) = deadline.filter(|_| outputs > 1) else {
            pacer.reset_outputs();
            return None;
        };
        let (now, hz) = (release::now(), self.cap * outputs as f64);
        let batch = pacer.capped(now.ns(), release::time(deadline).ns(), hz, outputs)?;
        let mut times = [release::instant(now); 5];
        for (time, at) in times.iter_mut().zip(batch.targets()) {
            *time = release::instant(Time::from_ns(at));
        }
        Some(times)
    }

    pub(in crate::layer::swapchain::direct) fn delivered(&mut self, generated: usize) {
        if generated > 0 {
            self.counts.delivered += 1;
            if self.profiles.launcher && matches!(self.counts.delivered, 1 | 60 | 300) {
                log!(
                    "framegen-vulkan: Rust delivered generated batches={}",
                    self.counts.delivered
                );
            }
            self.runtime.admission.transport_succeeded();
        }
    }

    pub(super) unsafe fn free(self, d: &ash::Device) {
        let c = self.counts;
        if self.latency.source > 0 || !self.profiles.launcher {
            log!(
                "framegen-vulkan: live history={} bypassed={} batches={} generated={} replacements={}",
                c.history,
                c.bypassed,
                c.batches,
                c.generated,
                c.replacements
            );
            log!(
                "framegen-vulkan: release gate gated={} delayed={} kinds={}",
                self.latency.gated,
                self.latency.delayed,
                self.token.kinds()
            );
        }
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

#[cfg(test)]
mod tests {
    use super::*;
    use fgvk_policy::profile::Multiplier;

    #[test]
    fn only_a_blocked_admission_after_the_last_slot_counts() {
        let mut frame = Handed {
            at: Time::from_ns(100),
            ..Handed::default()
        };
        let admitted = Time::from_ns(200);
        assert_eq!(frame.overdue(admitted), 0);
        for (slot, expected) in [(50, 100), (100, 100), (175, 25), (200, 0), (250, 0)] {
            frame.waited_for = Some(Time::from_ns(slot));
            assert_eq!(frame.overdue(admitted), expected);
        }
    }

    #[test]
    fn admission_stalls_do_not_turn_steady_pairs_into_single_and_triple_outputs() {
        let limits = Limits {
            target: 170.0,
            multiplier: 2,
            capacity: 4,
            whole: true,
            exact: false,
        };
        let mut sources = Grid::default();
        let mut admissions = Grid::default();
        let mut counts = Vec::new();
        for i in 0..40 {
            let at = Time::from_ns(10_000_000 + i * 11_764_706);
            let frame = Handed {
                at,
                waited_for: Some(at + 3_500_000),
                ..Handed::default()
            };
            let admitted = at + (i % 2) * 3_600_000;
            let batch = sources.present(frame.source_time(None), frame.overdue(admitted), &limits);
            assert_eq!(batch.outputs(), if i == 0 { 1 } else { 2 });
            counts.push(admissions.source(admitted, &limits).outputs());
            let started = at - 5_000_000;
            assert_eq!(frame.source_time(Some(started)), started);
        }
        assert!(counts.windows(2).any(|pair| pair == [3, 1]));
    }

    #[test]
    fn only_initial_history_on_the_unadvertised_route_stays_on_the_worker() {
        let mut counts = Counts::default();
        for _ in 0..3 {
            counts.history += 1;
            assert!(!counts.placement_ready(true));
            assert!(counts.placement_ready(false));
        }
        counts.batches += 1;
        assert!(counts.placement_ready(true));
        counts.history += 1;
        assert!(counts.placement_ready(true));
    }

    const RESOURCES: Resources = Resources {
        optical_flow: true,
        dll: 7,
        multiplier: Multiplier::Four,
        scale: 0.5,
        lighter: true,
        target: 0,
    };

    #[test]
    fn only_a_live_swapchain_staying_on_sleet_can_skip_initial_setup() {
        let flow = Algorithm::OpticalFlow {
            support: crate::backend::Support::PLAIN,
        };
        let dll = Algorithm::Lossless(Path::new("Lossless.dll"));
        let lossless = Resources {
            optical_flow: false,
            ..RESOURCES
        };
        assert_eq!(at_creation(flow, true, RESOURCES), None);
        assert_eq!(at_creation(flow, false, RESOURCES), Some(flow));
        assert_eq!(at_creation(flow, true, lossless), Some(flow));
        assert_eq!(at_creation(dll, true, RESOURCES), Some(dll));
        assert_eq!(at_creation(dll, true, lossless), Some(dll));
    }

    #[test]
    fn each_path_has_one_number_and_lossless_needs_a_path() {
        let mut dlls = Dlls::default();
        let mut lossless = Resources {
            optical_flow: false,
            ..RESOURCES
        };
        assert!(!dlls.resolve(&mut lossless, None));
        for (path, number) in [("/a", 0), ("/b", 1), ("/a", 0)] {
            assert!(dlls.resolve(&mut lossless, Some(path)));
            assert_eq!(lossless.dll, number);
            assert_eq!(*dlls.0[number as usize], *path);
        }
        let mut flow = RESOURCES;
        assert!(dlls.resolve(&mut flow, None));
    }

    #[test]
    fn another_model_brings_its_quality_and_keeps_the_outputs() {
        let model = Resources {
            optical_flow: false,
            dll: 1,
            multiplier: Multiplier::Two,
            scale: 1.0,
            lighter: false,
            target: 144,
        };
        let expected = Resources {
            multiplier: Multiplier::Four,
            target: 0,
            ..model
        };
        assert_eq!(with_model(RESOURCES, model), expected);
    }
}
