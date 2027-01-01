// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Readings for the settings window's Live panel, in the snapshot format of
//! docs/spec/diagnostics.md. One private file per process is replaced once a
//! second. Presenting threads only enqueue small records.
use super::trace::{now, Tag};
use ash::vk::{self, Handle};
use fgvk_policy::predictor::Slept;
use std::{
    collections::VecDeque,
    fmt::Write as _,
    sync::mpsc::{self, RecvTimeoutError, SyncSender},
    thread::{self, JoinHandle},
    time::Duration,
};

mod folder;
mod stats;
use folder::Folder;
pub(in crate::layer) use folder::Mismatch;
use stats::Stats;

const SECOND: u64 = 1_000_000_000;
/// The panel compares a window with the one before it.
const WINDOWS: usize = 3;
const WINDOW_BYTES: usize = 512 * 1024;
const HISTORY: usize = 256;
const ROLLING: usize = 32_768;

/// Route selected at swapchain creation, after driver and surface fallback.
#[derive(Clone, Copy)]
pub(in crate::layer) struct Routes {
    pub profile: u64,
    pub gpu: u64,
    pub output: fgvk_policy::profile::Output,
    pub copies: fgvk_policy::profile::CopyMode,
    pub buffered: bool,
    pub automatic: u8,
    pub isolated: bool,
    pub overlap: Option<u64>,
    pub anti_target: bool,
}

/// One application present. `multiplier` is zero while generation is off.
#[derive(Clone, Copy, Default)]
pub(in crate::layer) struct Frame {
    pub entered: u64,
    pub anti_lag_ns: u64,
    /// A single unpaired input can lack a timestamp while Anti-Lag remains active.
    pub anti_active: bool,
    pub reflex: u64,
    pub swapchain: vk::SwapchainKHR,
    pub multiplier: usize,
    pub mode: vk::PresentModeKHR,
    pub wait: Wait,
    pub routes: Option<Routes>,
}

/// What the layer's own wait knew about a source. All zero without one, and
/// each time is zero if unknown.
#[derive(Clone, Copy, Default)]
pub(in crate::layer) struct Wait {
    /// The hand-over, without the time in which the driver blocked it.
    pub ready: u64,
    /// The first submission of work, and the latest one that found the GPU idle.
    pub first: u64,
    pub dry: u64,
    /// When the game went on, and the release that was predicted for it.
    pub returned: u64,
    pub release: u64,
    /// What it slept for until then.
    pub slept: Slept,
    /// The newest finished batch: how many sources before this one, and its end.
    pub behind: u64,
    pub end: u64,
}

impl Wait {
    /// The layer counts from its own start, the trace on CLOCK_MONOTONIC.
    pub fn moved(mut self, by: u64) -> Self {
        for at in [
            &mut self.ready,
            &mut self.first,
            &mut self.dry,
            &mut self.returned,
            &mut self.release,
            &mut self.end,
        ] {
            if *at != 0 {
                *at += by;
            }
        }
        self
    }
}

/// Why generated outputs were not presented.
#[derive(Clone, Copy)]
pub(in crate::layer) enum Skip {
    Readiness,
    Replaced,
}

/// A feedback request. `clock` samples the compositor's presentation clock
/// within `span` nanoseconds after `at` on the host clock.
#[derive(Clone, Copy, Default)]
pub(super) struct Request {
    pub id: u64,
    pub at: u64,
    pub clock: u64,
    pub span: u64,
}

pub(super) enum Event {
    Simulation {
        swapchain: vk::SwapchainKHR,
        id: u64,
        at: u64,
    },
    Source(Tag, Frame),
    Identify(Tag, Frame),
    // Start of the driver call and its planned slot (zero if unscheduled).
    Output(Tag, vk::PresentModeKHR, u64, u64),
    Copy {
        context: u64,
        ordinal: u64,
        ticks: [u64; 2],
        period: f32,
    },
    Skipped(Tag, usize, Skip),
    Requested(Tag, u64),
    Presented {
        tag: Tag,
        request: Request,
        at: u64,
        refresh: u32,
        flags: u32,
    },
    Discarded(Tag, u64),
}

#[derive(Clone, Copy, Default)]
struct Mean {
    sum: f64,
    count: u64,
}

impl Mean {
    fn add(&mut self, value: f64) {
        self.sum += value;
        self.count += 1;
    }

    fn remove(&mut self, value: f64) {
        self.count -= 1;
        self.sum = if self.count == 0 {
            0.0
        } else {
            self.sum - value
        };
    }
}

#[derive(Clone, Copy, Default)]
struct Marker {
    swapchain: vk::SwapchainKHR,
    id: u64,
    at: u64,
}

#[derive(Clone, Copy, Default)]
struct Source {
    context: u64,
    ordinal: u64,
    entered: u64,
    anti_lag_ns: u64,
    simulation: u64,
}

const SIMULATION: usize = 0;
const APPLICATION: usize = 2;

/// LiveLatency. The application's Reflex ID joins its simulation marker to
/// every output of that source. Feedback supplies the end on screen.
struct Latency {
    context: u64,
    multiplier: Option<usize>,
    first: u64,
    markers: [Marker; HISTORY],
    sources: [Source; HISTORY],
    anti_active: bool,
    stats: Stats,
    session: [Mean; 4],
    recent: [Mean; 4],
    samples: VecDeque<(u64, f64, usize)>,
}

impl Default for Latency {
    fn default() -> Self {
        Self {
            context: 0,
            multiplier: None,
            first: 0,
            markers: [Marker::default(); HISTORY],
            sources: [Source::default(); HISTORY],
            anti_active: false,
            stats: Stats::default(),
            session: Default::default(),
            recent: Default::default(),
            samples: VecDeque::new(),
        }
    }
}

impl Latency {
    fn mode(&mut self, context: u64, first: u64, multiplier: usize) {
        if self.context != context || self.multiplier != Some(multiplier) {
            self.stats = Stats::default();
        }
        if self.multiplier != Some(multiplier) {
            self.session = Default::default();
            self.recent = Default::default();
            self.samples.clear();
        }
        self.multiplier = Some(multiplier);
        self.context = context;
        self.first = first;
    }

    fn simulation(&mut self, swapchain: vk::SwapchainKHR, id: u64, at: u64) {
        let slot = &mut self.markers[id as usize % HISTORY];
        if slot.swapchain != swapchain || slot.id != id {
            *slot = Marker { swapchain, id, at };
        } else if slot.at != at {
            // Two starts for one frame. Neither is trustworthy.
            slot.at = 0;
        }
    }

    fn source(&mut self, tag: Tag, frame: Frame) {
        // A newer swapchain takes over. An older one can still be draining.
        if self.multiplier.is_none()
            || tag.context > self.context
            || tag.context == self.context && self.multiplier != Some(frame.multiplier)
        {
            self.mode(tag.context, tag.source, frame.multiplier);
        }
        if tag.context != self.context || tag.source < self.first {
            return;
        }
        if self.anti_active && !frame.anti_active {
            // Older outputs and their callbacks may still arrive after the switch.
            for source in &mut self.sources {
                source.anti_lag_ns = 0;
            }
            self.stats.clear_anti_lag();
        }
        self.anti_active = frame.anti_active;
        let mut simulation = 0;
        let slot = &mut self.markers[frame.reflex as usize % HISTORY];
        if frame.reflex != 0 && slot.swapchain == frame.swapchain && slot.id == frame.reflex {
            if slot.at <= frame.entered {
                simulation = slot.at;
            }
            *slot = Marker::default();
        }
        self.sources[tag.source as usize % HISTORY] = Source {
            context: tag.context,
            ordinal: tag.source,
            entered: frame.entered,
            anti_lag_ns: if frame.anti_active && frame.anti_lag_ns <= frame.entered {
                frame.anti_lag_ns
            } else {
                0
            },
            simulation,
        };
    }

    fn presented(&mut self, tag: Tag, request: Request, at: u64, now: u64) -> [Option<u64>; 3] {
        if tag.context != self.context
            || tag.source < self.first
            || request.clock == 0
            || at < request.clock
        {
            return [None; 3];
        }
        let source = self.sources[tag.source as usize % HISTORY];
        if source.context != tag.context
            || source.ordinal != tag.source
            || source.entered == 0
            || source.entered > request.at
        {
            return [None; 3];
        }
        // Both presentation times share the compositor's clock. Bridge it to
        // the host clock at the midpoint of the interval around its sample.
        let screen = (at - request.clock) as f64 + request.span as f64 / 2.0;
        let output = usize::from(tag.generated != 0);
        self.expire(now);
        let application = screen + (request.at - source.entered) as f64;
        self.add(now, APPLICATION + output, application);
        let simulation =
            (source.simulation != 0).then(|| screen + (request.at - source.simulation) as f64);
        if let Some(ns) = simulation {
            self.add(now, SIMULATION + output, ns);
        }
        // The ordered statistics reader decides whether the timestamps of
        // this output are usable. The legacy means above retain both roles.
        if output == 0 {
            let anti_lag = (source.anti_lag_ns != 0)
                .then(|| screen + (request.at - source.anti_lag_ns) as f64);
            [simulation, Some(application), anti_lag].map(|ns| ns.map(|v| v.round() as u64))
        } else {
            [None; 3]
        }
    }

    fn add(&mut self, now: u64, series: usize, ns: f64) {
        if self.samples.len() == ROLLING {
            self.pop();
        }
        let ms = ns / 1e6;
        self.session[series].add(ms);
        self.recent[series].add(ms);
        self.samples.push_back((now, ms, series));
    }

    fn pop(&mut self) {
        if let Some((_, ms, series)) = self.samples.pop_front() {
            self.recent[series].remove(ms);
        }
    }

    fn expire(&mut self, now: u64) {
        while self
            .samples
            .front()
            .is_some_and(|&(at, ..)| now.saturating_sub(at) >= 5 * SECOND)
        {
            self.pop();
        }
    }

    fn write(&mut self, out: &mut String, now: u64) {
        self.expire(now);
        for (name, start) in [("simulation", SIMULATION), ("application", APPLICATION)] {
            let _ = write!(out, "fgvk-live-latency version=2 {name}");
            for (output, role) in ["real", "generated"].iter().enumerate() {
                let _ = write!(out, " {role}");
                for mean in [self.session[start + output], self.recent[start + output]] {
                    let _ = match mean.count {
                        0 => write!(out, " -"),
                        n => write!(out, " {:.4}", mean.sum / n as f64),
                    };
                }
            }
            out.push('\n');
        }
    }
}

const MODES: [&str; 6] = [
    "immediate",
    "mailbox",
    "fifo",
    "fifo_relaxed",
    "fifo_latest_ready",
    "other",
];

fn mode_slot(mode: vk::PresentModeKHR) -> usize {
    match mode.as_raw() {
        raw @ 0..=3 => raw as usize,
        1_000_361_000 => 4,
        _ => 5,
    }
}

/// Counts of one swapchain during one window.
#[derive(Default)]
struct Window {
    routes: Option<Routes>,
    context: u64,
    multiplier: usize,
    sources: u64,
    outputs: u64,
    skipped: [u64; 2],
    application: [u64; 6],
    real: [u64; 6],
    generated: [u64; 6],
}

fn modes(out: &mut String, key: &str, counts: &[u64; 6]) {
    let _ = write!(out, " {key}=");
    let mut separator = "";
    for (name, count) in MODES.iter().zip(counts).filter(|(_, &n)| n != 0) {
        let _ = write!(out, "{separator}{name}:{count}");
        separator = ",";
    }
    if separator.is_empty() {
        out.push('-');
    }
}

impl Window {
    /// The fields of `operation=pacing-profile` that the panel reads.
    fn summary(&self, elapsed: u64) -> String {
        let mut out = format!(
            "framegen-vulkan: present diagnostics: operation=pacing-profile version=2 context={} pid={} window_ms={:.3} sources={} output_attempts={} generated_skip_readiness={} generated_skip_expedite=0 generated_skip_give_up=0 generated_skip_acquire=0 generated_skip_mailbox={} generated_skip_other=0 internal_images=1 frame_generation_enabled={} configured_multiplier={}",
            self.context,
            std::process::id(),
            elapsed as f64 / 1e6,
            self.sources,
            self.outputs,
            self.skipped[Skip::Readiness as usize],
            self.skipped[Skip::Replaced as usize],
            u8::from(self.multiplier != 0),
            self.multiplier.max(1),
        );
        modes(&mut out, "application_present_modes", &self.application);
        modes(&mut out, "real_present_modes", &self.real);
        modes(&mut out, "generated_present_modes", &self.generated);
        if let Some(r) = self.routes {
            let _ = write!(
                out,
                "\nfgvk-queues-v1 {} {} {} {:?} {:?} {} {}",
                self.context,
                r.profile,
                r.gpu,
                r.output,
                r.copies,
                u8::from(r.buffered),
                r.automatic
            );
            let device = if r.isolated { "separate" } else { "game" };
            let _ = write!(out, "\nfgvk-device-v1 {} {device} ", self.context);
            if let Some(count) = r.overlap {
                let _ = write!(out, "{count}");
            } else {
                out.push_str("off");
            }
            let _ = write!(out, " {}", u8::from(r.anti_target));
        }
        out.push('\n');
        out
    }
}

/// Everything the writer thread owns.
#[derive(Default)]
struct Readings {
    // Markers arrive before the first source identifies its context.
    markers: VecDeque<Marker>,
    latencies: VecDeque<Box<Latency>>,
    selected: u64,
    current: Vec<Window>,
    pending: String,
    finished: VecDeque<String>,
    started: u64,
    last: u64,
}

impl Readings {
    fn stats(&mut self, tag: Tag) -> Option<&mut Stats> {
        self.latencies
            .iter_mut()
            .find(|l| l.context == tag.context && tag.source >= l.first)
            .map(|l| &mut l.stats)
    }

    fn source(&mut self, tag: Tag, frame: Frame) {
        let mut latency = self
            .latencies
            .iter()
            .position(|l| l.context == tag.context)
            .and_then(|index| self.latencies.remove(index))
            .unwrap_or_default();
        if frame.reflex != 0 {
            if let Some(index) = self
                .markers
                .iter()
                .position(|m| m.swapchain == frame.swapchain && m.id == frame.reflex)
            {
                let marker = self.markers.remove(index).unwrap();
                latency.simulation(marker.swapchain, marker.id, marker.at);
            }
        }
        latency.source(tag, frame);
        // Keep short-lived auxiliary swapchains from retaining unbounded history.
        if self.latencies.len() == 8 {
            self.latencies.pop_front();
        }
        self.latencies.push_back(latency);
    }

    fn window(&mut self, context: u64) -> &mut Window {
        let index = self.current.iter().position(|w| w.context == context);
        let index = index.unwrap_or_else(|| {
            self.current.push(Window {
                context,
                ..Default::default()
            });
            self.current.len() - 1
        });
        &mut self.current[index]
    }

    fn line(&mut self, event: std::fmt::Arguments<'_>) {
        if self.pending.len() < WINDOW_BYTES {
            let _ = writeln!(self.pending, "framegen-vulkan: present diagnostics: operation=pacing-profile-wayland version=2 pid={} surface_token=1 {event}", std::process::id());
        }
    }

    fn apply(&mut self, event: Event, now: u64) {
        match event {
            Event::Simulation { swapchain, id, at } => {
                if let Some(old) = self
                    .markers
                    .iter_mut()
                    .find(|m| m.swapchain == swapchain && m.id == id)
                {
                    if old.at != at {
                        old.at = 0;
                    }
                } else {
                    if self.markers.len() == HISTORY {
                        self.markers.pop_front();
                    }
                    self.markers.push_back(Marker { swapchain, id, at });
                }
            }
            Event::Identify(tag, frame) => self.source(tag, frame),
            Event::Source(tag, frame) => {
                self.source(tag, frame);
                if let Some(stats) = self.stats(tag) {
                    stats.game(now, frame.entered);
                }
                let window = self.window(tag.context);
                window.sources += 1;
                window.multiplier = frame.multiplier;
                window.routes = frame.routes;
                window.application[mode_slot(frame.mode)] += 1;
            }
            Event::Output(tag, mode, started, scheduled) => {
                if let Some(l) = self
                    .latencies
                    .iter_mut()
                    .find(|l| l.context == tag.context && tag.source >= l.first)
                {
                    let source = l.sources[tag.source as usize % HISTORY];
                    let times = if source.context == tag.context && source.ordinal == tag.source {
                        [source.entered, source.anti_lag_ns]
                    } else {
                        [0, 0]
                    };
                    l.stats.output(now, tag, started, scheduled, times);
                }
                let window = self.window(tag.context);
                window.outputs += 1;
                let slot = mode_slot(mode);
                if tag.generated == 0 {
                    window.real[slot] += 1;
                } else {
                    window.generated[slot] += 1;
                }
            }
            Event::Copy {
                context,
                ordinal,
                ticks,
                period,
            } => {
                if let Some(l) = self.latencies.iter_mut().find(|l| l.context == context) {
                    l.stats.copy(now, ordinal, ticks, period);
                }
            }
            Event::Skipped(tag, count, reason) => {
                if let Some(stats) = self.stats(tag) {
                    stats.skipped(now, tag.source, count);
                }
                self.window(tag.context).skipped[reason as usize] += count as u64;
            }
            Event::Requested(tag, id) => {
                if let Some(stats) = self.stats(tag) {
                    stats.request(now, tag, id);
                }
                self.line(format_args!(
                    "event=request feedback={id} context={} source={} generated={}",
                    tag.context,
                    tag.source,
                    u8::from(tag.generated != 0)
                ));
            }
            Event::Presented {
                tag,
                request,
                at,
                refresh,
                flags,
            } => {
                if let Some(latency) = self.latencies.iter_mut().find(|l| l.context == tag.context)
                {
                    let times = latency.presented(tag, request, at, now);
                    latency
                        .stats
                        .answer(now, request.id, Some((at, flags)), request.clock, times);
                }
                self.line(format_args!(
                    "event=presented feedback={} presented_ns={at} refresh_ns={refresh} flags={flags}",
                    request.id
                ));
            }
            Event::Discarded(tag, id) => {
                if let Some(stats) = self.stats(tag) {
                    stats.feedback(now, id, None);
                }
                self.line(format_args!("event=discarded feedback={id}"));
            }
        }
    }

    /// Ends the window and returns the next snapshot, once a source arrived.
    /// The panel follows one swapchain, so report only the busiest.
    fn snapshot(&mut self, now: u64) -> Option<String> {
        let elapsed = now - self.started;
        self.started = now;
        let busiest = std::mem::take(&mut self.current)
            .into_iter()
            .filter(|w| w.sources != 0)
            .max_by_key(|w| (w.sources, w.context));
        if let Some(window) = busiest {
            self.selected = window.context;
            let mut lines = std::mem::take(&mut self.pending);
            lines.push_str(&window.summary(elapsed));
            if self.finished.len() == WINDOWS {
                self.finished.pop_front();
            }
            self.finished.push_back(lines);
            self.last = now;
        } else if self.last == 0 {
            return None;
        }
        let mut out = String::new();
        if let Some(latency) = self
            .latencies
            .iter_mut()
            .find(|l| l.context == self.selected)
        {
            latency.write(&mut out, now);
            latency.stats.write(&mut out, now, self.selected);
        } else {
            Latency::default().write(&mut out, now);
        }
        if now - self.last >= 2 * SECOND {
            out.push_str("fgvk-live-idle\n");
        } else {
            out.extend(self.finished.iter().map(String::as_str));
        }
        Some(out)
    }
}

pub(in crate::layer) struct Live {
    events: Option<SyncSender<Event>>,
    writer: Option<JoinHandle<()>>,
}

impl Live {
    pub(super) fn open() -> Option<Self> {
        let Some(folder) = Folder::open() else {
            log!("framegen-vulkan: Live readings unavailable: no private runtime folder");
            return None;
        };
        let (events, records) = mpsc::sync_channel::<Event>(4096);
        let writer = thread::Builder::new()
            .name("fgvk-live".into())
            .spawn(move || {
                let mut readings = Readings {
                    started: now(),
                    ..Default::default()
                };
                loop {
                    let due = readings.started + SECOND;
                    match records.recv_timeout(Duration::from_nanos(due.saturating_sub(now()))) {
                        Ok(event) => readings.apply(event, now()),
                        Err(RecvTimeoutError::Timeout) => {}
                        Err(RecvTimeoutError::Disconnected) => break,
                    }
                    let now = now();
                    if now >= due {
                        if let Some(text) = readings.snapshot(now) {
                            folder.replace(text.as_bytes());
                        }
                    }
                }
            })
            .ok()?;
        Some(Self {
            events: Some(events),
            writer: Some(writer),
        })
    }

    pub(super) fn send(&self, event: Event) {
        if let Some(events) = &self.events {
            // A full queue loses a reading, never a frame.
            let _ = events.try_send(event);
        }
    }

    pub(in crate::layer) fn simulation(&self, swapchain: vk::SwapchainKHR, id: u64) {
        if id != 0 && !swapchain.is_null() {
            let at = now();
            self.send(Event::Simulation { swapchain, id, at });
        }
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        // The writer removes its file when the queue closes.
        self.events.take();
        if let Some(writer) = self.writer.take() {
            let _ = writer.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: u64 = 1_000_000;
    const MAILBOX: vk::PresentModeKHR = vk::PresentModeKHR::MAILBOX;

    fn tag(context: u64, source: u64, generated: usize) -> Tag {
        Tag {
            context,
            source,
            ordinal: 0,
            generated,
            skipped: 0,
        }
    }

    fn frame(reflex: u64, multiplier: usize) -> Frame {
        Frame {
            entered: 11 * MS,
            reflex,
            multiplier,
            mode: MAILBOX,
            ..Default::default()
        }
    }

    const REQUEST: Request = Request {
        id: 1,
        at: 12 * MS,
        clock: 10 * MS,
        span: 2 * MS,
    };

    fn written(latency: &mut Latency, now: u64) -> String {
        let mut out = String::new();
        latency.write(&mut out, now);
        out.replace(".0000", "")
    }

    #[test]
    fn anti_lag_is_independent_of_simulation_and_rejects_reversed_times() {
        let mut l = Latency::default();
        let source = tag(17, 1, 0);
        l.source(
            source,
            Frame {
                anti_lag_ns: 7 * MS,
                anti_active: true,
                ..frame(0, 2)
            },
        );
        assert_eq!(
            l.presented(source, REQUEST, 12 * MS, 16 * MS),
            [None, Some(4 * MS), Some(8 * MS)]
        );
        assert_eq!(
            l.presented(tag(17, 1, 1), REQUEST, 12 * MS, 16 * MS),
            [None; 3]
        );
        l.source(
            source,
            Frame {
                anti_lag_ns: 13 * MS,
                anti_active: true,
                ..frame(0, 2)
            },
        );
        assert_eq!(
            l.presented(source, REQUEST, 12 * MS, 16 * MS),
            [None, Some(4 * MS), None]
        );
    }

    #[test]
    fn switching_anti_lag_off_clears_only_its_live_readings() {
        let mut r = Readings::default();
        let real = |id| Tag {
            ordinal: id,
            ..tag(17, id, 0)
        };
        let input = |ns| Frame {
            anti_active: true,
            anti_lag_ns: ns,
            ..frame(0, 2)
        };
        let shown = |id| Event::Presented {
            tag: real(id),
            request: Request { id, ..REQUEST },
            at: (11 + id) * MS,
            refresh: 0,
            flags: 7,
        };
        for id in 1..=3 {
            r.apply(Event::Source(real(id), input(7 * MS)), 12 * MS);
            r.apply(Event::Output(real(id), MAILBOX, 12 * MS, 0), 12 * MS);
            r.apply(Event::Requested(real(id), id), 12 * MS);
        }
        r.apply(shown(1), 14 * MS);
        r.apply(shown(3), 15 * MS); // waiting for feedback 2
        r.apply(Event::Source(real(4), input(0)), 16 * MS);
        let active = r.snapshot(17 * MS).unwrap();
        // An ambiguous input association must not be mistaken for Off.
        assert_eq!(active.matches("submit_count=3 screen_count=1").count(), 2);

        r.apply(Event::Source(real(5), frame(0, 2)), 18 * MS);
        r.apply(shown(2), 19 * MS);
        let off = r.snapshot(20 * MS).unwrap();
        assert_eq!(
            off.matches("submit_count=0 screen_count=0 submit=- screen=-")
                .count(),
            2
        );
        assert_eq!(off.matches("latency=3 ").count(), 2);
        assert_eq!(off.matches("delay=1000,1000,1000").count(), 2);

        r.apply(Event::Source(real(6), input(10 * MS)), 21 * MS);
        r.apply(Event::Output(real(6), MAILBOX, 12 * MS, 0), 21 * MS);
        let on = r.snapshot(22 * MS).unwrap();
        assert_eq!(
            on.matches("submit_count=1 screen_count=0 submit=2000,2000,2000 screen=-")
                .count(),
            2
        );
    }

    #[test]
    fn latency_matches_the_reference_and_resets_at_a_mode_boundary() {
        let mut latency = Latency::default();
        let none = vk::SwapchainKHR::null();
        let start = 20 * SECOND;
        let shown = |delay: u64| (10 + delay) * MS;
        latency.simulation(none, 91, 9 * MS);
        latency.source(tag(17, 1, 0), frame(91, 2));
        latency.source(tag(17, 2, 0), frame(0, 2));
        latency.presented(tag(17, 1, 0), REQUEST, shown(2), start);
        latency.presented(tag(17, 1, 1), REQUEST, shown(3), start);
        latency.presented(tag(17, 2, 0), REQUEST, shown(6), start + 2 * SECOND);
        assert_eq!(
            written(&mut latency, start + 2 * SECOND),
            "fgvk-live-latency version=2 simulation real 6 6 generated 7 7\n\
             fgvk-live-latency version=2 application real 6 6 generated 5 5\n"
        );
        assert_eq!(
            written(&mut latency, start + 5 * SECOND),
            "fgvk-live-latency version=2 simulation real 6 - generated 7 -\n\
             fgvk-live-latency version=2 application real 6 8 generated 5 -\n"
        );
        let empty = "fgvk-live-latency version=2 simulation real - - generated - -\n\
                     fgvk-live-latency version=2 application real - - generated - -\n";
        latency.simulation(none, 93, 7 * MS);
        latency.source(tag(17, 3, 0), frame(93, 4));
        latency.presented(tag(17, 2, 1), REQUEST, shown(88), start + 5 * SECOND);
        assert_eq!(written(&mut latency, start + 5 * SECOND), empty);
        latency.presented(tag(17, 3, 0), REQUEST, shown(13), start + 6 * SECOND);
        // A recreated swapchain in the same mode keeps the session, and the
        // retired one no longer contributes.
        latency.source(tag(18, 1, 0), frame(0, 4));
        latency.source(tag(17, 4, 0), frame(0, 4));
        latency.presented(tag(17, 4, 0), REQUEST, shown(50), start + 6 * SECOND);
        assert_eq!(
            written(&mut latency, start + 6 * SECOND),
            "fgvk-live-latency version=2 simulation real 19 19 generated - -\n\
             fgvk-live-latency version=2 application real 15 15 generated - -\n"
        );
        latency.source(tag(18, 2, 0), frame(0, 0));
        assert_eq!(written(&mut latency, start + 6 * SECOND), empty);
    }

    #[test]
    fn trace_keeps_game_modes_separate_from_forced_output_modes() {
        use super::super::trace::Trace;

        for (forced, output) in [
            (None, "immediate:1,mailbox:1"),
            (Some(vk::PresentModeKHR::FIFO), "fifo:2"),
        ] {
            let (events, rx) = mpsc::sync_channel(8);
            let mut trace = Trace::with_live(Live {
                events: Some(events),
                writer: None,
            });
            trace.set_output_mode_override(forced);
            for mode in [MAILBOX, vk::PresentModeKHR::IMMEDIATE] {
                trace.source_at(
                    MS,
                    Frame {
                        mode,
                        ..frame(0, 2)
                    },
                );
                for generated in [1, 0] {
                    let result = trace.present(1, generated, || vk::Result::SUCCESS);
                    assert_eq!(result, vk::Result::SUCCESS);
                }
            }
            let mut readings = Readings::default();
            for event in rx.try_iter() {
                readings.apply(event, MS);
            }
            let text = readings.snapshot(SECOND).unwrap();
            assert!(text.contains(&format!(
                "application_present_modes=immediate:1,mailbox:1 real_present_modes={output} generated_present_modes={output}\n"
            )), "{text}");
        }
    }

    #[test]
    fn live_only_queries_follow_real_ordinals_and_reset_at_generation_changes() {
        use super::super::trace::Trace;
        let (events, rx) = mpsc::sync_channel(32);
        let mut trace = Trace::with_live(Live {
            events: Some(events),
            writer: None,
        });
        trace.source_at(MS, frame(0, 2));
        let success = vk::Result::SUCCESS;
        assert_eq!(trace.present(1, 1, || success), success);
        assert_eq!(trace.present(2, 0, || success), success);
        trace.source_at(2 * MS, frame(0, 2));
        assert_eq!(trace.present(3, 0, || success), success);
        trace.gpu(1, [0, 1_000_000], 1.);
        trace.gpu(2, [100, 100_100], 2.);
        let mut readings = Readings::default();
        for event in rx.try_iter() {
            readings.apply(event, SECOND);
        }
        let text = readings.snapshot(SECOND).unwrap();
        assert_eq!(text.matches("copy=200,200,200").count(), 2);
        trace.gpu(4, [0, 900_000], 1.);
        trace.source_at(3 * MS, frame(0, 0));
        trace.gpu(3, [0, 1_000_000], 1.);
        assert_eq!(trace.present(4, 0, || success), success);
        for event in rx.try_iter() {
            readings.apply(event, 2 * SECOND);
        }
        let text = readings.snapshot(2 * SECOND).unwrap();
        assert_eq!(text.matches("copy=-").count(), 2);
        trace.source_at(4 * MS, frame(0, 0));
        trace.gpu(5, [0, 91_000], 1.);
        assert_eq!(trace.present(5, 0, || success), success);
        for event in rx.try_iter() {
            readings.apply(event, 3 * SECOND);
        }
        let text = readings.snapshot(3 * SECOND).unwrap();
        assert_eq!(text.matches("copy=91,91,91").count(), 2);
    }

    #[test]
    fn the_snapshot_reports_the_selected_copy_and_output_routes() {
        use fgvk_policy::profile::{CopyMode, Output};
        let window = Window {
            context: 17,
            routes: Some(Routes {
                profile: 42,
                gpu: 10,
                output: Output::Compute,
                copies: CopyMode::Encode,
                buffered: false,
                automatic: 7,
                isolated: true,
                overlap: Some(23),
                anti_target: true,
            }),
            ..Default::default()
        };
        assert!(window.summary(SECOND).ends_with(
            "\nfgvk-queues-v1 17 42 10 Compute Encode 0 7\nfgvk-device-v1 17 separate 23 1\n"
        ));
        assert!(!Window::default().summary(SECOND).contains("fgvk-queues"));
    }

    #[test]
    fn snapshots_follow_the_busiest_swapchain_and_turn_idle() {
        let mut r = Readings {
            started: SECOND,
            ..Default::default()
        };
        assert!(r.snapshot(2 * SECOND).is_none());
        for source in 1..=3 {
            r.apply(Event::Source(tag(5, source, 0), frame(0, 2)), 0);
            r.apply(Event::Output(tag(5, source, 1), MAILBOX, 0, 0), 0);
            r.apply(Event::Output(tag(5, source, 0), MAILBOX, 0, 0), 0);
        }
        r.apply(Event::Source(tag(6, 1, 0), frame(0, 2)), 0);
        r.apply(
            Event::Simulation {
                swapchain: vk::SwapchainKHR::null(),
                id: 92,
                at: 9 * MS,
            },
            0,
        );
        r.apply(Event::Identify(tag(5, 3, 0), frame(92, 2)), 0);
        r.apply(
            Event::Presented {
                tag: tag(5, 3, 0),
                request: REQUEST,
                at: 12 * MS,
                refresh: 0,
                flags: 0,
            },
            2 * SECOND,
        );
        r.apply(Event::Skipped(tag(5, 3, 0), 1, Skip::Replaced), 0);
        r.apply(Event::Requested(tag(5, 3, 1), 40), 0);
        r.apply(Event::Discarded(tag(5, 3, 1), 40), 0);
        let text = r.snapshot(3 * SECOND).unwrap();
        assert!(text.contains("simulation real 6.0000 6.0000"), "{text}");
        assert!(text.contains("context=5 ") && !text.contains("context=6 "));
        assert!(text.contains(" window_ms=1000.000 sources=3 output_attempts=6 "));
        assert!(text.contains(" generated_skip_mailbox=1 "));
        assert!(text.contains(" real_present_modes=mailbox:3 generated_present_modes=mailbox:3\n"));
        assert!(text.contains("event=request feedback=40 context=5 source=3 generated=1\n"));
        assert!(r.snapshot(4 * SECOND).unwrap().contains("sources=3"));
        assert!(r
            .snapshot(5 * SECOND)
            .unwrap()
            .ends_with("fgvk-live-idle\n"));
    }
}
