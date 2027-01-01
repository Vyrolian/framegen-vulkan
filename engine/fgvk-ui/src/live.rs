//! Live readings from the renderer's bounded runtime snapshots. Saved capture discovery
//! is also shared with the log analyzer.

mod parse;
mod stats;
pub use stats::Reading;
pub(crate) use stats::{table, AntiLag, Host, Pacing, Period, Submission};
#[cfg(test)]
mod tests;

use crate::records::MAX_LINE;
use parse::parse_line;
use std::collections::{BTreeMap, HashMap};
use std::ffi::OsString;
use std::fmt;
use std::fs::{self, File};
use std::io::Read;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

const FILE_PREFIX: &str = "fgvk-rust-pacing-";
const OLD_FILE_PREFIX: &str = "fgvk-pacing-";
const FILE_SUFFIX: &str = ".log";
const FRESH: Duration = Duration::from_secs(3);
const MAX_SNAPSHOT: u64 = 2 << 20;
const SNAPSHOT_PREFIX: &str = "fgvk-live-";
const SNAPSHOT_SUFFIX: &str = ".snapshot";
/// `O_NOFOLLOW | O_NONBLOCK`, checked on x86_64. The latter keeps a replaced FIFO from blocking.
/// Aarch64 and riscv64 use the same values. The identity check also verifies the file on other targets.
/// `libc` is not a dependency of this crate, so the value is written out here.
#[cfg(any(
    target_arch = "x86_64",
    target_arch = "aarch64",
    target_arch = "riscv64"
))]
const LOG_OPEN_FLAGS: i32 = 0o404000;
#[cfg(not(any(
    target_arch = "x86_64",
    target_arch = "aarch64",
    target_arch = "riscv64"
)))]
const LOG_OPEN_FLAGS: i32 = 0;
/// `wp_presentation` feedback flags: VSYNC and ZERO_COPY.
const VSYNC: u64 = 0x1;
const ZERO_COPY: u64 = 0x8;

/// What the settings window shows for the live section.
#[derive(Debug, PartialEq)]
pub enum View {
    /// No game has published a fresh snapshot.
    NoGame,
    Readings(Vec<Row>),
}

/// One line of the live section.
#[derive(Debug, PartialEq)]
pub enum Row {
    Text(String),
    Display(Option<u64>),
    Table(Vec<Reading>),
    /// A reading with no records in its window: it names the checkbox that writes them.
    Needs {
        reading: &'static str,
        checkbox: &'static str,
    },
}

impl fmt::Display for Row {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Row::Text(text) => f.write_str(text),
            Row::Display(flags) => {
                let state = |mask, set| {
                    flags.map_or("—", |bits| {
                        if (bits & mask != 0) == set {
                            "true"
                        } else {
                            "false"
                        }
                    })
                };
                write!(
                    f,
                    "Direct scanout  {}  ·  Tearing  {}",
                    state(ZERO_COPY, true),
                    state(VSYNC, false)
                )
            }
            Row::Table(rows) => {
                writeln!(f, "Reading | Session | Last 5 s")?;
                for row in rows {
                    for (label, a, b) in row.export_rows() {
                        writeln!(f, "{label} | {a} | {b}")?;
                    }
                }
                Ok(())
            }
            Row::Needs { reading, checkbox } => write!(f, "{reading}: needs \"{checkbox}\""),
        }
    }
}

/// The newest complete live snapshot, refreshed once a second.
pub struct Follower {
    directories: Vec<PathBuf>,
    uid: Option<u32>,
    view: View,
    pub routes: Option<crate::queues::Active>,
    pub mismatches: Vec<Mismatch>,
}

pub struct Mismatch {
    pub profile: u64,
    pub actual: String,
    pub required: String,
}

fn mismatch(path: &Path, uid: u32, meta: &fs::Metadata) -> Option<Mismatch> {
    const LIMIT: u64 = 4096;
    let (file, info) = open_checked(path, uid, meta)?;
    if info.len() > LIMIT || !matches!(file.try_lock_shared(), Err(fs::TryLockError::WouldBlock)) {
        return None;
    }
    let mut text = String::new();
    file.take(LIMIT + 1).read_to_string(&mut text).ok()?;
    let mut lines = text.lines();
    let profile = lines
        .next()?
        .strip_prefix("fgvk-gpu-mismatch-v1 ")?
        .parse()
        .ok()?;
    let actual = lines.next()?;
    let required = lines.next()?;
    if actual.is_empty() || required.is_empty() || lines.next().is_some() || !text.ends_with('\n') {
        return None;
    }
    Some(Mismatch {
        profile,
        actual: actual.into(),
        required: required.into(),
    })
}

impl Follower {
    pub fn new(directories: Vec<PathBuf>, uid: Option<u32>) -> Self {
        Self {
            directories,
            uid,
            view: View::NoGame,
            routes: None,
            mismatches: Vec::new(),
        }
    }

    pub fn poll(&mut self, now: SystemTime) {
        (self.view, self.routes) = self.read_snapshot(now).unwrap_or((View::NoGame, None));
        self.mismatches.clear();
        if let Some(uid) = self.uid {
            for dir in &self.directories {
                self.mismatches.extend(
                    files(dir, uid, format!("{SNAPSHOT_PREFIX}{uid}-"), ".gpu")
                        .filter_map(|(path, meta)| mismatch(&path, uid, &meta)),
                );
            }
        }
    }

    fn read_snapshot(&self, now: SystemTime) -> Option<(View, Option<crate::queues::Active>)> {
        let uid = self.uid?;
        let mut candidates: Vec<_> = self
            .directories
            .iter()
            .flat_map(|dir| {
                files(
                    dir,
                    uid,
                    format!("{SNAPSHOT_PREFIX}{uid}-"),
                    SNAPSHOT_SUFFIX,
                )
            })
            .filter(|(_, meta)| meta.len() <= MAX_SNAPSHOT)
            .filter_map(|(path, meta)| {
                let modified = meta.modified().ok()?;
                is_fresh(modified, now).then_some((modified, path, meta))
            })
            .collect();
        candidates.sort_unstable_by_key(|(modified, _, _)| std::cmp::Reverse(*modified));
        let mut idle_view = None;
        for (_, path, listed) in candidates {
            let Some((file, _)) = open_checked(&path, uid, &listed) else {
                continue;
            };
            if let Some((idle, view, routes)) = Self::parse_snapshot(file) {
                if !idle {
                    return Some((view, routes));
                }
                idle_view.get_or_insert((view, None));
            }
        }
        idle_view
    }

    fn parse_snapshot(file: File) -> Option<(bool, View, Option<crate::queues::Active>)> {
        let mut snapshot = String::new();
        file.take(MAX_SNAPSHOT + 1)
            .read_to_string(&mut snapshot)
            .ok()?;
        if snapshot.len() as u64 > MAX_SNAPSHOT || !snapshot.ends_with('\n') {
            return None;
        }
        let (idle, view) = Self::decode(&snapshot)?;
        Some((idle, view, crate::queues::Active::read(&snapshot)))
    }

    fn decode(snapshot: &str) -> Option<(bool, View)> {
        let mut readings = Readings::default();
        let mut periods = [None, None];
        let mut submissions = [None, None];
        let mut host = [None, None];
        let mut anti_lag = [None, None];
        let mut pacing = [None, None];
        let mut invalid = false;
        let mut simulation = Latency::default();
        let mut application = Latency::default();
        let mut idle = false;
        for line in snapshot.lines().filter(|line| line.len() <= MAX_LINE) {
            if line.starts_with("fgvk-live-stats version=1 ") {
                if let Some((index, period)) = stats::parse(line) {
                    // Statistics precede the window events. Use their context
                    // to associate requests even in the first one-second window.
                    readings.context.get_or_insert(period.context);
                    invalid |= periods[index].replace(period).is_some();
                } else {
                    invalid = true;
                }
            } else if let Some((index, context, data)) = stats::submission(line) {
                submissions[index] = Some((context, data));
            } else if let Some((index, context, data)) = stats::host(line) {
                host[index] = Some((context, data));
            } else if let Some((index, context, data)) = stats::pacing(line) {
                pacing[index] = Some((context, data));
            } else if let Some((index, context, data)) = stats::anti_lag(line) {
                anti_lag[index] = Some((context, data));
            } else if let Some(record) = parse_line(line) {
                readings.apply(record);
            } else if let Some(values) =
                line.strip_prefix("fgvk-live-latency version=2 simulation ")
            {
                simulation = parse_latency(values).unwrap_or_default();
            } else if let Some(values) =
                line.strip_prefix("fgvk-live-latency version=2 application ")
            {
                application = parse_latency(values).unwrap_or_default();
            } else if line == "fgvk-live-idle" {
                idle = true;
            }
        }
        for (((period, extra), host), anti_lag) in
            periods.iter_mut().zip(submissions).zip(host).zip(anti_lag)
        {
            let Some(p) = period else { continue };
            if let Some((_, data)) = extra.filter(|(context, _)| *context == p.context) {
                p.submission = data;
            }
            if let Some((_, data)) = host.filter(|(context, _)| *context == p.context) {
                p.host = data;
            }
            if let Some((_, data)) = anti_lag.filter(|(context, _)| *context == p.context) {
                p.anti_lag = data;
            }
        }
        for (period, values) in periods.iter_mut().zip(pacing) {
            if let Some(p) = period {
                p.pacing = values
                    .filter(|(context, _)| *context == p.context)
                    .map(|(_, data)| data);
            }
        }
        if let [Some(session), Some(recent)] = periods {
            if !invalid
                && session.context == recent.context
                && (idle || readings.context == Some(session.context))
            {
                let mut rows = vec![if idle {
                    Row::Text("Waiting for frames".into())
                } else {
                    readings.latest.as_ref()?.modes()
                }];
                rows.push(if idle {
                    Row::Display(None)
                } else {
                    readings.display()
                });
                rows.push(Row::Table(table([session, recent])));
                return Some((idle, View::Readings(rows)));
            }
        }
        let mut rows = if idle {
            vec![Row::Text("Waiting for frames".to_owned())]
        } else {
            readings.latest.as_ref()?;
            readings.rows()
        };
        rows.extend(latency_rows(simulation, application));
        Some((idle, View::Readings(rows)))
    }

    pub fn view(&self) -> &View {
        &self.view
    }
}

#[derive(Clone, Copy, Default)]
struct Latency {
    session: Option<f64>,
    recent: Option<f64>,
}

// Legacy snapshots carry both roles. Validate the whole record, but show only
// the latency of real frames, just as in the percentile table.
fn parse_latency(values: &str) -> Option<Latency> {
    let mut fields = values.split_whitespace();
    let mut read = |role: &str| {
        if fields.next()? != role {
            return None;
        }
        let mut mean = || {
            let field = fields.next()?;
            if field == "-" {
                return Some(None);
            }
            let value: f64 = field.parse().ok()?;
            (value.is_finite() && value >= 0.0).then_some(Some(value))
        };
        Some(Latency {
            session: mean()?,
            recent: mean()?,
        })
    };
    let real = read("real")?;
    read("generated")?;
    fields.next().is_none().then_some(real)
}

fn latency_rows(sim: Latency, app: Latency) -> Vec<Row> {
    let mut rows = Vec::new();
    let mut row = |label: &str, average: Latency| {
        let format = |value: Option<f64>| {
            value.map_or_else(|| "—".to_owned(), |value| format!("{value:.1} ms"))
        };
        rows.push(Row::Text(format!(
            "{label}, real · Session {} · Last 5 s {}",
            format(average.session),
            format(average.recent),
        )));
    };
    if sim.session.is_some() {
        row("Simulation-to-screen latency", sim);
    }
    if app.session.is_some()
        && (sim.session.is_none() || sim.recent.is_none() && app.recent.is_some())
    {
        row("Application present-to-screen latency", app);
    }
    if rows.is_empty() {
        rows.push(Row::Text("Screen latency unavailable".to_owned()));
    }
    rows
}

pub fn runtime_directories(uid: u32) -> Vec<PathBuf> {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .unwrap_or_else(|| PathBuf::from(format!("/run/user/{uid}")))
        .join("fgvk-live");
    vec![PathBuf::from(format!("/dev/shm/fgvk-live-{uid}")), runtime]
}

/// `${TMPDIR:-/tmp}` as the layer chooses it: an empty or relative TMPDIR means `/tmp`.
pub fn log_directory(lookup: impl Fn(&str) -> Option<OsString>) -> PathBuf {
    lookup("TMPDIR")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .unwrap_or_else(|| PathBuf::from("/tmp"))
}

pub fn saved_log_directory(lookup: impl Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    let home = PathBuf::from(lookup("HOME")?);
    home.is_absolute().then(|| home.join("fgvk-logs"))
}

/// This process's effective uid, which the layer uses in its log names. `/proc/self` takes the
/// effective uid as its owner while the process is dumpable, which a settings window always is.
pub fn own_uid() -> Option<u32> {
    fs::metadata("/proc/self").ok().map(|meta| meta.uid())
}

fn is_fresh(modified: SystemTime, now: SystemTime) -> bool {
    // A modification time after `now` (a clock step) counts as fresh.
    match now.duration_since(modified) {
        Ok(age) => age <= FRESH,
        Err(_) => true,
    }
}

/// Pacing logs of the current renderer, and those from before 2.0.0, which carry the user ID.
pub fn log_files(directory: &Path, uid: u32) -> impl Iterator<Item = (PathBuf, fs::Metadata)> {
    files(directory, uid, FILE_PREFIX.to_owned(), FILE_SUFFIX).chain(files(
        directory,
        uid,
        format!("{OLD_FILE_PREFIX}{uid}-"),
        FILE_SUFFIX,
    ))
}

fn files<'a>(
    directory: &Path,
    uid: u32,
    prefix: String,
    suffix: &'a str,
) -> impl Iterator<Item = (PathBuf, fs::Metadata)> + 'a {
    fs::read_dir(directory)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(move |entry| {
            let name = entry.file_name();
            let name = name.to_str()?;
            if !(name.starts_with(&prefix) && name.ends_with(suffix)) {
                return None;
            }
            let path = entry.path();
            let meta = fs::symlink_metadata(&path).ok()?;
            (meta.file_type().is_file() && meta.uid() == uid).then_some((path, meta))
        })
}

/// Opens `path` without following a link, then checks that the open file is the one listed (same
/// device and inode), is regular and belongs to `uid`.
pub(crate) fn open_checked(
    path: &Path,
    uid: u32,
    listed: &fs::Metadata,
) -> Option<(File, fs::Metadata)> {
    if !listed.file_type().is_file() || listed.uid() != uid {
        return None;
    }
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(LOG_OPEN_FLAGS)
        .open(path)
        .ok()?;
    let meta = file.metadata().ok()?;
    let same_file = meta.dev() == listed.dev() && meta.ino() == listed.ino();
    (same_file && meta.file_type().is_file() && meta.uid() == uid).then_some((file, meta))
}

/// The record kinds the live section reads. Other operations are skipped.
#[derive(Debug, PartialEq)]
enum Record {
    Summary(Summary),
    Request {
        key: WaylandKey,
        request: Request,
    },
    Presented {
        key: WaylandKey,
        presented: Presented,
    },
    /// The outcome of a request that was not presented.
    Ended {
        key: WaylandKey,
        discarded: bool,
    },
    Marker(SourceSample),
    Split(SplitSample),
}

#[derive(Debug, PartialEq)]
struct Summary {
    context: u64,
    window_ms: f64,
    sources: u64,
    output_attempts: u64,
    skipped: u64,
    internal_images: Option<bool>,
    configured_multiplier: Option<u64>,
    game_modes: String,
    real_modes: String,
    generated_modes: String,
}

impl Summary {
    fn modes(&self) -> Row {
        Row::Text(format!(
            "Game: {} · Real: {} · Generated: {}",
            self.game_modes, self.real_modes, self.generated_modes
        ))
    }
}

#[derive(Debug, PartialEq, Eq, Hash, Clone, Copy)]
struct WaylandKey {
    pid: u64,
    surface: u64,
    feedback: u64,
}

#[derive(Debug, PartialEq)]
struct Request {
    context: u64,
    source: u64,
    generated: bool,
}

#[derive(Debug, PartialEq)]
struct Presented {
    presented_ns: u64,
    refresh_ns: u64,
    flags: u64,
}

/// Identifies one output: the process, the swapchain context and the source frame it came from.
#[derive(Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Clone, Copy)]
struct SourceKey {
    pid: u64,
    context: u64,
    source: u64,
}

#[derive(Debug, PartialEq)]
struct SourceSample {
    key: SourceKey,
    generated: bool,
    start_ns: u64,
}

#[derive(Debug, PartialEq)]
struct SplitSample {
    key: SourceKey,
    fg_start_ns: u64,
    prepass_end_ns: u64,
    generated_end_ns: u64,
}

/// A presented output, with the request that produced it.
struct Output {
    tag: u64,
    key: SourceKey,
    generated: bool,
    feedback: u64,
    presented_ns: u64,
    refresh_ns: u64,
    flags: u64,
}

/// A request waiting for its outcome.
struct Pending {
    tag: u64,
    request: Request,
}

/// A time on the device or compositor clock, ordered within its source.
#[derive(Clone, Copy)]
struct Timed {
    tag: u64,
    key: SourceKey,
    generated: bool,
    order: u64,
    at: u64,
}

struct Split {
    tag: u64,
    fg_start_ns: u64,
    prepass_end_ns: u64,
    generated_end_ns: u64,
}

/// Records carry the tag of the window they belong to: the
/// number of summaries read before them. The window of tag `t` is the one the summary that ends it
/// reports, so the shown window is tag `summaries - 1`.
#[derive(Default)]
struct Readings {
    /// The swapchain context the readings follow. A summary of another context starts over.
    context: Option<u64>,
    summaries: u64,
    latest: Option<Summary>,
    requests: HashMap<WaylandKey, Pending>,
    outputs: Vec<Output>,
    discards: Vec<u64>,
    markers: Vec<Timed>,
    splits: Vec<Split>,
    sequence: u64,
}

impl Readings {
    fn apply(&mut self, record: Record) {
        match record {
            Record::Summary(summary) => self.summary(summary),
            other => self.sample(other),
        }
    }

    fn summary(&mut self, summary: Summary) {
        if self.context != Some(summary.context) {
            *self = Readings {
                context: Some(summary.context),
                ..Readings::default()
            };
        }
        self.summaries += 1;
        // Keep the shown window (summaries - 1) and the one before it, for reals that open a pair.
        let keep = self.summaries.saturating_sub(2);
        self.requests.retain(|_, pending| pending.tag >= keep);
        self.outputs.retain(|output| output.tag >= keep);
        self.discards.retain(|&tag| tag >= keep);
        self.markers.retain(|marker| marker.tag >= keep);
        self.splits.retain(|split| split.tag >= keep);
        self.latest = Some(summary);
    }

    /// Records before the first summary of a context belong to no known window and are dropped.
    fn sample(&mut self, record: Record) {
        let Some(context) = self.context else {
            return;
        };
        let tag = self.summaries;
        self.sequence += 1;
        match record {
            Record::Request { key, request } if request.context == context => {
                self.requests.insert(key, Pending { tag, request });
            }
            Record::Presented { key, presented } => {
                if let Some(pending) = self.requests.remove(&key) {
                    let request = pending.request;
                    self.outputs.push(Output {
                        tag: pending.tag,
                        key: SourceKey {
                            pid: key.pid,
                            context,
                            source: request.source,
                        },
                        generated: request.generated,
                        feedback: key.feedback,
                        presented_ns: presented.presented_ns,
                        refresh_ns: presented.refresh_ns,
                        flags: presented.flags,
                    });
                }
            }
            Record::Ended { key, discarded } => {
                if let Some(pending) = self.requests.remove(&key) {
                    if discarded {
                        self.discards.push(pending.tag);
                    }
                }
            }
            Record::Marker(sample) if sample.key.context == context => self.markers.push(Timed {
                tag,
                key: sample.key,
                generated: sample.generated,
                order: self.sequence,
                at: sample.start_ns,
            }),
            Record::Split(sample) if sample.key.context == context => self.splits.push(Split {
                tag,
                fg_start_ns: sample.fg_start_ns,
                prepass_end_ns: sample.prepass_end_ns,
                generated_end_ns: sample.generated_end_ns,
            }),
            _ => {}
        }
    }

    fn display(&self) -> Row {
        let shown = self.summaries.saturating_sub(1);
        let last = self.outputs.iter().rev().find(|output| output.tag == shown);
        Row::Display(last.map(|output| output.flags))
    }

    fn rows(&self) -> Vec<Row> {
        let mut rows = Vec::new();
        match &self.latest {
            Some(summary) => {
                rows.push(summary.modes());
                if let Some(on) = summary.internal_images {
                    rows.push(Row::Text(format!(
                        "Internal images: {}",
                        if on { "on" } else { "off" }
                    )));
                }
                rows.push(Row::Text(format!(
                    "Real {:.0} fps · Output {:.0} fps · Skipped {}",
                    per_second(summary.sources, summary.window_ms),
                    per_second(summary.output_attempts, summary.window_ms),
                    summary.skipped
                )));
            }
            None => return rows,
        }
        let multiplier = self
            .latest
            .as_ref()
            .and_then(|summary| summary.configured_multiplier);
        let shown = self.summaries.saturating_sub(1);
        self.on_screen_rows(shown, multiplier, &mut rows);
        self.gpu_row(shown, &mut rows);
        rows
    }

    fn on_screen_rows(&self, shown: u64, multiplier: Option<u64>, rows: &mut Vec<Row>) {
        // A presented time that another output shares is ambiguous, so it is left out of the
        // placement and the refresh interval (as the Python report leaves out ambiguous pairs).
        let mut counts: HashMap<u64, u32> = HashMap::new();
        for output in &self.outputs {
            *counts.entry(output.presented_ns).or_default() += 1;
        }
        let unique = |output: &&Output| counts.get(&output.presented_ns) == Some(&1);
        let shown_outputs: Vec<&Output> = self
            .outputs
            .iter()
            .filter(|output| output.tag == shown)
            .collect();
        let unique_outputs: Vec<Timed> = self
            .outputs
            .iter()
            .filter(unique)
            .map(|output| Timed {
                tag: output.tag,
                key: output.key,
                generated: output.generated,
                order: output.feedback,
                at: output.presented_ns,
            })
            .collect();
        match placement(&unique_outputs, shown, multiplier) {
            Some(placed) => rows.push(Row::Text(format!(
                "Generated frame: {}, on screen",
                placed.text()
            ))),
            None => {
                if let Some(placed) = placement(&self.markers, shown, multiplier) {
                    rows.push(Row::Text(format!(
                        "Generated frame: {}, GPU clock",
                        placed.text()
                    )));
                }
            }
        }
        let real_outputs: Vec<&Output> = shown_outputs
            .iter()
            .copied()
            .filter(|output| !output.generated && unique(output))
            .collect();
        if let Some(ratio) = refresh_ratio(&real_outputs) {
            rows.push(Row::Text(format!(
                "Real frames: {ratio:.1} refreshes apart"
            )));
        }

        let discarded = self.discards.iter().filter(|&&tag| tag == shown).count();
        if shown_outputs.is_empty() {
            if discarded > 0 {
                rows.push(Row::Text(format!("Discarded: {discarded}")));
            }
            return;
        }
        rows.push(self.display());
        rows.push(Row::Text(format!("Discarded: {discarded}")));
    }

    fn gpu_row(&self, shown: u64, rows: &mut Vec<Row>) {
        let mut cost = Vec::new();
        let mut prepass = Vec::new();
        for split in self.splits.iter().filter(|split| split.tag == shown) {
            if split.fg_start_ns == 0 {
                continue;
            }
            if split.generated_end_ns >= split.fg_start_ns {
                cost.push((split.generated_end_ns - split.fg_start_ns) as f64 / 1e6);
            }
            if split.prepass_end_ns >= split.fg_start_ns {
                prepass.push((split.prepass_end_ns - split.fg_start_ns) as f64 / 1e6);
            }
        }
        match summarize(&cost) {
            Some((mean, worst)) => {
                let text = match summarize(&prepass) {
                    Some((prepass_mean, _)) => format!(
                        "Generated frame GPU: {mean:.1} ms (worst {worst:.1}), prepass {prepass_mean:.1}"
                    ),
                    None => format!("Generated frame GPU: {mean:.1} ms (worst {worst:.1})"),
                };
                rows.push(Row::Text(text));
            }
            None => rows.push(Row::Needs {
                reading: "Generated frame GPU",
                checkbox: "GPU cost",
            }),
        }
    }
}

fn per_second(count: u64, window_ms: f64) -> f64 {
    count as f64 * 1000.0 / window_ms
}

/// The mean and the largest value of a list of milliseconds, or `None` when it is empty.
fn summarize(values: &[f64]) -> Option<(f64, f64)> {
    if values.is_empty() {
        return None;
    }
    let mean = values.iter().sum::<f64>() / values.len() as f64;
    let worst = values.iter().copied().fold(f64::MIN, f64::max);
    Some((mean, worst))
}

/// Mean and worst absolute placement error of the generated outputs of one window, in ms.
struct Placement {
    mean_ms: f64,
    worst_ms: f64,
}

impl Placement {
    fn text(&self) -> String {
        format!("{} (worst {:.2})", signed_ms(self.mean_ms), self.worst_ms)
    }
}

/// `+0.21 ms late` or `0.21 ms early`; a value that rounds to zero is `0.00 ms`.
fn signed_ms(mean_ms: f64) -> String {
    let rounded = (mean_ms * 100.0).round() / 100.0;
    if rounded > 0.0 {
        format!("+{rounded:.2} ms late")
    } else if rounded < 0.0 {
        format!("{:.2} ms early", -rounded)
    } else {
        "0.00 ms".to_owned()
    }
}

/// Placement of the generated outputs of window `shown` between their reals. With `k = m - 1`
/// generated outputs between two reals of consecutive sources, the i-th (1-based, in request
/// order) has the target `before + i/(k+1) * (after - before)`; for m = 2 that is the midpoint.
/// A group with fewer or more outputs than `k` (a skip) is left out, since its slots are unknown.
fn placement(items: &[Timed], shown: u64, multiplier: Option<u64>) -> Option<Placement> {
    let mut reals: HashMap<SourceKey, u64> = HashMap::new();
    for item in items.iter().filter(|item| !item.generated) {
        reals.insert(item.key, item.at);
    }
    let mut groups: BTreeMap<SourceKey, Vec<Timed>> = BTreeMap::new();
    for item in items
        .iter()
        .filter(|item| item.generated && item.tag == shown)
    {
        groups.entry(item.key).or_default().push(*item);
    }
    let mut errors = Vec::new();
    for (key, mut members) in groups {
        let Some(previous) = key.source.checked_sub(1) else {
            continue;
        };
        let before_key = SourceKey {
            source: previous,
            ..key
        };
        let (Some(&before), Some(&after)) = (reals.get(&before_key), reals.get(&key)) else {
            continue;
        };
        if after <= before {
            continue;
        }
        let slots = match multiplier {
            Some(multiplier) => multiplier.saturating_sub(1),
            None => members.len() as u64,
        };
        if slots == 0 || members.len() as u64 != slots {
            continue;
        }
        members.sort_by_key(|member| member.order);
        let span = (after - before) as f64;
        for (index, member) in members.iter().enumerate() {
            let fraction = (index as f64 + 1.0) / (slots as f64 + 1.0);
            let target = before as f64 + fraction * span;
            errors.push((member.at as f64 - target) / 1e6);
        }
    }
    if errors.is_empty() {
        return None;
    }
    let count = errors.len() as f64;
    Some(Placement {
        mean_ms: errors.iter().sum::<f64>() / count,
        worst_ms: errors
            .iter()
            .fold(0.0, |worst, error| worst.max(error.abs())),
    })
}

/// The mean on-screen interval between consecutive reals (by source), in refresh intervals, using
/// the refresh of the presented records. `None` when no pair or no refresh is known.
fn refresh_ratio(reals: &[&Output]) -> Option<f64> {
    let mut at: HashMap<u64, u64> = HashMap::new();
    let mut refreshes = Vec::new();
    for output in reals {
        at.insert(output.key.source, output.presented_ns);
        if output.refresh_ns > 0 {
            refreshes.push(output.refresh_ns);
        }
    }
    let mut gaps = Vec::new();
    for (&source, &start) in &at {
        if let Some(&end) = at.get(&(source + 1)) {
            if end > start {
                gaps.push((end - start) as f64);
            }
        }
    }
    if gaps.is_empty() || refreshes.is_empty() {
        return None;
    }
    refreshes.sort_unstable();
    let refresh = refreshes[refreshes.len() / 2] as f64;
    Some(gaps.iter().sum::<f64>() / gaps.len() as f64 / refresh)
}
