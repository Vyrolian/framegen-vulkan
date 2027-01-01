//! Pacing logs of the current renderer. A log is read once on a background thread. Any period of
//! it can then be measured, by the same definitions as the live readings.

use crate::live::{self, Period, Reading};
use crate::records::MAX_LINE;
use std::collections::{BTreeSet, HashMap};
use std::io::{self, BufRead, BufReader, Read};
use std::ops::Range;
use std::path::Path;

const HEADER: &str = "framegen-vulkan: Rust pacing ";
const SECOND: u64 = 1_000_000_000;
/// The clock of every other time in the log.
const MONOTONIC: u64 = 1;
const VSYNC: u64 = 1;
const ZERO_COPY: u64 = 8;
/// Present modes by their Vulkan number.
const MODES: [&str; 4] = ["immediate", "mailbox", "fifo", "fifo_relaxed"];

/// What a timing sample measures.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Timing {
    RealTime,
    GeneratedTime,
    RealGapError,
    DisplaySpacing,
    SubmitSpacing,
    SubmitGap,
    SubmitDelay,
    AntiLagSubmit,
    AntiLagScreen,
    GapChange,
    Simulation,
    Application,
    Generated,
    Copy,
    Hold,
    Late,
    GameGap,
    ShownGap,
}

const TIMINGS: usize = Timing::ShownGap as usize + 1;

/// Times are nanoseconds from the start of the log. Every list is sorted by time.
#[derive(Default)]
pub struct Log {
    pub length: u64,
    pub dropped: u64,
    game: Vec<u64>,
    shown: Vec<(u64, u64)>, // Time and feedback flags.
    lost: Vec<u64>,
    outputs: Vec<(u64, Modes)>,
    timings: [Vec<(u64, u64)>; TIMINGS],
    reflex: Vec<(u64, bool)>,
}

#[derive(Clone, Copy, Default)]
struct Modes {
    unreliable: bool,
    generated: bool,
    skipped: Option<u64>,
    game: u64,
    output: u64,
}

#[derive(Clone, Copy, Default)]
struct Output {
    source: u64,
    entered: u64,
    scheduled: u64,
    started: u64,
    modes: Modes,
    asked: bool,
    has_entry: bool,
    /// The compositor's answer. A discarded output has no time on screen.
    answer: Option<Option<(u64, u64, u64)>>, // Time, clock and flags.
}

/// Older logs have frame IDs but no swapchain key.
type Marker = (Option<u64>, u64);

#[derive(Default)]
struct Raw {
    outputs: HashMap<(u64, u64), Output>, // By context and ordinal.
    reflex_ids: HashMap<(u64, u64), Marker>,
    sources: HashMap<(u64, u64), u64>,
    anti_lag: HashMap<(u64, u64), (u64, u64)>,
    simulations: Vec<(u64, Marker)>,
    sleeps: Vec<u64>,
    copies: Vec<((u64, u64), u64)>,
    reflex: Vec<(u64, bool)>,
    dropped: u64,
}

impl Raw {
    fn line(&mut self, line: &str) -> Option<()> {
        let line = line.strip_prefix(HEADER)?;
        if let Some(end) = line.strip_prefix("writer ") {
            self.dropped = end.split_once("dropped=")?.1.trim().parse().ok()?;
            return None;
        }
        let mut event = "";
        let mut chain = None;
        let mut anti_lag = 0;
        let (mut context, mut source, mut ordinal, mut generated) = (0, 0, 0, 0);
        let (mut at, mut arrival, mut clock, mut flags, mut id, mut on) = (0, 0, 0, 0, 0, 0);
        let (mut begin, mut end, mut period, mut failed) = (0u64, 0u64, 0f64, false);
        let mut output = Output::default();
        for (key, value) in line.split(' ').filter_map(|token| token.split_once('=')) {
            let number = || value.parse::<u64>().unwrap_or_default();
            match key {
                "event" => event = value,
                "context" => context = number(),
                "source" => source = number(),
                "ordinal" => ordinal = number(),
                "generated" => generated = number(),
                "reflex_id" => id = number(),
                "chain" => chain = value.parse().ok(),
                "skipped" => output.modes.skipped = value.parse().ok(),
                "low_latency" => on = number(),
                "monotonic_ns" | "presented_ns" => at = number(),
                "clock_id" => clock = number(),
                "flags" => flags = number(),
                "arrival_ns" => arrival = number(),
                "entered_ns" => output.entered = number(),
                "anti_lag_ns" => anti_lag = number(),
                "scheduled_ns" => output.scheduled = number(),
                "started_ns" => output.started = number(),
                "feedback" => output.asked = value == "1",
                "application_mode" => output.modes.game = number(),
                "output_mode" => output.modes.output = number(),
                "result" => failed = value.starts_with('-'),
                "begin_ticks" => begin = number(),
                "end_ticks" => end = number(),
                "period_ns" => period = value.parse().unwrap_or_default(),
                _ => {}
            }
        }
        let key = (context, ordinal);
        match event {
            "source" => {
                if anti_lag != 0 && anti_lag <= output.entered {
                    self.anti_lag
                        .entry((context, source))
                        .and_modify(|sample| *sample = (0, 0))
                        .or_insert((output.entered, anti_lag));
                }
                if id != 0 {
                    self.reflex_ids.insert((context, source), (chain, id));
                }
                if output.entered != 0 {
                    self.sources
                        .entry((context, source))
                        .or_insert(output.entered);
                }
            }
            "simulation" if at != 0 => self.simulations.push((at, (chain, id))),
            "sleep" if at != 0 => self.sleeps.push(at),
            "reflex" if at != 0 => self.reflex.push((at, on == 1)),
            "output" if !failed && output.started != 0 => {
                output.source = source;
                output.modes.generated = generated != 0;
                output.has_entry = output.entered != 0;
                if output.entered == 0 {
                    output.entered = arrival;
                }
                let slot = self.outputs.entry(key).or_default();
                output.answer = slot.answer;
                *slot = output;
            }
            "presented" if at != 0 => {
                self.outputs.entry(key).or_default().answer = Some(Some((at, clock, flags)));
            }
            "discarded" => self.outputs.entry(key).or_default().answer = Some(None),
            "copy-gpu" if period > 0.0 && end > begin => {
                let ns = ((end - begin) as f64 * period).round() as u64;
                self.copies.push((key, ns));
            }
            _ => {}
        }
        Some(())
    }

    // Choose the busiest swapchain in an overlap, with a stable tie break.
    // Retain separate runs across recreations. Use source time for the spans
    // so late presentation feedback cannot join consecutive swapchains.
    fn select_contexts(&mut self) {
        let mut spans = HashMap::new();
        let mut observe = |context: u64, at: u64| {
            let (start, end, count) = spans.entry(context).or_insert((at, at, 0usize));
            *start = at.min(*start);
            *end = at.max(*end);
            *count += 1;
        };
        for (&(context, _), &at) in &self.sources {
            observe(context, at);
        }
        for (&(context, _), output) in &self.outputs {
            if output.entered == 0 {
                observe(context, output.started);
            }
        }
        if spans.len() < 2 {
            return;
        }
        let mut ranked: Vec<_> = spans.into_iter().collect();
        ranked
            .sort_unstable_by_key(|&(context, (_, _, count))| (std::cmp::Reverse(count), context));
        let mut selected = BTreeSet::new();
        let mut ranges = std::collections::BTreeMap::new();
        for (context, (start, end, _)) in ranked {
            if ranges
                .range(..=end)
                .next_back()
                .is_some_and(|(_, &last)| last >= start)
            {
                continue;
            }
            ranges.insert(start, end);
            selected.insert(context);
        }
        self.sources
            .retain(|(context, _), _| selected.contains(context));
        self.outputs
            .retain(|(context, _), _| selected.contains(context));
    }

    fn finish(mut self) -> Option<Log> {
        self.simulations.sort_unstable();
        self.sleeps.sort_unstable();
        let mut log = Log {
            dropped: self.dropped,
            reflex: std::mem::take(&mut self.reflex),
            ..Log::default()
        };
        let mut simulations: HashMap<Marker, Vec<u64>> = HashMap::new();
        let mut previous = 0;
        for &(at, id) in &self.simulations {
            simulations.entry(id).or_default().push(at);
            let sleep = self.sleeps[..self.sleeps.partition_point(|&t| t <= at)].last();
            if let Some(&sleep) = sleep.filter(|&&t| t > previous) {
                log.add(Timing::Hold, at, at - sleep);
            }
            previous = at;
        }
        // An answer whose output was dropped from the log has no start.
        self.outputs.retain(|_, output| output.started != 0);
        // Include sources with no output. Older files only have entry times
        // on outputs, and watch mode can identify the same source twice.
        for (&(context, _), output) in &self.outputs {
            if output.entered != 0 {
                self.sources
                    .entry((context, output.source))
                    .or_insert(output.entered);
            }
        }
        self.select_contexts();
        let mut sources: Vec<_> = self.sources.into_iter().collect();
        sources.sort_unstable_by_key(|&(key, _)| key);
        let mut starts = HashMap::new();
        for chain in sources.chunk_by(|a, b| a.0 .0 == b.0 .0) {
            let mut last = None;
            for &(key, entered) in chain {
                if let Some(at) = last {
                    log.add(Timing::GameGap, entered, entered.saturating_sub(at));
                }
                last = Some(entered);
                log.game.push(entered);
                if let Some(times) = self
                    .reflex_ids
                    .get(&key)
                    .and_then(|id| simulations.get_mut(id))
                {
                    let n = times.partition_point(|&t| t <= entered);
                    if n > 0 {
                        starts.insert(key, times[n - 1]);
                        times.drain(..n);
                    }
                }
            }
        }
        for (key, ns) in &self.copies {
            if let Some(output) = self.outputs.get(key).filter(|o| !o.modes.generated) {
                log.add(Timing::Copy, output.started, *ns);
            }
        }
        let mut outputs: Vec<_> = self.outputs.into_iter().collect();
        outputs.sort_unstable_by_key(|&(key, _)| key);
        for swapchain in outputs.chunk_by_mut(|a, b| a.0 .0 == b.0 .0) {
            check_display_times(swapchain);
            let mut screen = Screen::default();
            let mut submitted = Screen::default();
            let mut last_slot = None;
            for &((context, ordinal), output) in swapchain.iter() {
                log.outputs.push((output.started, output.modes));
                if ordinal == 0 || submitted.ordinal.and_then(|n| n.checked_add(1)) != Some(ordinal)
                {
                    last_slot = None;
                }
                if ordinal != 0 && output.scheduled != 0 {
                    let kind = if output.modes.generated {
                        Timing::GeneratedTime
                    } else {
                        Timing::RealTime
                    };
                    log.add(
                        kind,
                        output.started,
                        output.started.abs_diff(output.scheduled),
                    );
                }
                if !output.modes.generated {
                    if let Some((last, slot)) = submitted.real.zip(last_slot) {
                        if output.started > last && output.scheduled > slot {
                            log.add(
                                Timing::RealGapError,
                                output.started,
                                (output.started - last).abs_diff(output.scheduled - slot),
                            );
                        }
                    }
                    last_slot = (ordinal != 0 && output.scheduled != 0).then_some(output.scheduled);
                }
                submitted.next(&mut log, ordinal, output.modes, Some(output.started), true);
                let anti_lag = self
                    .anti_lag
                    .get(&(context, output.source))
                    .copied()
                    .filter(|&(entered, start)| {
                        start != 0
                            && entered == output.entered
                            && output.has_entry
                            && output.started >= entered
                    });
                if !output.modes.generated && output.has_entry && output.started >= output.entered {
                    if let Some((_, start)) = anti_lag {
                        log.add(
                            Timing::AntiLagSubmit,
                            output.started,
                            output.started - start,
                        );
                    }
                    log.add(
                        Timing::SubmitDelay,
                        output.started,
                        output.started - output.entered,
                    );
                }
                if output.scheduled != 0 {
                    let late = output.started.saturating_sub(output.scheduled);
                    log.add(Timing::Late, output.started, late);
                }
                if !output.asked {
                    continue;
                }
                let Some(answer) = output.answer else {
                    // A missing answer might have been a real frame.
                    screen = Screen::default();
                    continue;
                };
                if answer.is_some_and(|(_, clock, _)| clock != MONOTONIC) {
                    screen = Screen::default();
                    continue;
                }
                let generated = output.modes.generated;
                if output.modes.unreliable {
                    screen = Screen::default();
                } else {
                    screen.next(
                        &mut log,
                        ordinal,
                        output.modes,
                        answer.map(|(at, ..)| at),
                        false,
                    );
                }
                let Some((at, _, flags)) = answer else {
                    log.lost.push(output.started);
                    continue;
                };
                log.shown.push((at, flags));
                if output.modes.unreliable || output.entered == 0 || at <= output.entered {
                    continue;
                }
                let simulation = starts
                    .get(&(context, output.source))
                    .filter(|&&start| start <= output.entered);
                match (generated, simulation) {
                    (false, simulation) => {
                        log.add(Timing::Application, at, at - output.entered);
                        if let Some((_, start)) = anti_lag {
                            log.add(Timing::AntiLagScreen, at, at - start);
                        }
                        if let Some(start) = simulation {
                            log.add(Timing::Simulation, at, at - start);
                        }
                    }
                    (true, Some(start)) => log.add(Timing::Generated, at, at - start),
                    (true, None) => {}
                }
            }
        }
        log.align()
    }
}

// Match Live's five-second exclusion on both sides of a clock fault.
// A raw log dates each output by its present call, instead of the snapshot
// writer's observation time. Never carry the exclusion across a change of
// the compositor's VSync or scanout flags. Each output is visited at most
// once when removing earlier samples, even if every timestamp is bad.
fn check_display_times(chain: &mut [((u64, u64), Output)]) {
    let mut start = 0;
    let mut previous = None;
    let mut mode = None;
    let mut resume = 0;
    for i in 0..chain.len() {
        let output = chain[i].1;
        let Some(Some((at, MONOTONIC, flags))) = output.answer else {
            continue;
        };
        let next = flags & (VSYNC | ZERO_COPY);
        if mode.replace(next).is_some_and(|last| last != next) {
            start = i;
            previous = None;
            resume = 0;
        }
        if at < output.started || previous.is_some_and(|last| at <= last) {
            while start < i && output.started.saturating_sub(chain[start].1.started) >= 5 * SECOND {
                start += 1;
            }
            for (_, entry) in &mut chain[start..=i] {
                entry.modes.unreliable = true;
            }
            start = i + 1;
            resume = output.started.saturating_add(5 * SECOND);
        } else if output.started < resume {
            chain[i].1.modes.unreliable = true;
        }
        previous = Some(at);
    }
}

/// The frames of one swapchain in the order in which they were sent, as in the live statistics.
#[derive(Default)]
struct Screen {
    last: Option<u64>,
    real: Option<u64>,
    gap: Option<u64>,
    ordinal: Option<u64>,
    generated: Vec<u64>,
    broken: bool,
}

impl Screen {
    fn next(
        &mut self,
        log: &mut Log,
        ordinal: u64,
        modes: Modes,
        shown: Option<u64>,
        submitted: bool,
    ) {
        if self
            .ordinal
            .is_some_and(|last| last.checked_add(1) != Some(ordinal))
        {
            *self = Self::default();
        }
        self.ordinal = Some(ordinal);
        self.broken |= modes.skipped.is_some_and(|n| n > 0);
        let Some(at) = shown else {
            // A lost output breaks a midpoint, but not the gap between two displayed real frames.
            self.generated.clear();
            self.broken = true;
            return;
        };
        if let Some(gap) = self
            .last
            .filter(|_| !submitted)
            .and_then(|last| at.checked_sub(last))
        {
            log.add(Timing::ShownGap, at, gap);
        }
        self.last = Some(at);
        if modes.generated {
            self.generated.push(at);
            return;
        }
        if let Some(left) = self.real {
            self.gap = at
                .checked_sub(left)
                .filter(|&gap| gap != 0)
                .inspect(|&gap| {
                    if let Some(previous) = self.gap {
                        let metric = if submitted {
                            Timing::SubmitGap
                        } else {
                            Timing::GapChange
                        };
                        log.add(metric, at, gap.abs_diff(previous));
                    }
                    let mut previous = left;
                    let ordered = self.generated.iter().all(|&t| {
                        let after = t > previous && t < at;
                        previous = t;
                        after
                    });
                    if ordered && !self.broken {
                        let steps = self.generated.len() as u64 + 1;
                        let kind = if submitted {
                            Timing::SubmitSpacing
                        } else {
                            Timing::DisplaySpacing
                        };
                        for (index, &t) in self.generated.iter().enumerate() {
                            let target =
                                (u128::from(gap) * (index as u128 + 1) / u128::from(steps)) as u64;
                            log.add(kind, at, (t - left).abs_diff(target));
                        }
                    }
                });
        }
        self.real = Some(at);
        self.broken = false;
        self.generated.clear();
    }
}

fn within<T>(list: &[T], period: &Range<u64>, at: impl Fn(&T) -> u64) -> Range<usize> {
    let start = list.partition_point(|x| at(x) < period.start);
    start..list.partition_point(|x| at(x) < period.end).max(start)
}

/// Median, p95 and p99 between the two nearest samples, as in the live statistics.
fn percentiles(values: &mut [u64]) -> Option<[u64; 3]> {
    values.sort_unstable();
    let last = values.len().checked_sub(1)?;
    Some([50, 95, 99].map(|percent| {
        let rank = last * percent;
        let (low, high) = (values[rank / 100], values[rank.div_ceil(100)]);
        low + (high - low) * (rank % 100) as u64 / 100
    }))
}

fn rate(times: impl ExactSizeIterator<Item = u64> + DoubleEndedIterator) -> Option<f64> {
    let count = times.len();
    let mut times = times;
    let (first, last) = (times.next()?, times.next_back()?);
    (last > first).then(|| (count - 1) as f64 * SECOND as f64 / (last - first) as f64)
}

/// One point of the chart. A part without samples has none.
pub type Point = Option<[f32; 2]>;

impl Log {
    pub fn has_displayed(&self) -> bool {
        !self.shown.is_empty()
    }

    fn add(&mut self, kind: Timing, at: u64, ns: u64) {
        self.timings[kind as usize].push((at, ns));
    }

    /// Sorts everything and makes the times count from the start of the log.
    fn align(mut self) -> Option<Self> {
        let first = self
            .game
            .iter()
            .chain(self.outputs.iter().map(|(at, _)| at));
        let origin = *first.min()?;
        let from = |at: &mut u64| *at = at.saturating_sub(origin);
        self.game.iter_mut().for_each(from);
        self.lost.iter_mut().for_each(from);
        self.shown.iter_mut().for_each(|(at, _)| from(at));
        self.outputs.iter_mut().for_each(|(at, _)| from(at));
        self.reflex.iter_mut().for_each(|(at, _)| from(at));
        self.game.sort_unstable();
        self.lost.sort_unstable();
        self.shown.sort_unstable();
        self.outputs.sort_by_key(|&(at, _)| at);
        self.reflex.sort_by_key(|&(at, _)| at);
        for list in &mut self.timings {
            list.iter_mut().for_each(|(at, _)| from(at));
            list.sort_unstable();
        }
        let ends = [
            self.game.last().copied(),
            self.outputs.last().map(|&(at, _)| at),
            self.shown.last().map(|&(at, _)| at),
        ];
        self.length = ends.into_iter().flatten().max()?.saturating_add(1);
        Some(self)
    }

    fn timing(&self, kind: Timing, period: &Range<u64>) -> &[(u64, u64)] {
        let list = &self.timings[kind as usize];
        &list[within(list, period, |&(at, _)| at)]
    }

    pub fn has(&self, kind: Timing) -> bool {
        !self.timings[kind as usize].is_empty()
    }

    fn spread(&self, kind: Timing, period: &Range<u64>) -> Option<[u64; 3]> {
        let mut values: Vec<u64> = self
            .timing(kind, period)
            .iter()
            .map(|&(_, ns)| ns)
            .collect();
        percentiles(&mut values)
    }

    /// The live table's first line for a period.
    pub fn modes(&self, period: &Range<u64>) -> String {
        let mut names = [const { BTreeSet::new() }; 3];
        for (_, modes) in &self.outputs[within(&self.outputs, period, |&(at, _)| at)] {
            names[0].insert(modes.game);
            names[1 + usize::from(modes.generated)].insert(modes.output);
        }
        let [game, real, generated] = names.map(|set| {
            let list: Vec<_> = set
                .into_iter()
                .map(|mode| MODES.get(mode as usize).copied().unwrap_or("other"))
                .collect();
            if list.is_empty() {
                "none".to_owned()
            } else {
                list.join("+")
            }
        });
        let before = self.reflex.partition_point(|&(at, _)| at <= period.start);
        let states: BTreeSet<_> = self.reflex[before.saturating_sub(1)..]
            .iter()
            .take_while(|&&(at, _)| at < period.end)
            .map(|&(_, on)| if on { "on" } else { "off" })
            .collect();
        let states = states.into_iter().collect::<Vec<_>>().join("+");
        let reflex = if states.is_empty() { "none" } else { &states };
        format!("Game: {game} · Real: {real} · Generated: {generated} · Reflex: {reflex}")
    }

    fn period(&self, period: &Range<u64>) -> Period {
        let shown = &self.shown[within(&self.shown, period, |&(at, _)| at)];
        let game = &self.game[within(&self.game, period, |&at| at)];
        let outputs = &self.outputs[within(&self.outputs, period, |&(at, _)| at)];
        let lost = within(&self.lost, period, |&at| at).len() as u64;

        let spread = |kind| Some(self.spread(kind, period)?.map(|ns| (ns + 500) / 1000));
        Period {
            pacing: Some(live::Pacing {
                real_time: spread(Timing::RealTime),
                generated_time: spread(Timing::GeneratedTime),
                real_gap: spread(Timing::RealGapError),
                submitted: spread(Timing::SubmitSpacing),
                displayed: spread(Timing::DisplaySpacing),
            }),
            anti_lag: live::AntiLag {
                counts: Some(
                    [Timing::AntiLagSubmit, Timing::AntiLagScreen]
                        .map(|kind| self.timing(kind, period).len() as u64),
                ),
                submit: spread(Timing::AntiLagSubmit),
                screen: spread(Timing::AntiLagScreen),
            },
            host: live::Host {
                gap: spread(Timing::SubmitGap),
                delay: spread(Timing::SubmitDelay),
                display_counts: Some(
                    [
                        Timing::DisplaySpacing,
                        Timing::GapChange,
                        Timing::Application,
                    ]
                    .map(|kind| self.timing(kind, period).len() as u64),
                ),
            },
            submission: live::Submission {
                unreliable: outputs.iter().any(|(_, m)| m.unreliable),
                ..Default::default()
            },
            context: 0,
            game: rate(game.iter().copied()),
            shown: rate(shown.iter().map(|&(at, _)| at)),
            output: rate(outputs.iter().map(|&(at, _)| at)),
            lost: (shown.len() as u64 + lost > 0).then_some(lost),
            skipped: outputs
                .iter()
                .filter_map(|(_, m)| m.skipped)
                .reduce(u64::saturating_add),
            midpoint: None,
            gap: spread(Timing::GapChange),
            simulation: spread(Timing::Simulation),
            application: spread(Timing::Application),
            copy: spread(Timing::Copy),
            multi: None,
        }
    }

    /// The live table for two periods, followed by what only a log can tell.
    pub fn table(&self, periods: [Option<&Range<u64>>; 2]) -> Vec<Reading> {
        let mut rows = live::table(periods.map(|p| p.map(|p| self.period(p)).unwrap_or_default()));
        let mut add = |label: String, values: [Option<String>; 2], detail, first| {
            let [session, recent] = values.map(|value| value.unwrap_or_else(|| "—".to_owned()));
            rows.push(Reading {
                distribution: None,
                label,
                session,
                recent,
                detail,
                extra: Default::default(),
                emphasis: first,
                group: first,
            });
        };
        let ms = |ns: u64| {
            let decimals = if ns < 100_000_000 { 2 } else { 0 };
            format!("{:.decimals$} ms", ns as f64 / 1e6)
        };
        for (index, (name, kind, detail)) in [
            (
                "Game FPS",
                Timing::GameGap,
                "FPS of the slowest 1% of game frames, from the time between presents.",
            ),
            (
                "Displayed FPS",
                Timing::ShownGap,
                "FPS of the longest 1% of gaps between displayed frames, generated ones included.",
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let low = |p: Option<&Range<u64>>| {
                let slow = self.spread(kind, p?)?[2];
                (slow > 0).then(|| format!("{:.2}", SECOND as f64 / slow as f64))
            };
            add(
                format!("{name} — 1% low"),
                periods.map(low),
                detail,
                index == 0,
            );
        }
        for (name, kind, detail) in [
            (
                "Longest game frame",
                Timing::GameGap,
                "Longest time between two presents of the game.",
            ),
            (
                "Longest displayed gap",
                Timing::ShownGap,
                "Longest time without a new frame on screen.",
            ),
        ] {
            let longest = |p: Option<&Range<u64>>| {
                self.timing(kind, p?)
                    .iter()
                    .map(|&(_, ns)| ns)
                    .max()
                    .map(ms)
            };
            add(name.to_owned(), periods.map(longest), detail, false);
        }
        for (name, kind, detail) in [
            ("Generated latency", Timing::Generated, "Reflex simulation start of the newer real frame to the display time of the generated frame."),
            ("Reflex hold", Timing::Hold, "Reflex sleep call to the start of the simulation: how long the driver holds the game back so that frames do not queue."),
            ("Sent late", Timing::Late, "How long after its planned time an output was handed to the driver."),
        ] {
            if !self.has(kind) {
                continue;
            }
            let values = periods.map(|p| self.spread(kind, p?));
            add(format!("{name} — median"),values.map(|v| v.map(|v| ms(v[0]))),detail,false);
        }
        rows
    }

    /// Displayed and game FPS in `parts` equal parts of a period, as seconds and FPS.
    pub fn fps(&self, period: &Range<u64>, parts: usize) -> [Vec<Point>; 2] {
        let shown: Vec<u64> = self.shown[within(&self.shown, period, |&(at, _)| at)]
            .iter()
            .map(|&(at, _)| at)
            .collect();
        let shown = if self.shown.is_empty() {
            let range = within(&self.outputs, period, |&(at, _)| at);
            self.outputs[range].iter().map(|&(at, _)| at).collect()
        } else {
            shown
        };
        let game = &self.game[within(&self.game, period, |&at| at)];
        [&shown[..], game].map(|times| {
            split(period, parts)
                .map(|part| {
                    let range = within(times, &part, |&at| at);
                    // Up to the first frame of the next part, so that no gap is left out.
                    let end = (range.end + 1).min(times.len());
                    let fps = rate(times[range.start..end].iter().copied()).unwrap_or_default();
                    Some([
                        middle(&part),
                        if range.is_empty() { 0.0 } else { fps as f32 },
                    ])
                })
                .collect()
        })
    }

    /// Median and longest sample in `parts` equal parts of a period, as seconds and milliseconds.
    pub fn spreads(&self, kind: Timing, period: &Range<u64>, parts: usize) -> [Vec<Point>; 2] {
        let points = split(period, parts).map(|part| {
            let mut values: Vec<u64> = self.timing(kind, &part).iter().map(|&(_, ns)| ns).collect();
            let median = percentiles(&mut values)?[0];
            let point = |ns: u64| [middle(&part), (ns as f64 / 1e6) as f32];
            Some([point(median), point(*values.last()?)])
        });
        points
            .map(|both| (both.map(|b| b[0]), both.map(|b| b[1])))
            .collect::<(Vec<_>, Vec<_>)>()
            .into()
    }
}

fn split(period: &Range<u64>, parts: usize) -> impl Iterator<Item = Range<u64>> + '_ {
    let length = (period.end - period.start) as u128;
    let edge = move |part| period.start + (length * part as u128 / parts as u128) as u64;
    (0..parts).map(move |part| edge(part)..edge(part + 1))
}

fn middle(part: &Range<u64>) -> f32 {
    ((part.start + part.end) as f64 / 2.0 / SECOND as f64) as f32
}

/// Reads a log. `None` if the file has another format or no frames.
pub fn read(path: &Path, uid: u32) -> io::Result<Option<Log>> {
    let listed = std::fs::symlink_metadata(path)?;
    let (file, meta) = live::open_checked(path, uid, &listed)
        .ok_or_else(|| io::Error::other("Could not open the log as an owned regular file"))?;
    // A running game keeps writing. Read what was there at the start.
    let mut reader = BufReader::with_capacity(1 << 20, file.take(meta.len()));
    let mut raw = Raw::default();
    let mut line = Vec::new();
    let mut first = true;
    loop {
        line.clear();
        if reader
            .by_ref()
            .take(MAX_LINE as u64)
            .read_until(b'\n', &mut line)?
            == 0
        {
            break;
        }
        // The last line of a running game can be incomplete.
        if let Some(text) = line
            .strip_suffix(b"\n")
            .and_then(|l| std::str::from_utf8(l).ok())
        {
            if first && !text.starts_with(HEADER) {
                return Ok(None);
            }
            first = false;
            raw.line(text);
        }
    }
    Ok(raw.finish())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::fmt::Write;

    const MS: u64 = 1_000_000;

    /// 100 real frames, 10 ms apart, each after a generated one that is 200 µs late. The fifth
    /// second frame of the log is shown 2 ms late.
    pub(crate) fn text() -> String {
        let mut text = format!("{HEADER}version=1 pid=1 host_clock=CLOCK_MONOTONIC\n");
        let _ = writeln!(
            text,
            "{HEADER}event=reflex low_latency=1 boost=0 interval_us=0 monotonic_ns=1"
        );
        for n in 1..=100u64 {
            let start = SECOND + n * 10 * MS;
            let late = if n == 50 { 2 * MS } else { 0 };
            let _ = writeln!(text, "{HEADER}event=sleep monotonic_ns={}", start - 8 * MS);
            let _ = writeln!(
                text,
                "{HEADER}event=simulation reflex_id={} monotonic_ns={}",
                n + 7,
                start - 3 * MS
            );
            let _ = writeln!(
                text,
                "{HEADER}context=1 source={n} event=source reflex_id={}",
                n + 7
            );
            for (generated, ordinal, shown) in [
                (1, 2 * n - 1, start + 15 * MS + MS / 5),
                (0, 2 * n, start + 20 * MS + late),
            ] {
                let tag =
                    format!("{HEADER}context=1 source={n} ordinal={ordinal} generated={generated}");
                let _ = writeln!(text, "{tag} event=output arrival_ns={start} scheduled_ns={start} started_ns={} entered_ns={start} result=0 feedback=1 application_mode=0 output_mode=1", start + MS / 10);
                if n == 80 && generated == 1 {
                    let _ = writeln!(text, "{tag} event=discarded");
                } else if n != 90 {
                    let _ = writeln!(text, "{tag} event=presented presented_ns={shown} clock_id=1 refresh_ns=1 flags=8 sequence=0");
                }
            }
            let _ = writeln!(text, "{HEADER}context=1 ordinal={} event=copy-gpu begin_ticks=10 end_ticks=300010 period_ns=1", 2 * n);
        }
        let _ = writeln!(text, "{HEADER}writer ok=true dropped=3");
        text
    }

    pub(crate) fn log(text: &str) -> Log {
        let mut raw = Raw::default();
        for line in text.lines() {
            raw.line(line);
        }
        raw.finish().expect("frames")
    }

    fn value(log: &Log, period: Range<u64>, label: &str) -> String {
        let rows = log.table([Some(&period), Some(&period)]);
        let row = rows
            .iter()
            .flat_map(Reading::export_rows)
            .find(|(name, _, _)| name == label);
        row.unwrap_or_else(|| panic!("{label} is missing"))
            .2
            .to_owned()
    }

    #[test]
    fn schedule_errors_are_independent_of_real_gap_changes_and_even_spacing() {
        let mut text = String::new();
        // Both real gaps match the plan. The first generated frame was on
        // schedule but a millisecond away from the actual midpoint.
        for (i, g, sent, plan) in [
            (1, 0, 1, 1),
            (2, 1, 6, 6),
            (3, 0, 13, 13),
            (4, 1, 18, 19),
            (5, 2, 23, 22),
            (6, 0, 28, 28),
            (8, 0, 40, 41),
            (9, 0, 45, 0),
            (10, 0, 60, 62),
            (11, 0, 72, 73),
        ] {
            let _ = writeln!(text, "{HEADER}context=1 source={i} ordinal={i} generated={g} event=output scheduled_ns={} started_ns={} result=0 feedback=0",plan * MS,sent * MS);
        }
        let log = log(&text);
        let values = |kind| {
            log.timing(kind, &(0..log.length))
                .iter()
                .map(|&(_, v)| v)
                .collect::<Vec<_>>()
        };
        assert_eq!(values(Timing::RealTime), [0, 0, 0, MS, 2 * MS, MS]);
        assert_eq!(values(Timing::RealGapError), [0, 0, MS]);
        assert_eq!(values(Timing::GeneratedTime), [0, MS, MS]);
        assert_eq!(values(Timing::SubmitSpacing), [MS, 0, 0]);
        assert_eq!(values(Timing::SubmitGap)[0], 3 * MS);
        assert!(values(Timing::DisplaySpacing).is_empty());
    }

    #[test]
    fn a_log_measures_like_the_live_readings() {
        let log = log(&text());
        let whole = 0..log.length;
        for (label, expected) in [
            ("Game FPS", "100.00"),
            (
                "Shown on screen · Generated vs even spacing — median",
                "200 µs",
            ),
            (
                "Shown on screen · Generated vs even spacing — p99",
                "800 µs",
            ),
            (
                "Shown on screen · Real gap vs previous gap — median",
                "0.00 ms",
            ),
            (
                "Shown on screen · Real gap vs previous gap — p99",
                "2.12 ms",
            ),
            ("Simulation to screen — median", "23.0 ms"),
            ("GPU cost · Real GPU copy — median", "0.300 ms"),
            ("Lost frames", "1"),
            ("Generated latency — median", "18.20 ms"),
            ("Reflex hold — median", "5.00 ms"),
            ("Sent late — median", "0.10 ms"),
            ("Longest displayed gap", "10.00 ms"),
        ] {
            assert_eq!(value(&log, whole.clone(), label), expected, "{label}");
        }
        assert_eq!(log.dropped, 3);
        assert_eq!(
            log.modes(&whole),
            "Game: immediate · Real: mailbox · Generated: mailbox · Reflex: on"
        );
        // Two real frames enclose each generated one, except after the first, the discarded and
        // the two unanswered outputs.
        assert_eq!(
            log.timing(Timing::DisplaySpacing, &whole).len(),
            100 - 1 - 1 - 2
        );
    }

    #[test]
    fn a_clock_fault_does_not_invalidate_the_whole_log() {
        let mut text = String::new();
        for i in 1..=15 {
            let tag = format!("{HEADER}context=1 source={i} ordinal={i} generated=0");
            let sent = i * SECOND;
            let at = if i == 8 { sent - 1 } else { sent + MS };
            let _ = writeln!(
                text,
                "{HEADER}context=1 source={i} event=source entered_ns={} anti_lag_ns={}",
                sent - 2 * MS,
                sent - 9 * MS
            );
            let _ = writeln!(
                text,
                "{tag} event=output entered_ns={} started_ns={sent} feedback=1",
                sent - 2 * MS
            );
            let _ = writeln!(
                text,
                "{tag} event=presented clock_id=1 presented_ns={at} flags=6"
            );
        }
        let log = log(&text);
        let all = 0..log.length;
        let period = log.period(&all);
        assert_eq!(period.host.display_counts, Some([0, 2, 6]));
        assert_eq!(period.host.delay, Some([2000; 3]));
        assert_eq!(period.anti_lag.counts, Some([15, 6]));
        assert_eq!(period.anti_lag.submit, Some([9000; 3]));
        assert_eq!(period.anti_lag.screen, Some([10000; 3]));
        assert_eq!(log.timing(Timing::AntiLagSubmit, &all).len(), 15);
        assert_eq!(log.timing(Timing::AntiLagScreen, &all).len(), 6);
        assert_eq!(period.host.gap, Some([0; 3]));
        assert_eq!(log.timing(Timing::SubmitDelay, &all).len(), 15);
        assert_eq!(log.timing(Timing::SubmitGap, &all).len(), 13);
        assert_eq!(log.shown.len(), 15);
        assert!(log.lost.is_empty());
    }

    #[test]
    fn impossible_feedback_marks_only_that_mode_and_keeps_submission_times() {
        let mut text = String::new();
        for (i, (flags, sent, shown)) in [
            (15, 1, 3),
            (15, 6, 8),
            (15, 11, 13),
            (6, 16, 20),
            (6, 21, 20),
            (6, 26, 29),
            (6, 31, 35),
            (6, 36, 41),
        ]
        .into_iter()
        .enumerate()
        {
            let tag = format!(
                "{HEADER}context=1 source={} ordinal={} generated={}",
                i + 1,
                i + 1,
                i % 2
            );
            let _ = writeln!(
                text,
                "{tag} event=output entered_ns=1 started_ns={} feedback=1",
                sent * MS
            );
            let _ = writeln!(
                text,
                "{tag} event=presented clock_id=1 presented_ns={} flags={flags}",
                shown * MS
            );
        }
        let log = log(&text);
        let full = 0..log.length;
        assert_eq!(log.timing(Timing::DisplaySpacing, &full).len(), 1);
        assert_eq!(log.timing(Timing::SubmitSpacing, &full).len(), 3);
        assert_eq!(log.shown.len(), 8);
        assert!(log.lost.is_empty());
        let bad = log.period(&(15 * MS..log.length));
        assert!(bad.submission.unreliable);
        assert_eq!(bad.pacing.as_ref().unwrap().submitted, Some([0; 3]));
        assert_eq!(bad.host.gap, Some([0; 3]));
        assert_eq!(bad.host.display_counts, Some([0; 3]));
        assert_eq!(log.timing(Timing::SubmitDelay, &full).len(), 4);
        assert_eq!(bad.pacing.as_ref().unwrap().displayed, None);
        assert_eq!(bad.application, None);
        assert!(!log.period(&(0..14 * MS)).submission.unreliable);
        let bad_part = 15 * MS..log.length;
        let rows = log.table([Some(&full), Some(&bad_part)]);
        let timing = rows
            .iter()
            .find(|r| {
                r.label == "Generated vs even spacing"
                    && r.distribution
                        .as_ref()
                        .is_some_and(|d| d.section == "Shown on screen")
            })
            .unwrap();
        assert_ne!(timing.session, "—");
        assert_eq!(timing.recent, "—");
        assert!(timing
            .extra
            .iter()
            .all(|text| text.contains("Invalid display times excluded")));
    }

    #[test]
    fn partial_groups_are_neither_midpoints_nor_thirds() {
        let mut text = String::new();
        for (i, (source, generated, at, skipped)) in [
            (1, 0, 1, 0),
            (2, 1, 5, 0),
            (2, 0, 17, 2),
            (3, 1, 21, 0),
            (3, 2, 25, 0),
            (3, 0, 33, 1),
            (4, 1, 41, 0),
            (4, 0, 49, 0),
        ]
        .into_iter()
        .enumerate()
        {
            let tag = format!(
                "{HEADER}context=1 source={source} ordinal={} generated={generated}",
                i + 1
            );
            let _ = writeln!(
                text,
                "{tag} event=output entered_ns={source} started_ns={} feedback=1 skipped={skipped}",
                at * MS
            );
            let _ = writeln!(
                text,
                "{tag} event=presented clock_id=1 presented_ns={}",
                at * MS
            );
        }
        let log = log(&text);
        let full = 0..log.length;
        assert_eq!(log.timing(Timing::DisplaySpacing, &full).len(), 1);
        assert_eq!(log.timing(Timing::SubmitSpacing, &full).len(), 1);
        assert_eq!(log.spread(Timing::SubmitSpacing, &full), Some([0; 3]));
        assert_eq!(log.spread(Timing::DisplaySpacing, &full), Some([0; 3]));
        assert_eq!(log.timing(Timing::GapChange, &full).len(), 2);
        assert_eq!(log.period(&full).skipped, Some(3));
    }

    #[test]
    fn unsupported_screen_clock_does_not_change_the_chart_or_count_as_lost() {
        let text = format!("{HEADER}context=1 source=1 ordinal=1 event=output entered_ns=20 started_ns=30 feedback=1\n{HEADER}context=1 ordinal=1 event=presented clock_id=0 presented_ns=1790000001000000000");
        let log = log(&text);
        assert_eq!(log.length, 11);
        assert_eq!(log.game, [0]);
        assert!(log.shown.is_empty() && log.lost.is_empty());
        assert_eq!(log.outputs.len(), 1);
    }

    #[test]
    fn simultaneous_swapchains_do_not_double_fps_and_recreations_survive() {
        let mut text = String::new();
        for (context, offset, count) in [(1, MS, 59), (2, 0, 60), (3, SECOND, 60)] {
            for n in 1..=count {
                let at = offset + n * SECOND / 60;
                let _ = writeln!(text, "{HEADER}context={context} source={n} ordinal={n} event=output entered_ns={at} started_ns={at} feedback=1");
                let _ = writeln!(text, "{HEADER}context={context} ordinal={n} event=presented clock_id=1 presented_ns={at}");
            }
        }
        let log = log(&text);
        assert_eq!(log.game.len(), 120);
        assert_eq!(log.outputs.len(), 120);
        assert_eq!(log.shown.len(), 120);
        assert_eq!(value(&log, 0..log.length, "Game FPS"), "60.00");
    }

    #[test]
    fn one_simulation_marker_belongs_to_one_source_on_one_swapchain() {
        let mut text = format!("{HEADER}event=simulation chain=11 reflex_id=7 monotonic_ns=100\n");
        for (context, chain, source, at) in [(1, 22, 1, 200), (2, 11, 1, 300), (2, 11, 2, 400)] {
            let tag = format!("{HEADER}context={context} source={source}");
            let _ = writeln!(
                text,
                "{tag} event=source chain={chain} reflex_id=7 entered_ns={at}"
            );
            let _ = writeln!(
                text,
                "{tag} ordinal={source} event=output entered_ns={at} started_ns={at} feedback=1"
            );
            let _ = writeln!(
                text,
                "{tag} ordinal={source} event=presented clock_id=1 presented_ns={}",
                at + 50
            );
        }
        let _ = writeln!(
            text,
            "{HEADER}context=2 source=3 event=source chain=11 reflex_id=0 entered_ns=500"
        );
        let log = log(&text);
        assert_eq!(log.game.len(), 4);
        assert_eq!(
            log.timing(Timing::Simulation, &(0..log.length)),
            &[(150, 250)]
        );
    }

    #[test]
    fn a_period_contains_only_its_own_frames() {
        let log = log(&text());
        let late = value(
            &log,
            400 * MS..600 * MS,
            "Shown on screen · Real gap vs previous gap — p99",
        );
        assert_ne!(late, "0.00 ms");
        let calm = 100 * MS..300 * MS;
        assert_eq!(
            value(
                &log,
                calm.clone(),
                "Shown on screen · Real gap vs previous gap — p99"
            ),
            "0.00 ms"
        );
        assert_eq!(value(&log, calm.clone(), "Lost frames"), "0");
        assert_eq!(value(&log, calm.clone(), "Game FPS"), "100.00");
        assert_eq!(log.timing(Timing::Hold, &calm).len(), 20);
        let empty = log.length - 1..log.length;
        assert_eq!(value(&log, empty, "Game FPS"), "—");
        for line in log.fps(&calm, 4) {
            assert_eq!(line.len(), 4);
        }
        let [_, game] = log.fps(&calm, 4);
        assert!(game
            .iter()
            .flatten()
            .all(|point| (point[1] - 100.0).abs() < 0.01));
    }

    #[test]
    fn a_cut_log_and_foreign_lines_are_accepted() {
        let text = text();
        let cut: String = text.chars().take(text.len() / 2).collect();
        let mut raw = Raw::default();
        for line in cut
            .lines()
            .chain(["", "framegen-vulkan: Rust pacing", "x=1 event=output"])
        {
            raw.line(line);
        }
        assert!(raw.finish().is_some());
        assert!(Raw::default().finish().is_none());
    }
}
