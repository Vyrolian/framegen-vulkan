// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! The scheduling thread owns the active exchange and unpublished replacement.
//! On mixed output only snapshots of submitted work cross to the worker.
use super::{Algorithm, Color, Factory, FirstDraw, Generator, Result, Setup, FAILED, UNSUPPORTED};
use crate::{
    feed::Work,
    hold::Point,
    layer::{
        settings::Settings,
        surface::{Frame, Refresh, Routes, Trace, Wait},
        swapchain::reflex::{self, Reflex, Timing},
    },
    release::{self, InputHold, Token},
};
use ash::vk::{self, Result as Status};
use fgvk_config::{Entry, Identity};
use fgvk_policy::{
    holder::Holder,
    latency::{catch_up, Release},
    predictor::{Arrival, Slept},
    profile::{CopyMode, Device, Drain, Handoff, Output, Pending, Profile, Resources, Runtime},
    rate::{self, Rate, Route, Source},
    resample,
    steady::Steady,
    tuning::{Rule, Rules},
    Plan, Time,
};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Instant,
};

#[derive(Clone)]
pub(in crate::layer) struct Profiles {
    pub(in crate::layer) live_readings: Option<bool>,
    /// None if the device cannot run the built-in model.
    pub(in crate::layer) sleet: Option<crate::backend::Support>,
    pub(in crate::layer) startup: Profile<'static>,
    pub(in crate::layer) id: u64,
    pub(in crate::layer) gpu_id: u64,
    settings: Arc<Settings>,
    dll: Option<Arc<str>>,
    // Queue enumeration and device creation must see the same settings,
    // even if the configuration is edited between those calls.
    initial: Arc<Entry>,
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

    pub(in crate::layer) fn for_gpu(&self, name: Option<&str>) -> std::result::Result<Self, &str> {
        let p = self.initial.profile_for_gpu(name);
        if let Some(required) = p.device.gpu {
            if name != Some(required) {
                return Err(required);
            }
        }
        let mut device = self.clone();
        device.startup.startup = p.startup;
        device.gpu_id = name.map_or(0, fgvk_policy::tuning::name_id);
        Ok(device)
    }

    pub(super) fn target(&self) -> bool {
        let selected = self.settings.snapshot(true);
        even_grid() && selected.is_some_and(|entry| entry.profile().resources.target > 0)
    }

    /// The model that is selected now can draw into screen images. Frame
    /// generation may still be off, and starts with the next edit.
    pub(super) fn first_draw(&self) -> FirstDraw {
        if self.startup.startup.compatibility {
            return FirstDraw::Disabled;
        }
        match self.settings.snapshot(true) {
            Some(entry) if !entry.profile().resources.optical_flow => FirstDraw::PackedLossless,
            Some(_) if self.sleet.is_some() => FirstDraw::Sleet,
            _ => FirstDraw::Disabled,
        }
    }

    /// Where the profile or the environment wants frames copied.
    pub(in crate::layer) fn copy_queue(&self) -> CopyMode {
        let value = std::env::var("FGVK_COPY_QUEUE").ok();
        let chosen = self.startup.startup.copy_queue;
        chosen.with_override(value.as_deref())
    }

    fn routes(&self, factory: &Factory) -> Routes {
        let options = self.startup.startup;
        let output = if factory.transport().is_some() {
            Output::Dmabuf
        } else if factory.split().is_some() {
            Output::Compute
        } else {
            Output::Graphics
        };
        let requested = self.copy_queue();
        let copies = factory.copy_mode(requested, factory.uses.places);
        let output_auto = options.output == Output::Auto
            && std::env::var_os("FGVK_COMPUTE_PRESENT").is_none()
            && std::env::var_os("FGVK_DMABUF").is_none();
        Routes {
            profile: self.id,
            gpu: self.gpu_id,
            output,
            copies,
            buffered: factory.buffered_copy(),
            isolated: factory.display.is_some(),
            overlap: (factory.display.is_some()
                && std::env::var_os("FGVK_ISOLATED_OVERLAP")
                    .map_or(options.isolated_overlap, |s| s == "1"))
            .then_some(0),
            anti_target: false,
            automatic: u8::from(output_auto)
                | (u8::from(requested == CopyMode::Auto) << 1)
                | (u8::from(options.buffer_copy.is_none()) << 2),
        }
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
            log!("framegen-vulkan: Rust profile={:?} active={} multiplier={} target={} builtin={} fp16={} scale={} lighter={}",
                selected.name, p.active(), p.resources.multiplier as usize, p.resources.target, p.resources.optical_flow, p.startup.allow_fp16, p.resources.scale, p.resources.lighter);
        }
        let dll = selected.dll().map(Arc::from);
        let startup = Profile {
            device: Device { gpu: None },
            ..p
        };
        Ok(Self {
            live_readings: selected.live_readings,
            startup,
            id: fgvk_policy::tuning::name_id(&selected.name),
            gpu_id: 0,
            sleet: None,
            initial: selected,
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
    /// Automatic Target FPS still needs submission timing to detect spare capacity.
    pub measure_rate: bool,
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
    /// Deadline wait inside the preceding present, before the release wait.
    present_wait: u64,
    /// End of the matched Anti-Lag input hold or a unique diagnostic sample.
    anti_lag: Time,
    /// The latest arrival, for the trace.
    wait: Wait,
    gated: u64,
    delayed: u64,
}

/// One snapshot for the cap and the predictor. A completed batch can be
/// missing, or several sources behind the game. Neither proves spare time.
struct Feedback {
    returns: release::Returns,
    last: Option<(u64, i64)>,
    completed_by: Option<Time>,
    /// The matching final GPU timestamp is only for rate selection.
    gpu_end: Option<Time>,
}

impl Feedback {
    fn read(token: &Token, previous: u64) -> Self {
        let returns = token.take_returns();
        let (last, completed_by) = token.gpu.rate_timing(previous);
        Self {
            returns,
            last,
            completed_by,
            gpu_end: None,
        }
    }

    fn spare(&self, latency: &Latency, work: Option<Work>) -> Option<u64> {
        let first = work?.first;
        let idle = match (self.gpu_end, self.last) {
            (Some(end), _) => first.since(end),
            (_, Some((source, end))) if source == latency.source && end > 0 => {
                first.since(Time::from_ns(end as u64))
            }
            // A late check cannot tell us whether the GPU was busy.
            _ => first.since(self.completed_by.filter(|&at| at < first)?),
        };
        let hold = self.returns.held_between(latency.previous, first);
        if idle > 0 && hold.is_none() && latency.present_wait == 0 {
            return None;
        }
        Some(
            idle.min(latency.present_wait.max(hold.unwrap_or(0)))
                .min(first.since(latency.previous)),
        )
    }
}

impl Latency {
    /// At startup the user left input timing to the game. Keep source IDs and
    /// the cap wait for rate feedback, without publishing any release points.
    fn cap_only(&mut self, now: Time, due: Time, measure_rate: bool) -> Turn {
        self.source += 1;
        self.previous = now;
        self.present_wait = 0;
        Turn {
            arrival: release::instant(now),
            deadline: (due > now).then(|| release::instant(due)),
            release: Point {
                deadline: due,
                source: self.source,
            },
            delayed: false,
            measure_rate,
        }
    }

    /// Tell the predictor about this source. An interval of zero stops it.
    fn arrived(
        &mut self,
        token: &Token,
        arrival: Time,
        handed: Handed,
        interval: u64,
        rules: &Rules,
        feedback: Option<Feedback>,
    ) {
        let previous = std::mem::replace(&mut self.previous, arrival);
        self.present_wait = 0;
        self.wait = Wait::default();
        if interval == 0 {
            if feedback.is_none() {
                token.take_returned();
            }
            token.gpu.stop();
            return;
        }
        let (returned, last) = match feedback {
            Some(f) => (f.returns.latest, f.last),
            None => (token.take_returned(), token.gpu.last()),
        };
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
        let (last, end) = last.unwrap_or((self.source, 0));
        self.wait = Wait {
            ready: time(ready),
            first: work.map_or(0, |w| w.first.ns()),
            dry: time(arrival.dry),
            returned: returned.map_or(0, |r| r.at.ns()),
            release: returned
                .and_then(|r| r.prediction)
                .map_or(0, |p| time(p.release)),
            slept: arrival.slept,
            behind: self.source.saturating_sub(last),
            end: time(end),
        };
        token.gpu.arrival_with(arrival, interval, rules);
    }
}

pub(in crate::layer::swapchain::direct) struct Live {
    pub(in crate::layer::swapchain::direct) runtime: Runtime<'static, Generator>,
    first: Option<Arc<super::First>>,
    profiles: Profiles,
    pub(in crate::layer::swapchain::direct) routes: Routes,
    selected: Option<Arc<Entry>>,
    dlls: Dlls,
    color: Color,
    revision: u64,
    counts: Counts,
    link: Link,
    rate: Rate,
    // The effective source cap of the latest present, or zero.
    cap: f64,
    logged: (f64, f64),
    latency: Latency,
    /// This source's outputs at the target rate, until the provider refuses
    /// them or something else is generated.
    batch: Option<resample::Batch>,
    pub(in crate::layer::swapchain::direct) token: Token,
}

impl Live {
    pub(in crate::layer::swapchain::direct) fn optimize_waits(&self) -> bool {
        self.profiles.startup.startup.tuning.rules.optimize_waits()
    }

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
        if matches!(generator, Err(Status::ERROR_DEVICE_LOST)) {
            return Err(Status::ERROR_DEVICE_LOST);
        }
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
            routes: profiles.routes(factory),
            selected,
            dlls,
            color,
            revision: 0,
            counts: Counts::default(),
            link: Link::default(),
            rate: Rate::new(profile.resources.multiplier),
            cap: 0.0,
            logged: (0.0, 0.0),
            latency: Latency::default(),
            batch: None,
            token: Token::default(),
        })
    }

    pub(in crate::layer::swapchain::direct) fn attach(
        &mut self,
        refresh: Arc<Refresh>,
        reflex: Option<Arc<Reflex>>,
    ) {
        if let Some(link) = &reflex {
            link.configure(self.profiles.startup.startup.tuning);
        }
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
        let anti_lag = self.latency.anti_lag;
        let anti_lag_ns = if anti_lag == Time::ZERO {
            0
        } else {
            clock.saturating_add(anti_lag.ns())
        };
        Frame {
            entered,
            anti_lag_ns: if anti_lag_ns <= entered {
                anti_lag_ns
            } else {
                0
            },
            reflex,
            swapchain,
            multiplier: if applied.active() {
                self.rate.fixed()
            } else {
                0
            },
            mode,
            wait: self.latency.wait.moved(clock),
            routes: Some(self.routes),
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
        let hz = self.rate.refresh().unwrap_or(0.0);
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

    pub(in crate::layer::swapchain::direct) fn present_wait(&mut self, ns: u64) {
        self.latency.present_wait = ns;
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
    ) -> Result<Turn> {
        let selected = self.profiles.settings.snapshot(false);
        let admitted = release::now();
        self.latency.anti_lag = Time::ZERO;
        let mut now = admitted;
        self.follow_settings(device, now, selected);
        let p = self.runtime.applied();
        let route = if !resample {
            Route::Fixed
        } else if even_grid() {
            Route::Free
        } else {
            Route::Whole
        };
        let rules = &p.startup.tuning.rules;
        let mut feedback = (gate
            && route == Route::Whole
            && p.resources.target != 0
            && self.rate.needs_feedback()
            && rules[Rule::Multiplier] == 0)
            .then(|| Feedback::read(&self.token, self.latency.source));
        if let Some(f) = feedback.as_mut().filter(|_| handed.work.is_some()) {
            f.gpu_end = self.runtime.active().rate_end(
                device,
                self.latency.source,
                self.latency.previous,
                admitted,
            )?;
        }
        let source = Source {
            at: handed.at,
            admitted,
            spare_ns: feedback
                .as_ref()
                .and_then(|f| f.spare(&self.latency, handed.work)),
            waited_for: handed.waited_for,
            fifo: handed.fifo,
            marker: handed.marker,
        };
        // A matching Anti-Lag INPUT/PRESENT pair dates input, not simulation.
        // Consume it even on a transition frame that cannot use a beat.
        let tells = gate && self.token.tells();
        let anti = tells
            .then(|| self.token.anti_start(handed.at))
            .flatten()
            .filter(|_| {
                p.startup.anti_lag_target
                    && p.active()
                    && rules.optimize_waits()
                    && route == Route::Whole
                    && p.resources.target != 0
                    && self.link.reflex.is_none()
            });
        let timing = anti
            .as_ref()
            .map(|a| a as &dyn rate::Limiter)
            .or_else(|| self.link.reflex.as_deref().map(|r| r as &dyn rate::Limiter));
        let goal = self.rate.limit(
            p,
            route,
            source,
            timing,
            |target, old, new| {
                self.runtime.pacing.reset_outputs();
                log!("framegen-vulkan: target={target} multiplier={new} previous={old}");
            },
            || self.link.refresh.hz(),
        );
        self.cap = goal.cap.fps;
        let automatic = goal.cap.automatic;
        let deadline = self.runtime.pacing.cap(now.ns(), self.cap, goal.cap.change);
        if !rules.optimize_waits() {
            self.batch = self.rate.resample(goal, timing);
            self.log_cap(automatic);
            let measure_rate = route == Route::Whole && self.measure_rate(self.batch.as_ref());
            return Ok(self
                .latency
                .cap_only(now, Time::from_ns(deadline.return_ns), measure_rate));
        }
        let waits = self.token.active() || tells;
        let anti_target = anti.is_some() && goal.started.is_some();
        if self.routes.anti_target != anti_target {
            self.routes.anti_target = anti_target;
            log!("framegen-vulkan: Anti-Lag Target FPS input clock={anti_target}");
        }
        let interval = self.interval();
        let control = self.link.reflex.as_ref().map_or(Timing::None, |link| {
            let eligible = gate
                && goal.started.is_some()
                && !handed.fifo
                && p.effective_cap() == 0
                && interval > 0
                && rules[Rule::Prediction] != 0
                && rules[Rule::ReflexPredict] != 0
                && reflex::prediction_enabled();
            link.control(p.active(), goal.driver_cap(), eligible)
        });
        let predicting = control == Timing::Prediction
            || (anti_target
                && !handed.fifo
                && rules[Rule::Prediction] != 0
                && timing.is_some_and(|t| t.max_fps() == 0));
        let sleeps =
            control == Timing::Driver && self.link.reflex.as_ref().is_some_and(|r| r.sleeping());
        let holder = Holder::find(sleeps, goal.started.is_some(), waits);
        let gated = gate && !anti_target && (holder == Holder::Driver || waits);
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
        let delay = self.latency.release.tuned(
            delayed && goal.can_delay_release(),
            lead,
            interval as i64,
            rules,
        );
        let due = Time::from_ns(deadline.return_ns);
        let release = due + delay as u64;
        self.latency.source += 1;
        let was_predicting = self.token.predicting_input();
        self.token.set_input_hold(if predicting {
            InputHold::Prediction
        } else if gate && !holder.layer() {
            InputHold::Beat
        } else {
            InputHold::Ordinary
        });
        let slowest = goal.prediction_interval(
            predicting || delayed && rules[Rule::Prediction] != 0,
            interval,
        );
        let previous = self.latency.previous;
        self.latency
            .arrived(&self.token, now, handed, slowest, rules, feedback);
        let point = Point {
            deadline: release,
            source: self.latency.source,
        };
        self.latency.delayed += u64::from(delay > 0 || self.token.gpu.at(point, now) > release);
        let started = goal.started;
        if let Some(link) = self
            .link
            .reflex
            .as_ref()
            .filter(|_| predicting || was_predicting)
        {
            link.predict_from(&self.token, point.source, started.filter(|_| predicting));
        }
        self.batch = self.rate.resample(goal, timing);
        self.log_cap(automatic);
        if gate {
            self.token.set_acquire(delayed.then(|| Point {
                deadline: release - interval,
                ..point
            }));
            let marker = self.token.publish_input(
                (delayed || anti_target).then_some(point),
                interval,
                anti.as_ref().filter(|_| anti_target),
                p.startup.tuning,
            );
            if anti_target {
                self.latency.anti_lag = started.unwrap_or_default();
            } else if previous < marker && marker <= handed.at {
                self.latency.anti_lag = marker;
            }
        }
        Ok(Turn {
            arrival: release::instant(now),
            deadline: (interval > 0 && !(gate && holder.elsewhere()) && due > now)
                .then(|| release::instant(due)),
            release: point,
            delayed,
            measure_rate: false,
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
            next.device.gpu = (next.device.gpu != self.profiles.initial.profile().device.gpu)
                .then_some("changed");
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
            self.rate.reset_search();
        }
        log!("framegen-vulkan: live revision={} active={} multiplier={} target={} cap={} restart={} replacement={:?} builtin={}",
            self.revision, p.active(), p.resources.multiplier as usize, p.resources.target, p.effective_cap(),
            pending != Pending::default(), edit.update.replacement, next.resources.optical_flow);
        self.selected = selected;
    }

    // The cap's period in nanoseconds, or zero without a cap.
    pub(in crate::layer::swapchain::direct) fn interval(&self) -> u64 {
        rate::interval(self.cap)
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
        let mut lost = false;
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
                    unsafe { owner.device.get_fence_status(fence) }
                };
                let reached = |timeline, value| {
                    // SAFETY: the mixed release timeline belongs to the
                    // swapchain pool.
                    unsafe { owner.device.get_semaphore_counter_value(timeline) }
                        .map(|done| done >= value)
                };
                let ready = || -> Result<bool> {
                    match previous {
                        super::Previous::Fence(Some(fence)) if !signaled(fence)? => {
                            return Ok(false)
                        }
                        super::Previous::Fence(_) => {}
                        super::Previous::Ring { pending, pool } => {
                            use crate::images::Lane;
                            // A skipped real image can still wait on the old generator
                            // on the private lane after all copies have completed.
                            if pending {
                                return Ok(false);
                            }
                            for lane in [Lane::Copy, Lane::Private] {
                                if let Some((handle, value)) = pool.submitted(lane) {
                                    if value != 0 && !reached(handle, value)? {
                                        return Ok(false);
                                    }
                                }
                            }
                        }
                    }
                    old.ready(signaled)
                };
                match ready() {
                    Ok(true) => Drain::Idle,
                    other => {
                        lost = other == Err(Status::ERROR_DEVICE_LOST);
                        Drain::BackendBusy
                    }
                }
            },
        );
        if lost {
            return Err(Status::ERROR_DEVICE_LOST);
        }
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
            Handoff::Retry(Status::ERROR_DEVICE_LOST) => return Err(Status::ERROR_DEVICE_LOST),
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
                Plan::fixed(most.min(self.rate.fixed() - 1)).unwrap_or_default()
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
        let measure_rate = self.measure_rate(batch.as_ref());
        if let Some(c) = caller
            .as_mut()
            .filter(|_| batch.is_some() && plan == requested)
        {
            c.time_first = true;
            c.time_last |= measure_rate;
        }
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
        generator.rate_source =
            (measure_rate && self.batch.is_some() && count > 0).then_some(self.latency.source);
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

    /// Automatic rate selection uses the last generated image to measure GPU load.
    fn measure_rate(&self, batch: Option<&resample::Batch>) -> bool {
        batch.is_some_and(|b| !b.exact)
            && self.rate.needs_feedback()
            && self.runtime.applied().startup.tuning.rules[Rule::Multiplier] == 0
    }

    /// Before submission, decide which output will determine readiness.
    pub(in crate::layer::swapchain::direct) fn planned(&self) -> Option<&resample::Batch> {
        self.batch.as_ref()
    }

    /// What to show of the last source at a target rate. None shows the
    /// real frame after whatever was generated.
    pub(in crate::layer::swapchain::direct) fn resampled(&mut self) -> Option<resample::Batch> {
        let batch = self.batch.take();
        if batch.is_none() {
            self.rate.shown();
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
    use crate::hold::Returned;
    use fgvk_policy::profile::Multiplier;

    #[test]
    fn the_instance_keeps_separate_device_choices_and_rejects_a_mismatched_pin() {
        let path = std::env::temp_dir().join(format!(
            "fgvk-device-{}-{}.toml",
            std::process::id(),
            crate::layer::surface::monotonic()
        ));
        std::fs::write(&path, "version=2\n[gpu_settings.A]\ncopy_queue='encode'\n[gpu_settings.B]\noutput_route='graphics'\n[[profile]]\nname='Auto'\n[[profile]]\nname='Only A'\ngpu='A'\n").unwrap();
        let load = |name: &str| {
            let settings = Settings::open(
                path.clone(),
                Identity {
                    requested: Some(name.into()),
                    ..Default::default()
                },
            )
            .unwrap();
            Profiles::select(settings, true).unwrap()
        };
        let auto = load("Auto");
        let b = auto.for_gpu(Some("B")).unwrap();
        let a = auto.for_gpu(Some("A")).unwrap();
        assert_eq!(b.startup.startup.output, Output::Graphics);
        assert_eq!(a.startup.startup.output, Output::Auto);
        assert_eq!(a.startup.startup.copy_queue, CopyMode::Encode);
        assert_eq!(b.startup.startup.copy_queue, CopyMode::Auto);
        assert_ne!(a.gpu_id, b.gpu_id);
        let pinned = load("Only A");
        assert!(pinned.for_gpu(Some("A")).is_ok());
        assert!(matches!(pinned.for_gpu(Some("B")), Err("A")));
        assert!(matches!(pinned.for_gpu(None), Err("A")));
    }

    #[test]
    fn cap_only_keeps_the_deadline_and_measured_wait_without_an_extra_hold() {
        let mut latency = Latency::default();
        let now = Time::from_ns(100);
        let turn = latency.cap_only(now, now + 12, true);
        assert_eq!(turn.release.source, 1);
        assert_eq!(turn.deadline, Some(release::instant(now + 12)));
        assert!(!turn.delayed && turn.measure_rate);
        latency.present_wait = 12;
        let token = Token::default();
        token.gpu.batch_end(1, now + 4);
        let work = Work {
            first: now + 12,
            dry: None,
        };
        assert_eq!(
            Feedback::read(&token, 1).spare(&latency, Some(work)),
            Some(8)
        );
        let turn = latency.cap_only(now + 30, now + 30, false);
        assert_eq!(turn.release.source, 2);
        assert_eq!(latency.present_wait, 0);
        assert_eq!(turn.deadline, None);
        assert!(!turn.delayed && !turn.measure_rate);
    }

    #[test]
    fn credit_only_the_cap_time_that_the_gpu_can_spare() {
        let time = Time::from_ns;
        let latency = Latency {
            source: 42,
            previous: time(100),
            ..Latency::default()
        };
        let work = Some(Work {
            first: time(120),
            dry: None,
        });
        let token = Token::default();
        let held = Returned {
            at: time(118),
            cap_ns: 8,
            prediction: None,
            slept: Slept::Deadline,
        };
        token.went_on(held);
        token.gpu.batch_end(42, time(114));
        let mut feedback = Feedback::read(&token, 42);
        assert_eq!(feedback.spare(&latency, work), Some(6));
        feedback.gpu_end = Some(time(110));
        assert_eq!(feedback.spare(&latency, work), Some(8));
        feedback.gpu_end = Some(time(123));
        assert_eq!(feedback.spare(&latency, work), Some(0));
        feedback.gpu_end = None;
        feedback.last = Some((42, 103));
        assert_eq!(feedback.spare(&latency, work), Some(8));
        assert_eq!(feedback.spare(&latency, None), None);
        feedback.last = Some((41, 103));
        assert_eq!(feedback.spare(&latency, work), None);
        feedback.completed_by = Some(time(121));
        assert_eq!(feedback.spare(&latency, work), None);
        feedback.gpu_end = Some(time(115));
        assert_eq!(feedback.spare(&latency, work), Some(5));
        feedback.gpu_end = None;
        feedback.completed_by = Some(time(117));
        assert_eq!(feedback.spare(&latency, work), Some(3));
        feedback.last = Some((42, 123));
        assert_eq!(feedback.spare(&latency, work), Some(0));
        feedback.last = Some((42, 103));
        token.went_on(Returned {
            slept: Slept::Prediction,
            ..held
        });
        feedback.returns = token.take_returns();
        assert_eq!(feedback.spare(&latency, work), Some(0));
        feedback.returns = token.take_returns();
        assert_eq!(feedback.spare(&latency, work), None);
        let present = Latency {
            present_wait: 7,
            ..latency
        };
        assert_eq!(feedback.spare(&present, work), Some(7));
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
