// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! One bounded writer per launch instance. The rendering thread only enqueues
//! fixed-size records. Timestamps from unrelated clock domains stay distinct.
use crate::host::{Command, Host};
use ash::vk;
use fgvk_policy::predictor::Slept;
use std::{
    cell::Cell,
    fs::{self, DirBuilder, OpenOptions},
    io::{self, BufWriter, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::PathBuf,
    sync::{
        atomic::{AtomicU64, Ordering::Relaxed},
        mpsc::{self, SyncSender},
        Arc, Mutex, OnceLock, PoisonError,
    },
    thread::{self, JoinHandle},
    time::Instant,
};

use super::live::{self, Event, Frame, Live, Skip, Wait};

mod wayland;
pub(super) use wayland::Observer;

/// Identifies swapchains across the process.
static NEXT: AtomicU64 = AtomicU64::new(1);

/// CLOCK_MONOTONIC in nanoseconds, or zero.
pub(in crate::layer) fn now() -> u64 {
    clock(libc::CLOCK_MONOTONIC)
}

fn clock(id: libc::clockid_t) -> u64 {
    let mut t = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: the output buffer is writable for this synchronous query.
    if unsafe { libc::clock_gettime(id, &mut t) } != 0 || t.tv_sec < 0 {
        return 0;
    }
    t.tv_sec as u64 * 1_000_000_000 + t.tv_nsec as u64
}

fn enabled(key: &str) -> bool {
    std::env::var_os(key).is_some_and(|value| !value.is_empty() && value != "0")
}

#[derive(Clone, Default)]
pub(super) struct Capture {
    sink: Arc<OnceLock<Option<Arc<Sink>>>>,
    live: Arc<OnceLock<Option<Arc<Live>>>>,
    mode: Arc<Mutex<Option<Mode>>>,
}

/// What Reflex is asked for: low latency, boost and the shortest frame in
/// microseconds.
pub(in crate::layer) type Mode = (bool, bool, u32);

/// One successful semaphore wait matched to a single Reflex sleep.
pub(in crate::layer) struct ReflexWake {
    pub swapchain: vk::SwapchainKHR,
    pub sleep: u64,
    pub ready: u64,
    pub hold: u64,
    pub returned: u64,
}

impl Capture {
    fn sink(&self) -> Option<Arc<Sink>> {
        if super::super::LAUNCHER.get().is_none() || !enabled("FGVK_PACING_PROFILE") {
            return None;
        }
        self.sink
            .get_or_init(|| match Sink::open() {
                Ok(sink) => Some(Arc::new(sink)),
                Err(e) => {
                    log!("framegen-vulkan: Rust pacing capture unavailable: {e}");
                    None
                }
            })
            .clone()
    }

    pub(super) fn live(&self) -> Option<&Arc<Live>> {
        super::super::LAUNCHER.get()?;
        self.live
            .get_or_init(|| Live::open().map(Arc::new))
            .as_ref()
    }

    /// The game's own frame markers are wanted by either reader.
    pub(super) fn follows_markers(&self) -> bool {
        self.live().is_some() || matches!(self.sink.get(), Some(Some(_)))
    }

    pub(super) fn simulation(&self, swapchain: vk::SwapchainKHR, id: u64) {
        if let Some(live) = self.live() {
            live.simulation(swapchain, id);
        }
        if let Some(Some(sink)) = self.sink.get().filter(|_| id != 0) {
            sink.send(Record::Simulation {
                swapchain,
                id,
                at: now(),
            });
        }
    }

    /// Some games ask again with every frame. Only changes are recorded.
    pub(super) fn reflex(&self, mode: Mode) {
        let Some(Some(sink)) = self.sink.get() else {
            return;
        };
        let mut last = self.mode.lock().unwrap_or_else(PoisonError::into_inner);
        if last.replace(mode) != Some(mode) {
            sink.send(Record::Reflex(mode, now()));
        }
    }

    pub(super) fn sleep(&self) -> u64 {
        let Some(Some(sink)) = self.sink.get() else {
            return 0;
        };
        let at = now();
        sink.send(Record::Sleep(at));
        at
    }

    pub(super) fn reflex_wake(&self, wake: ReflexWake) {
        if let Some(Some(sink)) = self.sink.get() {
            sink.send(Record::ReflexWake(wake));
        }
    }

    pub(super) unsafe fn observe(
        &self,
        info: &vk::WaylandSurfaceCreateInfoKHR<'_>,
        refresh: &Arc<super::Refresh>,
    ) -> Option<Arc<Mutex<Observer>>> {
        super::super::LAUNCHER.get()?;
        let sink = if enabled("FGVK_PACING_PROFILE_WAYLAND") {
            self.sink()
        } else {
            None
        };
        // SAFETY: the surface owner removes the observer before lower destruction.
        unsafe { Observer::new(info, sink, self.live().cloned(), refresh.clone()) }
            .map(|o| Arc::new(Mutex::new(o)))
    }

    pub(super) fn start(&self, observer: Option<Arc<Mutex<Observer>>>) -> Option<Trace> {
        let (sink, live) = (self.sink(), self.live().cloned());
        if sink.is_none() && live.is_none() {
            return None;
        }
        let capture = sink.is_some() && enabled("FGVK_PACING_PROFILE_WAYLAND");
        let observer = observer.filter(|_| capture || live.is_some());
        Some(Trace {
            context: NEXT.fetch_add(1, Relaxed),
            log_gpu: Trace::log_gpu(),
            sink,
            live,
            observer,
            source: 0,
            skipped: 0,
            application_mode: Default::default(),
            output_mode_override: None,
            arrival: [0; 2],
            copy: CopyTimes::default(),
        })
    }
}

#[derive(Clone, Copy)]
pub(super) struct Tag {
    pub context: u64,
    pub source: u64,
    pub ordinal: u64,
    pub generated: usize,
    pub skipped: usize,
}

#[derive(Default, Clone, Copy)]
struct CopyTimes {
    first: Option<[u64; 3]>,
    /// The real frame was copied on the game's queue.
    placed: bool,
    scheduled: u64,
    /// The time sent to the compositor, or zero.
    target: u64,
    begin: u64,
    acquired: u64,
    submitted: u64,
}

#[derive(Clone, Copy)]
struct Span {
    step: &'static str,
    begin: u64,
    end: u64,
}

/// Stack-local to one output. Only sample a file capture, never Live alone.
/// Don't send records while the renderer holds queue or swapchain locks.
#[derive(Default)]
pub(in crate::layer) struct Steps {
    previous: Cell<u64>,
    slow: [Cell<Option<Span>>; 6],
}

const SLOW_NS: u64 = 1_000_000;

impl Steps {
    pub(in crate::layer) fn begin(trace: Option<&Trace>) -> Self {
        let steps = Self::default();
        if trace.is_some_and(|t| t.sink.is_some()) {
            steps.previous.set(now());
        }
        steps
    }

    pub(in crate::layer) fn done(&self, step: &'static str) {
        if self.previous.get() != 0 {
            self.at(step, now());
        }
    }

    fn at(&self, step: &'static str, end: u64) {
        let begin = self.previous.get();
        if begin == 0 {
            return;
        }
        self.previous.set(end);
        if end.saturating_sub(begin) >= SLOW_NS {
            if let Some(slot) = self.slow.iter().find(|s| s.get().is_none()) {
                slot.set(Some(Span { step, begin, end }));
            }
        }
    }
}

enum Record {
    SwapchainCall(u64, Command, u64, u64),
    NativeCall(u64, Command, u64, u64),
    Stall(Tag, Span),
    Output(
        Tag,
        [u64; 2],
        CopyTimes,
        u64,
        u64,
        i32,
        bool,
        [vk::PresentModeKHR; 2],
    ),
    Gpu {
        context: u64,
        ordinal: u64,
        ticks: [u64; 2],
        period: f32,
    },
    Generation {
        context: u64,
        source: u64,
        count: usize,
        ticks: [u64; 2],
        period: f32,
        ready: u64,
    },
    Calibration {
        context: u64,
        ticks: u64,
        host: u64,
        deviation: u64,
    },
    /// The Reflex frame that a source belongs to.
    Source(Tag, vk::SwapchainKHR, u64, u64),
    Wait(Tag, Wait),
    Simulation {
        swapchain: vk::SwapchainKHR,
        id: u64,
        at: u64,
    },
    Reflex(Mode, u64),
    Sleep(u64),
    ReflexWake(ReflexWake),
    Presented(Tag, u64, u32, u32, u32, u64),
    Discarded(Tag),
    End(u32, u64),
}

/// 1: until the predicted release, 2: only until the deadline.
fn held(slept: Slept) -> u8 {
    match slept {
        Slept::Not => 0,
        Slept::Prediction => 1,
        Slept::Deadline => 2,
    }
}

/// Correlate simulation and present markers without logging driver addresses.
fn chain_key(chain: vk::SwapchainKHR) -> u64 {
    use std::hash::{BuildHasher, RandomState};
    static KEYS: OnceLock<RandomState> = OnceLock::new();
    KEYS.get_or_init(RandomState::new).hash_one(chain)
}

impl Record {
    fn write(self, file: &mut impl Write) -> io::Result<()> {
        let tag = match self {
            Self::SwapchainCall(context, command, begin, end)
            | Self::NativeCall(context, command, begin, end) => {
                let event = match (&self, command) {
                    (Self::NativeCall(..), Command::Marker(..)) if end - begin < SLOW_NS => "marker-sample",
                    (_, Command::Marker(..)) => "marker-stall",
                    (Self::NativeCall(..), _) => "native-stall",
                    _ => "swapchain-hold",
                };
                write!(file, "framegen-vulkan: Rust pacing context={context} event={event} begin_ns={begin} end_ns={end} duration_ns={} ", end - begin)?;
                return match command {
                    Command::Named(name) => writeln!(file, "command={}", name.to_string_lossy()),
                    Command::Marker(marker, id) => writeln!(file, "command=vkSetLatencyMarkerNV marker={} reflex_id={id}", marker.as_raw()),
                };
            }
            Self::Stall(Tag { context, source, ordinal, generated, .. }, Span { step, begin, end }) =>
                return writeln!(file,"framegen-vulkan: Rust pacing context={context} source={source} ordinal={ordinal} generated={generated} event=output-stall step={step} begin_ns={begin} end_ns={end} duration_ns={}",end-begin),
            Self::Output(t, ..) | Self::Presented(t, ..) | Self::Discarded(t) => t,
            Self::Gpu { context, ordinal, ticks: [begin, end], period } => return writeln!(file,
                "framegen-vulkan: Rust pacing context={context} ordinal={ordinal} event=copy-gpu begin_ticks={begin} end_ticks={end} period_ns={period}"),
            Self::Generation { context, source, count, ticks: [copy, first], period, ready } => return writeln!(file,
                "framegen-vulkan: Rust pacing context={context} source={source} event=generation-gpu count={count} source_copy_end_ticks={copy} g1_end_ticks={first} period_ns={period} worker_ready_ns={ready}"),
            Self::Source(Tag { context, source, .. }, chain, id, entered) => return writeln!(file,
                "framegen-vulkan: Rust pacing context={context} source={source} event=source reflex_id={id} chain={} entered_ns={entered}", chain_key(chain)),
            Self::Wait(Tag { context, source, .. }, Wait { ready, first, dry, returned, release, slept, behind, end }) => return writeln!(file,
                "framegen-vulkan: Rust pacing context={context} source={source} event=wait ready_ns={ready} first_ns={first} dry_ns={dry} returned_ns={returned} release_ns={release} held={} behind={behind} end_ns={end}", held(slept)),
            Self::Simulation { swapchain, id, at } => return writeln!(file,
                "framegen-vulkan: Rust pacing event=simulation reflex_id={id} monotonic_ns={at} chain={}", chain_key(swapchain)),
            Self::Reflex((on, boost, interval), at) => return writeln!(file,
                "framegen-vulkan: Rust pacing event=reflex low_latency={} boost={} interval_us={interval} monotonic_ns={at}", u8::from(on), u8::from(boost)),
            Self::Sleep(at) => return writeln!(file,
                "framegen-vulkan: Rust pacing event=sleep monotonic_ns={at}"),
            Self::ReflexWake(ReflexWake { swapchain, sleep, ready, hold, returned }) => return writeln!(file,
                "framegen-vulkan: Rust pacing event=reflex-wake chain={} sleep_ns={sleep} ready_ns={ready} hold_ns={hold} returned_ns={returned}", chain_key(swapchain)),
            Self::Calibration { context, ticks, host, deviation } => return writeln!(file,
                "framegen-vulkan: Rust pacing context={context} event=calibration gpu_ticks={ticks} monotonic_ns={host} max_deviation_ns={deviation}"),
            Self::End(pending, missed) => {
                return writeln!(
                file,
                "framegen-vulkan: Rust pacing event=surface-end pending={pending} missed={missed}"
            )
            }
        };
        let Tag {
            context,
            source,
            ordinal,
            generated,
            skipped,
        } = tag;
        write!(file,"framegen-vulkan: Rust pacing context={context} source={source} ordinal={ordinal} generated={generated} ")?;
        if matches!(self, Self::Output(..)) && generated == 0 {
            write!(file, "skipped={skipped} ")?;
        }
        if let Self::Output(
            _,
            _,
            CopyTimes {
                first: Some([start, acquired, submitted]),
                ..
            },
            ..,
        ) = self
        {
            write!(file, "direct_first=1 first_begin_ns={start} first_acquired_ns={acquired} first_submit_ns={submitted} ")?;
        }
        if matches!(self, Self::Output(_, _, CopyTimes { placed: true, .. }, ..)) {
            write!(file, "real_placed=1 ")?;
        }
        match self {
            Self::Output(_, [entered, arrival], CopyTimes {scheduled, target, begin, acquired, submitted, ..}, start, end, result, requested, [application, output]) =>
                writeln!(file,"event=output arrival_ns={arrival} scheduled_ns={scheduled} target_ns={target} copy_begin_ns={begin} copy_acquire_return_ns={acquired} copy_submit_return_ns={submitted} started_ns={start} finished_ns={end} entered_ns={entered} result={result} feedback={} application_mode={} output_mode={}",u8::from(requested), application.as_raw(), output.as_raw()),
            Self::Presented(_, time, clock, refresh, flags, sequence) =>
                writeln!(file,"event=presented presented_ns={time} clock_id={clock} refresh_ns={refresh} flags={flags} sequence={sequence}"),
            Self::Discarded(_) => writeln!(file,"event=discarded"),
            _ => unreachable!(),
        }
    }
}

struct Sink {
    tx: Option<SyncSender<Record>>,
    writer: Option<JoinHandle<io::Result<()>>>,
    dropped: Arc<AtomicU64>,
}

fn destination() -> io::Result<(Box<dyn Write + Send>, PathBuf)> {
    let path = match std::env::var_os("FGVK_PACING_PROFILE_LOG").filter(|v| !v.is_empty()) {
        Some(value) if value == "stderr" => return Ok((Box::new(io::stderr()), value.into())),
        Some(value) => PathBuf::from(value),
        None => {
            let home = std::env::var_os("HOME").ok_or(io::ErrorKind::NotFound)?;
            let dir = PathBuf::from(home).join("fgvk-logs");
            if !dir.is_absolute() {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            if let Err(error) = DirBuilder::new().mode(0o700).create(&dir) {
                if error.kind() != io::ErrorKind::AlreadyExists {
                    return Err(error);
                }
            }
            let meta = fs::symlink_metadata(&dir)?;
            // SAFETY: geteuid takes no arguments and cannot fail.
            let user = unsafe { libc::geteuid() };
            if !meta.is_dir() || meta.uid() != user || meta.mode() & 0o077 != 0 {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            dir.join(format!(
                "fgvk-rust-pacing-{}-{}.log",
                std::process::id(),
                now()
            ))
        }
    };
    if !path.is_absolute() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&path)?;
    Ok((Box::new(file), path))
}

impl Sink {
    fn open() -> io::Result<Self> {
        let (file, path) = destination()?;
        let (tx, rx) = mpsc::sync_channel::<Record>(2048);
        let dropped = Arc::new(AtomicU64::new(0));
        let losses = dropped.clone();
        let capture_file = path != std::path::Path::new("stderr");
        let writer = thread::Builder::new()
            .name("fgvk-pacing".into())
            .spawn(move || {
                let mut file = BufWriter::with_capacity(32768, file);
                writeln!(
                    file,
                    "framegen-vulkan: Rust pacing version=1 pid={} host_clock=CLOCK_MONOTONIC",
                    std::process::id()
                )?;
                let mut count = 0;
                for record in rx {
                    record.write(&mut file)?;
                    count += 1;
                    // A crash at the start should not leave an empty file.
                    if count < 256 || count % 256 == 0 {
                        file.flush()?;
                    }
                    if count == 2_000_000 {
                        writeln!(file, "framegen-vulkan: Rust pacing capture limit reached")?;
                        break;
                    }
                }
                let lost = losses.load(Relaxed);
                if capture_file && lost > 0 {
                    writeln!(
                        file,
                        "framegen-vulkan: Rust pacing writer ok=true dropped={lost}"
                    )?;
                }
                file.flush()
            })?;
        log!(
            "framegen-vulkan: Rust pacing capture path={}",
            path.display()
        );
        Ok(Self {
            tx: Some(tx),
            writer: Some(writer),
            dropped,
        })
    }
    fn send(&self, record: Record) {
        if self.tx.as_ref().unwrap().try_send(record).is_err() {
            self.dropped.fetch_add(1, Relaxed);
        }
    }
}
impl Drop for Sink {
    fn drop(&mut self) {
        self.tx.take();
        let ok = matches!(self.writer.take().unwrap().join(), Ok(Ok(())));
        log!(
            "framegen-vulkan: Rust pacing writer ok={ok} dropped={}",
            self.dropped.load(Relaxed)
        );
    }
}

/// Independent of the present lock. Native calls on different threads may
/// overlap, in particular a Reflex marker and the next image acquisition.
pub(in crate::layer) struct NativeCalls {
    context: u64,
    sink: Option<Arc<Sink>>,
    sampled: std::sync::atomic::AtomicBool,
}

impl NativeCalls {
    pub(in crate::layer) fn time<R>(&self, command: Command, call: impl FnOnce() -> R) -> R {
        let Some(sink) = &self.sink else {
            return call();
        };
        let begin = now();
        let result = call();
        let end = now();
        if begin != 0 && end >= begin {
            // A fast sample confirms that PRESENT_END actually reaches the recorder.
            let first = matches!(
                command,
                Command::Marker(vk::LatencyMarkerNV::PRESENT_END, _)
            ) && !self.sampled.load(Relaxed)
                && !self.sampled.swap(true, Relaxed);
            if first || end - begin >= SLOW_NS {
                sink.send(Record::NativeCall(self.context, command, begin, end));
            }
        }
        result
    }
}

impl Trace {
    pub(in crate::layer) fn native_calls(&self) -> NativeCalls {
        NativeCalls {
            context: self.context,
            sink: self.sink.clone(),
            sampled: Default::default(),
        }
    }

    /// The host belongs to this swapchain. Capture only the bounded writer
    /// and context, so the callback cannot keep the swapchain alive.
    pub(in crate::layer) fn capture_calls(&self, host: &Host) {
        let Some(sink) = self.sink.clone() else {
            return;
        };
        let context = self.context;
        host.capture(now, move |command, begin, end| {
            sink.send(Record::SwapchainCall(context, command, begin, end));
        });
    }

    /// Every output already requests feedback.
    pub(in crate::layer) fn observes(&self) -> bool {
        self.observer.is_some()
    }
}

#[cfg_attr(test, derive(Default))]
pub(in crate::layer) struct Trace {
    log_gpu: bool,
    sink: Option<Arc<Sink>>,
    live: Option<Arc<Live>>,
    observer: Option<Arc<Mutex<Observer>>>,
    context: u64,
    source: u64,
    skipped: usize,
    application_mode: vk::PresentModeKHR,
    output_mode_override: Option<vk::PresentModeKHR>,
    /// Application entry, then admission to the producer.
    arrival: [u64; 2],
    copy: CopyTimes,
}
impl Trace {
    #[cfg(test)]
    pub(super) fn with_live(live: Live) -> Self {
        Self {
            context: 1,
            live: Some(Arc::new(live)),
            ..Self::default()
        }
    }

    /// The driver can keep a single mode even if the application switches.
    pub(in crate::layer) fn set_output_mode_override(
        &mut self,
        forced: Option<vk::PresentModeKHR>,
    ) {
        self.output_mode_override = forced;
    }

    pub(in crate::layer) fn gpu_enabled() -> bool {
        Self::log_gpu() || std::env::var_os("FGVK_LIVE_READINGS").is_some_and(|v| v == "1")
    }

    pub(in crate::layer) fn log_gpu() -> bool {
        enabled("FGVK_PACING_PROFILE") && enabled("FGVK_PACING_PROFILE_GPU_SPLIT")
    }

    fn record(&self, record: Record) {
        if let Some(sink) = &self.sink {
            sink.send(record);
        }
    }

    fn tag(&self, ordinal: u64, generated: usize) -> Tag {
        Tag {
            context: self.context,
            source: self.source,
            ordinal,
            generated,
            skipped: self.skipped,
        }
    }

    /// Generated outputs of the current source that will not be presented.
    pub(in crate::layer) fn skipped(&mut self, count: usize, reason: Skip) {
        self.skipped += count;
        if let Some(live) = self.live.as_ref().filter(|_| count != 0) {
            live.send(Event::Skipped(self.tag(0, 0), count, reason));
        }
    }

    /// Record the slot before waiting for it. Outputs without a slot keep 0.
    pub(in crate::layer) fn scheduled(&mut self, at: Instant) {
        let (host, instant) = (now(), Instant::now());
        self.copy.scheduled = match at.checked_duration_since(instant) {
            Some(ahead) => host + ahead.as_nanos() as u64,
            None => host.saturating_sub(instant.duration_since(at).as_nanos() as u64),
        };
    }

    pub(in crate::layer) fn targeted(&mut self, ns: u64) {
        self.copy.target = ns;
    }

    pub(in crate::layer) fn direct_first(&mut self, times: [u64; 3]) {
        self.no_copy();
        self.copy.first = Some(times);
    }

    pub(in crate::layer) fn real_placed(&mut self) {
        self.no_copy();
        self.copy.placed = true;
    }

    /// The worker copies nothing for this output.
    fn no_copy(&mut self) {
        self.copy = CopyTimes {
            scheduled: self.copy.scheduled,
            target: self.copy.target,
            ..CopyTimes::default()
        };
    }

    pub(in crate::layer) fn copy_begin(&mut self) {
        self.copy.first = None;
        self.copy.placed = false;
        self.copy.begin = now();
    }

    pub(in crate::layer) fn copy_acquired(&mut self) {
        self.copy.acquired = now();
    }

    pub(in crate::layer) fn copy_submitted(&mut self) {
        self.copy.submitted = now();
    }

    pub(in crate::layer) fn gpu(&self, ordinal: u64, ticks: [u64; 2], period: f32) {
        if let Some(live) = &self.live {
            live.send(Event::Copy {
                context: self.context,
                ordinal,
                ticks,
                period,
            });
        }
        if !self.log_gpu {
            return;
        }
        self.record(Record::Gpu {
            context: self.context,
            ordinal,
            ticks,
            period,
        });
    }

    pub(in crate::layer) fn generation_gpu(
        &self,
        count: usize,
        ticks: [u64; 2],
        period: f32,
        ready: u64,
    ) {
        if self.log_gpu {
            self.record(Record::Generation {
                context: self.context,
                source: self.source,
                count,
                ticks,
                period,
                ready,
            });
        }
    }

    pub(in crate::layer) fn calibration(&self, [ticks, host]: [u64; 2], deviation: u64) {
        self.record(Record::Calibration {
            context: self.context,
            ticks,
            host,
            deviation,
        });
    }

    pub(in crate::layer) fn arrival_time() -> u64 {
        now()
    }

    /// Watch mode may first see the ID on the real image after generated images.
    pub(in crate::layer) fn identify(&self, frame: Frame) {
        let tag = self.tag(0, 0);
        if let Some(live) = &self.live {
            live.send(Event::Identify(tag, frame));
        }
        self.record(Record::Source(
            tag,
            frame.swapchain,
            frame.reflex,
            self.arrival[0],
        ));
    }

    pub(in crate::layer) fn source_at(&mut self, arrival: u64, frame: Frame) {
        self.source += 1;
        self.skipped = 0;
        self.arrival = [frame.entered, arrival];
        self.application_mode = frame.mode;
        if let Some(live) = &self.live {
            live.send(Event::Source(self.tag(0, 0), frame));
        }
        if frame.reflex != 0 || frame.entered != 0 {
            self.record(Record::Source(
                self.tag(0, 0),
                frame.swapchain,
                frame.reflex,
                frame.entered,
            ));
        }
        if frame.wait.ready != 0 {
            self.record(Record::Wait(self.tag(0, 0), frame.wait));
        }
    }

    pub(in crate::layer) fn present(
        &self,
        ordinal: u64,
        generated: usize,
        call: impl FnOnce() -> vk::Result,
    ) -> vk::Result {
        self.present_timed(ordinal, generated, &Steps::default(), call)
    }

    pub(in crate::layer) fn present_timed(
        &self,
        ordinal: u64,
        generated: usize,
        steps: &Steps,
        call: impl FnOnce() -> vk::Result,
    ) -> vk::Result {
        let tag = self.tag(ordinal, generated);
        steps.done("metadata");
        let requested = self.observer.as_ref().is_some_and(|observer| {
            crate::contain(false, || {
                observer.lock().is_ok_and(|mut state| {
                    steps.done("observer_lock");
                    state.request(Some(tag))
                })
            })
        });
        let start = now();
        steps.at("feedback", start);
        let result = call();
        steps.done("present_return");
        let output_mode = self.output_mode_override.unwrap_or(self.application_mode);
        if let Some(live) = &self.live {
            live.send(Event::Output(tag, output_mode, start));
        }
        let end = now();
        self.record(Record::Output(
            tag,
            self.arrival,
            self.copy,
            start,
            end,
            result.as_raw(),
            requested,
            [self.application_mode, output_mode],
        ));
        let slot = self.copy.scheduled;
        let late = slot != 0 && start.saturating_sub(slot) >= SLOW_NS;
        if late || end.saturating_sub(start) >= SLOW_NS {
            for span in steps.slow.iter().filter_map(Cell::get) {
                // Exclude the portion of a planned wait before the slot.
                let begin = if matches!(span.step, "slot_sleep" | "slot_watch") {
                    span.begin.max(slot)
                } else {
                    span.begin
                };
                if span.end.saturating_sub(begin) >= SLOW_NS {
                    self.record(Record::Stall(tag, Span { begin, ..span }));
                }
            }
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_calls_identify_the_marker_and_never_report_a_worker_lock() {
        let marker = Command::Marker(vk::LatencyMarkerNV::PRESENT_END, 301);
        let acquire = Command::Named(c"vkAcquireNextImageKHR");
        let mut line = Vec::new();
        for (record, event) in [
            (Record::NativeCall(7, marker, 1, 21), "marker-sample"),
            (
                Record::NativeCall(7, marker, 1, 1 + SLOW_NS),
                "marker-stall",
            ),
            (
                Record::NativeCall(7, acquire, 1, 1 + SLOW_NS),
                "native-stall",
            ),
            (
                Record::SwapchainCall(7, acquire, 1, 1 + SLOW_NS),
                "swapchain-hold",
            ),
        ] {
            line.clear();
            record.write(&mut line).unwrap();
            let text = std::str::from_utf8(&line).unwrap();
            assert!(text.contains(&format!("context=7 event={event} ")));
            if event.starts_with("marker") {
                assert!(text.contains("command=vkSetLatencyMarkerNV marker=5 reflex_id=301"));
            }
        }
    }

    #[test]
    fn generation_gpu_pairs_both_device_ticks_with_the_source_and_worker_clock() {
        let mut line = Vec::new();
        Record::Generation {
            context: 7,
            source: 42,
            count: 1,
            ticks: [9_000_000_000, 9_000_004_000],
            period: 0.5,
            ready: 123456,
        }
        .write(&mut line)
        .unwrap();
        assert_eq!(
            String::from_utf8(line).unwrap(),
            "framegen-vulkan: Rust pacing context=7 source=42 event=generation-gpu count=1 source_copy_end_ticks=9000000000 g1_end_ticks=9000004000 period_ns=0.5 worker_ready_ns=123456\n"
        );
    }

    #[test]
    fn reflex_wakes_link_to_sleep_and_simulation_without_logging_handles() {
        use ash::vk::Handle;
        let swapchain = vk::SwapchainKHR::from_raw(17);
        let mut line = Vec::new();
        Record::ReflexWake(ReflexWake {
            swapchain,
            sleep: 100,
            ready: 200,
            hold: 300,
            returned: 510,
        })
        .write(&mut line)
        .unwrap();
        assert_eq!(
            String::from_utf8(line).unwrap(),
            format!("framegen-vulkan: Rust pacing event=reflex-wake chain={} sleep_ns=100 ready_ns=200 hold_ns=300 returned_ns=510\n", chain_key(swapchain))
        );
        assert_eq!(Capture::default().sleep(), 0);
    }

    #[test]
    fn direct_timing_cannot_be_mistaken_for_the_previous_or_next_copy() {
        let mut t = Trace::default();
        t.copy.scheduled = 99;
        t.copy_begin();
        t.copy_acquired();
        t.copy_submitted();
        t.direct_first([1, 3, 5]);
        assert_eq!((t.copy.begin, t.copy.acquired, t.copy.submitted), (0, 0, 0));
        assert_eq!(t.copy.scheduled, 99);
        assert_eq!(t.copy.first, Some([1, 3, 5]));
        t.copy_begin();
        assert_eq!(t.copy.first, None);
        t.direct_first([1, 3, 5]);
        t.real_placed();
        assert!(t.copy.placed && t.copy.first.is_none());
        assert_eq!((t.copy.scheduled, t.copy.begin), (99, 0));
        t.direct_first([1, 3, 5]);
        assert!(!t.copy.placed);
        t.real_placed();
        t.copy_begin();
        assert!(!t.copy.placed);
    }

    #[test]
    fn missed_images_follow_the_real_through_copy_and_source_changes() {
        let mut trace = Trace::default();
        trace.source_at(1, Frame::default());
        trace.skipped(2, Skip::Readiness);
        trace.real_placed();
        assert_eq!(trace.tag(2, 0).skipped, 2);
        trace.source_at(2, Frame::default());
        assert_eq!(trace.tag(3, 0).skipped, 0);
    }

    #[test]
    fn output_records_append_both_numeric_present_modes() {
        let mut line = Vec::new();
        let record = Record::Output(
            Tag {
                skipped: 2,
                ..Trace::default().tag(1, 0)
            },
            [100, 123],
            CopyTimes::default(),
            456,
            789,
            0,
            true,
            [vk::PresentModeKHR::MAILBOX, vk::PresentModeKHR::FIFO],
        );
        record.write(&mut line).unwrap();
        let text = std::str::from_utf8(&line).unwrap();
        assert!(text.contains(" skipped=2 "));
        assert!(text.contains(" arrival_ns=123 ") && text.contains(" entered_ns=100 "));
        assert!(line.ends_with(b"result=0 feedback=1 application_mode=1 output_mode=2\n"));
    }
}
