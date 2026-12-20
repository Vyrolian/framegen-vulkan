//! Offline capture analysis. The report reads a bounded snapshot on a background thread.

mod parse;
mod timing;

use crate::live;
use crate::records::MAX_LINE;
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::{self, BufRead, BufReader, Read};
use std::path::Path;

const MS: u64 = 1_000_000;
const SECOND: u64 = 1000 * MS;
const MONOTONIC: u64 = 1;
const MARKER_TOLERANCE: u64 = 2 * MS;
const LEGACY_APP_LIMIT: u64 = 250 * MS;
// A window whose base FPS is outside this factor of its segment's FPS is a frame-rate change.
const SEGMENT_FPS_RATIO: f64 = 1.3;

type Source = (u64, u64, u64); // PID, swapchain context, source
type Feedback = (u64, u64, u64); // PID, surface, feedback
type OutputFeedback = (u64, u64, u64); // PID, context, feedback

#[derive(Clone, Copy)]
struct Window {
    stream: (u64, u64),
    end: u64,
    duration_ms: f64,
    sources: u64,
    skips: u64,
    errors: u64,
    multiplier: u8,
    cap: u64, // Thousandths of an FPS, so formatting changes do not split runs.
    configured_cap: u64,
    mode: u8,
    hold: bool,
    correction: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Output {
    key: Source,
    ordinal: u64,
    at: u64,
    finished: u64,
    phase: u8,
    success: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Request {
    key: Source,
    at: u64,
    generated: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Shown {
        at: u64,
        output: u64,
        sequence: u64,
        flags: u64,
    },
    Discarded,
}

#[derive(Default)]
enum Observation<T> {
    #[default]
    Missing,
    Once(T),
    Conflict,
}

impl<T: Copy + Eq> Observation<T> {
    fn add(&mut self, value: T) {
        *self = match *self {
            Self::Missing => Self::Once(value),
            Self::Once(previous) if previous == value => Self::Once(value),
            _ => Self::Conflict,
        };
    }

    fn value(&self) -> Option<T> {
        match *self {
            Self::Once(value) => Some(value),
            _ => None,
        }
    }
}

#[derive(Default)]
struct Marker {
    simulation: Observation<u64>,
    present: Observation<u64>,
}

#[derive(Default)]
struct Capture {
    windows: Vec<Window>,
    app: HashMap<Source, Observation<u64>>,
    legacy_app: HashMap<(u64, u64), Vec<u64>>,
    markers: HashMap<(u64, u64), Marker>,
    outputs: HashMap<OutputFeedback, Observation<Output>>,
    requests: HashMap<Feedback, Observation<Request>>,
    outcomes: HashMap<Feedback, Observation<Outcome>>,
    gpu: HashMap<Source, Observation<(u64, u64)>>,
    game: String,
    incomplete: bool,
}

fn subtract(end: u64, start: u64) -> Option<u64> {
    (start != 0 && end > start).then(|| end - start)
}

pub const TIMING_COLUMNS: [&str; 5] = ["Timing (ms)", "Median", "p95", "p99", "Samples"];

pub struct TimingRow {
    pub label: String,
    pub values: [String; 4],
}

impl TimingRow {
    fn new(label: impl Into<String>, sample: &mut [u64]) -> Self {
        sample.sort_unstable();
        let at = |percent: usize| {
            if sample.is_empty() {
                return "—".to_owned();
            }
            let index = (sample.len() * percent).div_ceil(100) - 1;
            format!("{:.2}", sample[index] as f64 / MS as f64)
        };
        Self {
            label: label.into(),
            values: [at(50), at(95), at(99), sample.len().to_string()],
        }
    }
}

pub struct ReportSection {
    pub heading: String,
    pub details: String,
    pub timings: Vec<TimingRow>,
}

pub struct Report {
    pub title: String,
    pub overview: String,
    pub sections: Vec<ReportSection>,
}

impl Report {
    pub fn markdown(&self) -> String {
        use std::fmt::Write;
        let mut text = format!("# {}\n\n{}", self.title, self.overview);
        for section in &self.sections {
            let _ = writeln!(text, "\n## {}\n\n{}", section.heading, section.details);
            let _ = writeln!(text, "| {} |", TIMING_COLUMNS.join(" | "));
            let _ = writeln!(text, "| --- | ---: | ---: | ---: | ---: |");
            for row in &section.timings {
                let _ = writeln!(text, "| {} | {} |", row.label, row.values.join(" | "));
            }
        }
        text
    }
}

#[derive(Default)]
struct Timing {
    sim_to_app: Vec<u64>,
    app_to_real: Vec<u64>,
    sim_to_real: Vec<u64>,
    sim_to_generated: BTreeMap<u8, Vec<u64>>,
    display_gap: Vec<u64>,
    gpu_cost: Vec<u64>,
    discarded: u64,
    shown: u64,
    vsync: u64,
    zero_copy: u64,
}

struct Segment {
    first: Window,
    last: Window,
    sources: u64,
    duration_ms: f64,
    skips: u64,
    errors: u64,
    timing: Timing,
}

fn base_fps(sources: u64, duration_ms: f64) -> f64 {
    sources as f64 * 1000.0 / duration_ms
}

impl Segment {
    fn include(&mut self, window: Window) {
        self.last = window;
        self.sources += window.sources;
        self.duration_ms += window.duration_ms;
        self.skips += window.skips;
        self.errors += window.errors;
    }

    /// `previous_end` is the end of the latest window seen, which may still be held.
    fn same_settings(&self, window: Window, previous_end: u64) -> bool {
        self.first.stream == window.stream
            && self.first.multiplier == window.multiplier
            && self.first.cap == window.cap
            && self.first.configured_cap == window.configured_cap
            && self.first.mode == window.mode
            && self.first.hold == window.hold
            && self.first.correction == window.correction
            && window.end.saturating_sub(previous_end)
                <= (window.duration_ms * MS as f64) as u64 + 250 * MS
    }

    fn differs(&self, window: Window) -> bool {
        let reference = base_fps(self.sources, self.duration_ms);
        let fps = base_fps(window.sources, window.duration_ms);
        fps < reference / SEGMENT_FPS_RATIO || fps > reference * SEGMENT_FPS_RATIO
    }

    fn start(&self) -> u64 {
        self.first
            .end
            .saturating_sub((self.first.duration_ms * MS as f64) as u64)
    }
}

type SegmentWindows = BTreeMap<(u64, u64), Vec<(u64, u64, usize)>>;

/// Groups windows into segments. A window with the same settings whose FPS differs from its
/// segment is held. Only a second differing window with the same settings starts a new
/// segment, so one stray window does not split a run. Held windows are recorded under the
/// segment they finally land in.
#[derive(Default)]
struct Splitter {
    segments: Vec<Segment>,
    segment_windows: SegmentWindows,
    held: Option<(Window, u64)>, // Window and its begin time.
}

impl Splitter {
    fn push(&mut self, window: Window, begin: u64) {
        let Some(current) = self.segments.last() else {
            self.start(window, begin);
            return;
        };
        let previous_end = self.held.map_or(current.last.end, |(held, _)| held.end);
        if !current.same_settings(window, previous_end) {
            self.flush();
            self.start(window, begin);
        } else if !current.differs(window) {
            self.flush();
            self.add(window, begin);
        } else {
            match self.held.take() {
                None => self.held = Some((window, begin)),
                Some((held, held_begin)) => {
                    self.start(held, held_begin);
                    self.add(window, begin);
                }
            }
        }
    }

    /// Adds a held window to the segment it was measured in.
    fn flush(&mut self) {
        if let Some((window, begin)) = self.held.take() {
            self.add(window, begin);
        }
    }

    fn start(&mut self, window: Window, begin: u64) {
        self.segments.push(Segment {
            first: window,
            last: window,
            sources: 0,
            duration_ms: 0.0,
            skips: 0,
            errors: 0,
            timing: Timing::default(),
        });
        self.add(window, begin);
    }

    fn add(&mut self, window: Window, begin: u64) {
        let index = self.segments.len() - 1;
        self.segments[index].include(window);
        self.segment_windows
            .entry(window.stream)
            .or_default()
            .push((begin, window.end, index));
    }

    fn finish(mut self) -> (Vec<Segment>, SegmentWindows) {
        self.flush();
        (self.segments, self.segment_windows)
    }
}

impl Capture {
    fn report(mut self, range: Option<(f64, f64)>) -> Option<Report> {
        self.windows.sort_by_key(|w| (w.stream, w.end));
        let origin = self
            .windows
            .iter()
            .map(|w| w.end.saturating_sub((w.duration_ms * MS as f64) as u64))
            .min()?;
        let last = self.windows.iter().map(|w| w.end).max()?;
        let (lo, hi) = range.map_or((origin, last), |(lo, hi)| {
            (
                origin.saturating_add((lo * SECOND as f64) as u64),
                origin.saturating_add((hi * SECOND as f64) as u64),
            )
        });
        let mut splitter = Splitter::default();
        for &window in &self.windows {
            let begin = window
                .end
                .saturating_sub((window.duration_ms * MS as f64) as u64);
            if begin < lo || window.end > hi {
                continue;
            }
            splitter.push(window, begin);
        }
        let (mut segments, segment_windows) = splitter.finish();
        self.collect_timings(&mut segments, &segment_windows);
        segments.sort_by_key(Segment::start);
        use std::fmt::Write;
        let title = if self.game.is_empty() {
            "Pacing capture".to_owned()
        } else {
            self.game
        };
        let count = segments.len();
        let unit = if count == 1 { "segment" } else { "segments" };
        let mut overview = format!(
            "{:.1} s capture · {count} {unit}\n",
            (last - origin) as f64 / SECOND as f64
        );
        if self.incomplete {
            let _ = writeln!(
                overview,
                "The capture has a gap or reached its recording limit."
            );
        }
        if segments.is_empty() {
            let _ = writeln!(overview, "No complete timing windows in this range.");
        }
        let mut sections = Vec::new();
        for segment in &mut segments {
            let fps = base_fps(segment.sources, segment.duration_ms);
            let mode = match segment.first.mode {
                0 => "Immediate",
                1 => "Mailbox",
                2 => "FIFO",
                3 => "FIFO relaxed",
                _ => "Other mode",
            };
            let multiplier = if segment.first.multiplier == 1 {
                "FG off".to_owned()
            } else {
                format!("{}×", segment.first.multiplier)
            };
            let start = (segment.start() - origin) as f64 / SECOND as f64;
            let end = (segment.last.end - origin) as f64 / SECOND as f64;
            let heading = format!("{start:.1}–{end:.1} s · {multiplier} · {fps:.1} base FPS");
            let mut details = mode.to_owned();
            if segment.first.cap > 0 {
                let _ = write!(
                    details,
                    " · {:.0} FPS cap",
                    segment.first.cap as f64 / 1000.0
                );
            }
            if segment.first.configured_cap > 0 {
                let _ = write!(
                    details,
                    " (configured limit {} FPS)",
                    segment.first.configured_cap
                );
            }
            let on = |enabled| if enabled { "on" } else { "off" };
            let _ = writeln!(
                details,
                "\nBatch Hold {} · Pacing Correction {}",
                on(segment.first.hold),
                on(segment.first.correction)
            );
            let timing = &mut segment.timing;
            let _ = writeln!(
                details,
                "{} generated skips · {} present errors",
                segment.skips, segment.errors
            );
            if timing.shown > 0 || timing.discarded > 0 {
                let _ = writeln!(
                    details,
                    "{} presented · {} discarded (matched compositor reports)",
                    timing.shown, timing.discarded
                );
            }
            if timing.shown > 0 {
                let share = |count| count as f64 * 100.0 / timing.shown as f64;
                let _ = writeln!(
                    details,
                    "Wayland flags · VSync {:.1}% · Zero copy {:.1}%",
                    share(timing.vsync),
                    share(timing.zero_copy),
                );
            }
            let mut timings = [
                ("Simulation to real frame", &mut timing.sim_to_real),
                ("Game present to real frame", &mut timing.app_to_real),
                ("Simulation to game present", &mut timing.sim_to_app),
                ("Gap between displayed frames", &mut timing.display_gap),
                ("Frame generation GPU time", &mut timing.gpu_cost),
            ]
            .into_iter()
            .map(|(label, values)| TimingRow::new(label, values))
            .collect::<Vec<_>>();
            for ordinal in 1..segment.first.multiplier {
                let phase = ordinal * (60 / segment.first.multiplier);
                timings.push(TimingRow::new(
                    format!("Simulation to generated frame {ordinal}"),
                    timing.sim_to_generated.entry(phase).or_default(),
                ));
            }
            sections.push(ReportSection {
                heading,
                details,
                timings,
            });
        }
        Some(Report {
            title,
            overview,
            sections,
        })
    }
}

pub fn analyze(path: &Path, uid: u32, range: Option<(f64, f64)>) -> io::Result<Option<Report>> {
    let listed = fs::symlink_metadata(path)?;
    let (file, meta) = live::open_checked(path, uid, &listed)
        .ok_or_else(|| io::Error::other("Could not open the capture as an owned regular file"))?;
    let mut reader = BufReader::new((&file).take(meta.len()));
    let mut capture = Capture::default();
    let mut line = Vec::new();
    loop {
        line.clear();
        if reader
            .by_ref()
            .take(MAX_LINE as u64 + 1)
            .read_until(b'\n', &mut line)?
            == 0
        {
            break;
        }
        if line.len() > MAX_LINE {
            capture.incomplete = true;
            if !line.ends_with(b"\n") {
                reader.skip_until(b'\n')?;
            }
        } else if line.ends_with(b"\n") {
            if let Ok(text) = std::str::from_utf8(&line[..line.len() - 1]) {
                capture.read_record(text);
            }
        }
    }
    if file.metadata()?.len() < meta.len() {
        return Err(io::Error::other(
            "Capture wrapped during analysis. Run it again.",
        ));
    }
    Ok(capture.report(range))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::records::OPERATION;

    #[test]
    fn pacing_correction_reports_real_lead_with_legacy_fallback() {
        let mut capture = Capture::default();
        let fields = [
            "real_lead=1",
            "real_lead=0 real_offset_auto=1",
            "real_offset_auto=1",
        ];
        for field in fields {
            capture
                .read_record(&format!(
                    "{OPERATION}pacing-profile version=2 pid=1 context=1 \
                     sample_end_monotonic_ms=1000 window_ms=1000 sources=60 \
                     frame_generation_enabled=1 configured_multiplier=4 {field}"
                ))
                .expect("pacing summary");
        }
        assert_eq!(
            capture
                .windows
                .iter()
                .map(|w| w.correction)
                .collect::<Vec<_>>(),
            [true, false, true]
        );
    }

    #[test]
    fn latency_joins_keep_recreated_swapchains_separate() {
        let mut capture = Capture::default();
        for (context, base, sim_latency) in [(11, SECOND, 45), (12, 4 * SECOND, 25)] {
            let source = (1, context, 1);
            let app = base + 400 * MS;
            let real = app + 20 * MS;
            capture.windows.push(Window {
                stream: (1, context),
                end: base + SECOND,
                duration_ms: 1000.0,
                sources: 1,
                skips: 0,
                errors: 0,
                multiplier: 1,
                cap: 0,
                configured_cap: 0,
                mode: 0,
                hold: false,
                correction: false,
            });
            capture.legacy_app.entry((1, 1)).or_default().push(app);
            let marker = capture.markers.entry((1, context)).or_default();
            marker.present.add(app - MS / 2);
            marker.simulation.add(real - sim_latency * MS);
            // Both swapchains reuse the source, ordinal, and feedback counters.
            let feedback = (1, context, 1);
            capture.outputs.entry(feedback).or_default().add(Output {
                key: source,
                ordinal: 1,
                at: app + MS,
                finished: app + 3 * MS,
                phase: 0,
                success: true,
            });
            capture.requests.entry(feedback).or_default().add(Request {
                key: source,
                at: app + 2 * MS,
                generated: false,
            });
            capture
                .outcomes
                .entry(feedback)
                .or_default()
                .add(Outcome::Shown {
                    at: real,
                    output: 1,
                    sequence: 1,
                    flags: 15,
                });
        }
        let report = capture.report(None).unwrap();
        assert_eq!(
            report.sections[0].timings[0].values,
            ["45.00", "45.00", "45.00", "1"]
        );
        assert_eq!(
            report.sections[1].timings[0].values,
            ["25.00", "25.00", "25.00", "1"]
        );
        assert_eq!(
            report
                .markdown()
                .matches("| Game present to real frame | 20.00 |")
                .count(),
            2
        );
    }

    #[test]
    fn ranks_and_capture_gap_without_a_pid() {
        let mut sample = [3, 1, 9, 2].map(|n| n * MS);
        assert_eq!(
            TimingRow::new("Sample", &mut sample).values,
            ["2.00", "9.00", "9.00", "4"]
        );
        let mut capture = Capture::default();
        capture.read_record(&format!(
            "{OPERATION}pacing-profile-capture-gap lost_records=2"
        ));
        assert!(capture.incomplete);
    }

    /// One second of FG off on the same stream, ending at `second + 1`.
    fn fg_off_window(second: u64, sources: u64) -> Window {
        Window {
            stream: (1, 1),
            end: (second + 1) * SECOND,
            duration_ms: 1000.0,
            sources,
            skips: 0,
            errors: 0,
            multiplier: 1,
            cap: 0,
            configured_cap: 0,
            mode: 0,
            hold: false,
            correction: false,
        }
    }

    #[test]
    fn sustained_frame_rate_change_splits_segments() {
        let mut capture = Capture::default();
        let sources = [230, 230, 230, 230, 230, 80, 80, 80, 80, 80];
        capture.windows = sources
            .iter()
            .enumerate()
            .map(|(second, &sources)| fg_off_window(second as u64, sources))
            .collect();
        let report = capture.report(None).unwrap();
        assert_eq!(report.sections.len(), 2);
        assert!(report.sections[0].heading.ends_with("230.0 base FPS"));
        assert!(report.sections[1].heading.ends_with("80.0 base FPS"));
    }

    #[test]
    fn one_stray_window_does_not_split_a_segment() {
        let mut capture = Capture::default();
        let sources = [80, 80, 230, 80, 80];
        capture.windows = sources
            .iter()
            .enumerate()
            .map(|(second, &sources)| fg_off_window(second as u64, sources))
            .collect();
        let report = capture.report(None).unwrap();
        assert_eq!(report.sections.len(), 1);
        assert!(report.sections[0].heading.ends_with("110.0 base FPS"));
    }

    #[test]
    fn held_window_stays_with_the_segment_it_was_measured_in() {
        let mut capture = Capture::default();
        capture.windows = [230, 230, 230, 230, 230, 80]
            .iter()
            .enumerate()
            .map(|(second, &sources)| fg_off_window(second as u64, sources))
            .collect();
        let mut settings_change = fg_off_window(6, 60);
        settings_change.multiplier = 2;
        capture.windows.push(settings_change);
        let report = capture.report(None).unwrap();
        assert_eq!(report.sections.len(), 2);
        // Five 230 windows and the held 80 window: 1230 sources over 6 s.
        assert!(report.sections[0].heading.ends_with("205.0 base FPS"));
        assert!(report.sections[1].heading.contains("2×"));
    }

    #[test]
    fn held_windows_are_recorded_under_the_segment_they_land_in() {
        let mut splitter = Splitter::default();
        for (second, sources) in [(0, 230), (1, 230), (2, 80), (3, 80)] {
            let window = fg_off_window(second, sources);
            splitter.push(window, window.end - SECOND);
        }
        let (segments, segment_windows) = splitter.finish();
        assert_eq!(segments.len(), 2);
        assert_eq!(
            segment_windows[&(1, 1)],
            [
                (0, SECOND, 0),
                (SECOND, 2 * SECOND, 0),
                (2 * SECOND, 3 * SECOND, 1),
                (3 * SECOND, 4 * SECOND, 1),
            ]
        );
    }
}
