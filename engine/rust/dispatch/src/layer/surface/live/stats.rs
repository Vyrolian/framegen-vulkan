// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! Session and trailing five-second statistics. Only the snapshot writer touches these.
use super::{Tag, HISTORY, ROLLING, SECOND};
use std::{collections::VecDeque, fmt::Write as _};

const MID: usize = 0;
const GAP: usize = 1;
const SIM: usize = 2;
const APP: usize = 3;
const COPY: usize = 4;
const MULTI: usize = 5;
const SUBMIT_MID: usize = 6;
const SUBMIT_MULTI: usize = 7;
const SUBMIT_GAP: usize = 8;
const SUBMIT_DELAY: usize = 9;
const ANTI_LAG_SUBMIT: usize = 10;
const ANTI_LAG_SCREEN: usize = 11;
const REAL_TIME: usize = 12;
const GENERATED_TIME: usize = 13;
const REAL_GAP_ERROR: usize = 14;
const SERIES: [&str; 15] = [
    "midpoint",
    "gap",
    "simulation",
    "application",
    "copy",
    "multi",
    "midpoint",
    "multi",
    "gap",
    "delay",
    "submit",
    "screen",
    "real_time",
    "generated_time",
    "real_gap",
];

/// One microsecond resolution through 1024 µs. Double the bucket width every
/// 512 buckets thereafter. Even an arbitrarily long session takes bounded space.
#[derive(Default)]
struct Histogram {
    bins: Vec<u64>,
    count: u64,
}

impl Histogram {
    fn bin(ns: u64) -> usize {
        let us = ns.saturating_add(500) / 1000;
        let shift = us.max(1).ilog2().saturating_sub(9);
        let rounded = (us + ((1 << shift) / 2)) >> shift;
        rounded as usize + 512 * shift as usize
    }

    fn add(&mut self, ns: u64) {
        let bin = Self::bin(ns);
        if bin >= self.bins.len() {
            self.bins.resize(bin + 1, 0);
        }
        self.bins[bin] += 1;
        self.count += 1;
    }

    fn remove(&mut self, ns: u64) {
        self.bins[Self::bin(ns)] -= 1;
        self.count -= 1;
    }

    fn percentiles(&self) -> Option<[u64; 3]> {
        // Linear interpolation between the observations on either side of the rank.
        self.combined(&Self::default())
    }

    /// Pool the observations, not the two sets of percentiles. The original
    /// histograms remain separate for older readers and feedback rollback.
    fn combined(&self, other: &Self) -> Option<[u64; 3]> {
        let n = (self.count + other.count).checked_sub(1)?;
        let value = |mut rank: u64| {
            // In a short window the lower rank of p95 can precede the
            // upper rank of the median. Look each rank up independently.
            for index in 0..self.bins.len().max(other.bins.len()) {
                let count = self.bins.get(index).copied().unwrap_or(0)
                    + other.bins.get(index).copied().unwrap_or(0);
                if rank < count {
                    let shift = (index / 512).saturating_sub(1);
                    return ((index - 512 * shift) as u64) << shift;
                }
                rank -= count;
            }
            unreachable!("rank below sample count")
        };
        Some([50, 95, 99].map(|p| {
            let at = n * p;
            let lo = value(at / 100);
            let hi = value(at.div_ceil(100));
            lo + ((hi - lo) * (at % 100) + 50) / 100
        }))
    }
}

#[derive(Default)]
struct Rate {
    count: u64,
    first: u64,
    last: u64,
}

impl Rate {
    fn add(&mut self, at: u64) {
        if at != 0 {
            self.first = if self.count == 0 {
                at
            } else {
                at.min(self.first)
            };
            self.last = self.last.max(at);
            self.count += 1;
        }
    }

    fn fps(&self) -> Option<f64> {
        (self.last > self.first)
            .then(|| (self.count - 1) as f64 * SECOND as f64 / (self.last - self.first) as f64)
    }
}

#[derive(Clone, Copy)]
enum Sample {
    Cleared,
    Unreliable,
    Game(u64),
    Output(u64),
    Shown(u64, u32),
    Lost,
    Skipped(usize),
    Timing(usize, u64),
}

#[derive(Default)]
struct Period {
    unreliable: bool,
    game: Rate,
    outputs: Rate,
    shown: Rate,
    lost: u64,
    skipped: u64,
    scanout: u64,
    vsync: u64,
    timings: [Histogram; SERIES.len()],
}

impl Period {
    fn add(&mut self, sample: Sample) {
        match sample {
            Sample::Cleared => {}
            Sample::Unreliable => self.unreliable = true,
            Sample::Game(at) => self.game.add(at),
            Sample::Output(at) => self.outputs.add(at),
            Sample::Shown(at, flags) => {
                self.shown.add(at);
                self.scanout += u64::from(flags & 8 != 0);
                self.vsync += u64::from(flags & 1 != 0);
            }
            Sample::Lost => self.lost += 1,
            Sample::Skipped(n) => self.skipped += n as u64,
            Sample::Timing(metric, ns) => self.timings[metric].add(ns),
        }
    }

    fn write(&self, out: &mut String, context: u64, period: &str) {
        let _ = write!(out, "fgvk-live-stats version=1 context={context} {period}");
        for (name, rate) in [
            ("game", &self.game),
            ("shown", &self.shown),
            ("output", &self.outputs),
        ] {
            let _ = match rate.fps() {
                Some(fps) => write!(out, " {name}={fps:.2}"),
                None => write!(out, " {name}=-"),
            };
        }
        let count = self.shown.count;
        if count + self.lost > 0 {
            let _ = write!(out, " lost={}", self.lost);
        } else {
            out.push_str(" lost=-");
        }
        let _ = write!(out, " skipped={}", self.skipped);
        for (key, n) in [("scanout", self.scanout), ("vsync", self.vsync)] {
            if count > 0 {
                let _ = write!(out, " {key}={:.1}", 100. * n as f64 / count as f64);
            } else {
                let _ = write!(out, " {key}=-");
            }
        }
        self.series(out, 0..SUBMIT_MID);
    }

    fn write_submission(&self, out: &mut String, context: u64, period: &str) {
        let _ = write!(
            out,
            "fgvk-live-submit version=1 context={context} {period} unreliable={}",
            u8::from(self.unreliable)
        );
        self.series(out, SUBMIT_MID..SUBMIT_GAP);
        let _ = write!(out, "fgvk-live-host version=1 context={context} {period} mid={} multi={} gap_count={} latency={}",
            self.timings[MID].count, self.timings[MULTI].count, self.timings[GAP].count, self.timings[APP].count);
        self.series(out, SUBMIT_GAP..ANTI_LAG_SUBMIT);
        let _ = write!(
            out,
            "fgvk-live-antilag version=2 context={context} {period} submit_count={} screen_count={}",
            self.timings[ANTI_LAG_SUBMIT].count, self.timings[ANTI_LAG_SCREEN].count
        );
        self.series(out, ANTI_LAG_SUBMIT..REAL_TIME);
        let _ = write!(out, "fgvk-live-pacing version=2 context={context} {period}");
        for (key, a, b) in [
            ("submitted", SUBMIT_MID, SUBMIT_MULTI),
            ("displayed", MID, MULTI),
        ] {
            Self::triple(out, key, self.timings[a].combined(&self.timings[b]));
        }
        self.series(out, REAL_TIME..SERIES.len());
    }

    fn series(&self, out: &mut String, range: std::ops::Range<usize>) {
        for index in range {
            Self::triple(out, SERIES[index], self.timings[index].percentiles());
        }
        out.push('\n');
    }

    fn triple(out: &mut String, key: &str, values: Option<[u64; 3]>) {
        let _ = match values {
            Some([a, b, c]) => write!(out, " {key}={a},{b},{c}"),
            None => write!(out, " {key}=-"),
        };
    }
}

struct Pending {
    id: u64,
    tag: Tag,
    entered: u64,
    flags: u32,
    early: bool,
    latency: [Option<u64>; 3],
    // A discarded output has no on-screen time.
    result: Option<Option<u64>>,
}

#[derive(Default)]
struct Sequence {
    real: Option<u64>,
    gap: Option<u64>,
    ordinal: Option<u64>,
    generated: Vec<u64>,
    broken: bool,
}

impl Sequence {
    fn next(&mut self, tag: Tag, shown: Option<u64>, incomplete: bool, samples: &mut Vec<Sample>) {
        if self
            .ordinal
            .is_some_and(|last| last.checked_add(1) != Some(tag.ordinal))
        {
            // A missing event might have been a real frame.
            *self = Self::default();
        }
        self.ordinal = Some(tag.ordinal);
        // A surviving first quarter of a batch is never a midpoint. Still
        // use the displayed real frame for gaps and the next interval.
        self.broken |= incomplete || tag.skipped != 0;
        let Some(at) = shown else {
            // A confirmed discard breaks a midpoint. The next displayed real
            // still follows the last displayed real, even across a loss.
            self.generated.clear();
            self.broken = true;
            return;
        };
        if tag.generated != 0 {
            if self.generated.len() < HISTORY {
                self.generated.push(at);
            } else {
                self.broken = true;
            }
            return;
        }
        if let Some(left) = self.real {
            if let Some(gap) = at.checked_sub(left).filter(|v| *v != 0) {
                if let Some(previous) = self.gap {
                    samples.push(Sample::Timing(GAP, gap.abs_diff(previous)));
                }
                self.gap = Some(gap);
                let mut previous = left;
                let valid = !self.broken
                    && self.generated.iter().all(|&t| {
                        let ok = t > previous && t < at;
                        previous = t;
                        ok
                    });
                if valid {
                    let steps = self.generated.len() + 1;
                    let metric = if steps == 2 { MID } else { MULTI };
                    for (i, &t) in self.generated.iter().enumerate() {
                        let offset = (gap as u128 * (i + 1) as u128 / steps as u128) as u64;
                        samples.push(Sample::Timing(metric, (t - left).abs_diff(offset)));
                    }
                }
            } else {
                self.gap = None;
            }
        }
        self.real = Some(at);
        self.broken = false;
        self.generated.clear();
    }
}

#[derive(Default)]
pub(super) struct Stats {
    session: Period,
    recent: VecDeque<(u64, Sample)>,
    pending: VecDeque<Pending>,
    /// Late callbacks still count as shown or lost, without reopening gaps.
    expired: VecDeque<u64>,
    incomplete: VecDeque<u64>,
    sequence: Sequence,
    submitted: Sequence,
    real_slot: Option<u64>,
    last_shown: Option<u64>,
    display_flags: Option<u32>,
    run_samples: usize,
    last_bad: Option<u64>,
    last_output: u64,
    copies: VecDeque<u64>,
    early_copies: VecDeque<(u64, u64)>,
    ready: Vec<Sample>,
}

impl Stats {
    fn expire(&mut self, now: u64) {
        while self
            .recent
            .front()
            .is_some_and(|&(at, _)| now.saturating_sub(at) >= 5 * SECOND)
        {
            self.recent.pop_front();
        }
    }

    fn add(&mut self, now: u64, sample: Sample) {
        self.session.add(sample);
        self.expire(now);
        if self.recent.len() == ROLLING {
            self.recent.pop_front();
        }
        self.recent.push_back((now, sample));
        self.run_samples = (self.run_samples + 1).min(ROLLING);
    }

    /// End the Anti-Lag readings without losing unrelated session statistics.
    pub(super) fn clear_anti_lag(&mut self) {
        self.session.timings[ANTI_LAG_SUBMIT] = Histogram::default();
        self.session.timings[ANTI_LAG_SCREEN] = Histogram::default();
        // Keep positions intact for the display timestamp rollback window.
        for (_, sample) in &mut self.recent {
            if matches!(sample, Sample::Timing(ANTI_LAG_SUBMIT | ANTI_LAG_SCREEN, _)) {
                *sample = Sample::Cleared;
            }
        }
        // A reply already buffered behind an earlier missing callback can
        // otherwise bring back a pre-switch measurement.
        for pending in &mut self.pending {
            pending.latency[2] = None;
        }
    }

    pub(super) fn game(&mut self, now: u64, entered: u64) {
        self.add(now, Sample::Game(if entered == 0 { now } else { entered }));
    }

    pub(super) fn output(
        &mut self,
        now: u64,
        tag: Tag,
        started: u64,
        scheduled: u64,
        [entered, anti_lag]: [u64; 2],
    ) {
        let ordinal = tag.ordinal;
        if ordinal != 0 && ordinal <= self.last_output {
            return;
        }
        if started == 0 {
            self.submitted = Sequence::default();
            return;
        }
        self.add(now, Sample::Output(started));
        if ordinal == 0 {
            return;
        }
        // The worker presents in ordinal order. Retire early queries even
        // for generated outputs and for records lost from the writer queue.
        if self.last_output.checked_add(1) != Some(ordinal) {
            self.real_slot = None;
        }
        self.last_output = ordinal;
        if scheduled != 0 {
            let kind = if tag.generated == 0 {
                REAL_TIME
            } else {
                GENERATED_TIME
            };
            self.add(now, Sample::Timing(kind, started.abs_diff(scheduled)));
        }
        if tag.generated == 0 {
            if let Some((last, slot)) = self.submitted.real.zip(self.real_slot) {
                if started > last && scheduled > slot {
                    self.add(
                        now,
                        Sample::Timing(REAL_GAP_ERROR, (started - last).abs_diff(scheduled - slot)),
                    );
                }
            }
            self.real_slot = (scheduled != 0).then_some(scheduled);
        }
        // Measure the host calls independently, even without feedback.
        // The real output carries the skip count for an incomplete group.
        self.submitted
            .next(tag, Some(started), false, &mut self.ready);
        while let Some(sample) = self.ready.pop() {
            match sample {
                Sample::Timing(MID, ns) => self.add(now, Sample::Timing(SUBMIT_MID, ns)),
                Sample::Timing(MULTI, ns) => self.add(now, Sample::Timing(SUBMIT_MULTI, ns)),
                Sample::Timing(GAP, ns) => self.add(now, Sample::Timing(SUBMIT_GAP, ns)),
                _ => {}
            }
        }
        let mut measured = None;
        self.early_copies.retain(|&(n, ns)| {
            if n == ordinal {
                measured = Some(ns);
            }
            n > ordinal
        });
        if tag.generated != 0 {
            return;
        }
        if entered != 0 && entered <= started {
            self.add(now, Sample::Timing(SUBMIT_DELAY, started - entered));
            if anti_lag != 0 && anti_lag <= entered {
                self.add(now, Sample::Timing(ANTI_LAG_SUBMIT, started - anti_lag));
            }
        }
        if let Some(ns) = measured {
            self.add(now, Sample::Timing(COPY, ns));
        } else {
            // A worker copy can stay outstanding through many placements.
            if self.copies.len() == HISTORY {
                self.copies.pop_front();
            }
            self.copies.push_back(ordinal);
        }
    }

    pub(super) fn copy(&mut self, now: u64, ordinal: u64, ticks: [u64; 2], period: f32) {
        let Some(delta) = ticks[1].checked_sub(ticks[0]) else {
            return;
        };
        if ordinal == 0 || !period.is_finite() || period <= 0.0 {
            return;
        }
        let ns = (delta as f64 * f64::from(period)).round() as u64;
        if ordinal > self.last_output {
            // A placed copy reports at handoff, before the corresponding
            // output tells us whether this ordinal is a real frame.
            if self.early_copies.iter().any(|&(n, _)| n == ordinal) {
                return;
            }
            if self.early_copies.len() == HISTORY {
                self.early_copies.pop_front();
            }
            self.early_copies.push_back((ordinal, ns));
        } else if let Some(i) = self.copies.iter().position(|&n| n == ordinal) {
            self.copies.remove(i);
            self.add(now, Sample::Timing(COPY, ns));
        }
    }

    pub(super) fn skipped(&mut self, now: u64, source: u64, count: usize) {
        // Feedback for earlier sources may still be pending. Apply the skip
        // only as the ordered reader reaches this source.
        if count == 0 {
            return;
        }
        if self.incomplete.len() == HISTORY {
            self.incomplete.pop_front();
        }
        self.incomplete.push_back(source);
        self.add(now, Sample::Skipped(count));
    }

    pub(super) fn request(&mut self, now: u64, tag: Tag, id: u64) {
        if self.pending.len() == HISTORY {
            if let Some(p) = self.pending.pop_front().filter(|p| p.result.is_none()) {
                self.remember_expired(p.id);
            }
            self.sequence = Sequence::default();
        }
        self.pending.push_back(Pending {
            id,
            tag,
            entered: now,
            flags: 0,
            early: false,
            latency: [None; 3],
            result: None,
        });
    }

    fn remember_expired(&mut self, id: u64) {
        if self.expired.len() == HISTORY {
            self.expired.pop_front();
        }
        self.expired.push_back(id);
    }

    // Exclude the suspect part of the current window without losing earlier
    // periods. Only the snapshot writer touches the histogram and ring.
    fn usable(&mut self, now: u64, p: &Pending, at: u64) -> bool {
        let flags = p.flags & (1 | 8);
        if self
            .display_flags
            .replace(flags)
            .is_some_and(|last| last != flags)
        {
            self.last_shown = None;
            self.last_bad = None;
            self.run_samples = 0;
        }
        let backwards = self.last_shown.replace(at).is_some_and(|last| at <= last);
        if self
            .last_bad
            .is_some_and(|bad| now.saturating_sub(bad) >= 5 * SECOND)
        {
            self.last_bad = None;
        }
        if p.early || backwards {
            if self.last_bad.replace(now).is_none() {
                self.expire(now);
                for (_, sample) in self.recent.iter_mut().rev().take(self.run_samples) {
                    if let Sample::Timing(
                        metric @ (MID | MULTI | GAP | SIM | APP | ANTI_LAG_SCREEN),
                        ns,
                    ) = *sample
                    {
                        self.session.timings[metric].remove(ns);
                        *sample = Sample::Unreliable;
                    }
                }
                self.sequence = Sequence::default();
            }
            self.add(now, Sample::Unreliable);
        }
        self.last_bad.is_none()
    }

    pub(super) fn feedback(&mut self, now: u64, id: u64, shown: Option<(u64, u32)>) {
        self.answer(now, id, shown, 0, [None; 3]);
    }

    pub(super) fn answer(
        &mut self,
        now: u64,
        id: u64,
        shown: Option<(u64, u32)>,
        clock: u64,
        latency: [Option<u64>; 3],
    ) {
        if let Some(p) = self
            .pending
            .iter_mut()
            .find(|p| p.id == id && p.result.is_none())
        {
            if let Some((at, flags)) = shown {
                p.flags = flags;
                p.early = at < clock;
                p.latency = latency;
            }
            p.result = Some(shown.map(|(at, _)| at));
        } else if let Some(index) = self.expired.iter().position(|&old| old == id) {
            self.expired.remove(index);
        } else {
            return;
        }
        self.add(
            now,
            match shown {
                Some((at, flags)) => Sample::Shown(at, flags),
                None => Sample::Lost,
            },
        );
        self.finish(now);
    }

    fn finish(&mut self, now: u64) {
        // Callbacks can arrive out of order. Never invent a gap across a
        // missing reading, or count a missing callback as a discarded frame.
        while let Some(p) = self.pending.front() {
            if p.result.is_none() && now.saturating_sub(p.entered) < SECOND {
                break;
            }
            let p = self.pending.pop_front().unwrap();
            if let Some(shown) = p.result {
                // Compare in request order, never in callback arrival order.
                if let Some(at) = shown {
                    if !self.usable(now, &p, at) {
                        continue;
                    }
                    for (metric, value) in [SIM, APP, ANTI_LAG_SCREEN].into_iter().zip(p.latency) {
                        if let Some(ns) = value {
                            self.add(now, Sample::Timing(metric, ns));
                        }
                    }
                }
                while self.incomplete.front().is_some_and(|&n| n < p.tag.source) {
                    self.incomplete.pop_front();
                }
                let incomplete = self.incomplete.front() == Some(&p.tag.source);
                self.sequence
                    .next(p.tag, shown, incomplete, &mut self.ready);
                while let Some(sample) = self.ready.pop() {
                    self.add(now, sample);
                }
            } else {
                self.remember_expired(p.id);
                self.sequence = Sequence::default();
            }
        }
    }

    pub(super) fn write(&mut self, out: &mut String, now: u64, context: u64) {
        self.finish(now);
        self.expire(now);
        self.session.write(out, context, "session");
        let mut recent = Period::default();
        for &(_, sample) in &self.recent {
            recent.add(sample);
        }
        recent.write(out, context, "recent");
        self.session.write_submission(out, context, "session");
        recent.write_submission(out, context, "recent");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const MS: u64 = 1_000_000;

    fn tag(ordinal: u64, generated: usize) -> Tag {
        Tag {
            context: 11,
            source: ordinal,
            ordinal,
            generated,
            skipped: 0,
        }
    }

    fn emit(s: &mut Stats, i: u64, g: usize, t: Option<u64>) {
        s.request(MS, tag(i, g), i);
        s.feedback(MS, i, t.map(|n| (n, 8)));
    }

    #[test]
    fn a_changing_plan_is_distinct_from_missed_slots_and_spacing() {
        let mut s = Stats::default();
        // Every real call is 60 µs late but both gaps match the plan. One
        // generated image is early, the next pair is late.
        for (i, g, sent, planned) in [
            (1, 0, 1000, 940),
            (2, 1, 6990, 7000),
            (3, 0, 13000, 12940),
            (4, 1, 18020, 18000),
            (5, 2, 23030, 23000),
            (6, 0, 28000, 27940),
        ] {
            s.output(sent * 1000, tag(i, g), sent * 1000, planned * 1000, [0, 0]);
            emit(&mut s, i, g, Some(sent * 1000));
        }
        let mut out = String::new();
        s.write(&mut out, 30 * MS, 11);
        assert!(out.contains("fgvk-live-pacing version=2 context=11 recent submitted=20,29,30 displayed=20,29,30 real_time=60,60,60 generated_time=20,29,30 real_gap=0,0,0"));
        assert_eq!(s.session.timings[SUBMIT_GAP].percentiles(), Some([3000; 3]));
        // A missing event or an unscheduled real breaks the comparison.
        s.output(40 * MS, tag(8, 0), 40 * MS, 39 * MS, [0, 0]);
        s.output(50 * MS, tag(9, 0), 50 * MS, 0, [0, 0]);
        s.output(60 * MS, tag(10, 0), 60 * MS, 60 * MS, [0, 0]);
        assert_eq!(s.session.timings[REAL_GAP_ERROR].count, 2);
        assert_eq!(s.session.timings[REAL_TIME].count, 5);
        s.output(70 * MS, tag(11, 0), 70 * MS, 69 * MS, [0, 0]);
        assert_eq!(
            s.session.timings[REAL_GAP_ERROR].percentiles(),
            Some([0, 900, 980])
        );
    }

    #[test]
    fn anti_lag_estimates_only_use_real_outputs_and_survive_bad_feedback_only_on_host() {
        let mut s = Stats::default();
        for (i, g) in [(1, 1), (2, 0), (3, 0)] {
            let at = (i + 3) * MS;
            s.output(
                at,
                tag(i, g),
                at,
                0,
                [at - 2 * MS, if i == 3 { at - MS } else { at - 3 * MS }],
            );
        }
        assert_eq!(s.session.timings[ANTI_LAG_SUBMIT].count, 1);
        s.request(7 * MS, tag(2, 0), 2);
        s.answer(
            8 * MS,
            2,
            Some((8 * MS, 6)),
            7 * MS,
            [None, Some(5 * MS), Some(6 * MS)],
        );
        let mut out = String::new();
        s.write(&mut out, 8 * MS, 11);
        assert!(out.contains("fgvk-live-antilag version=2 context=11 recent submit_count=1 screen_count=1 submit=3000,3000,3000 screen=6000,6000,6000"));
        s.request(9 * MS, tag(3, 0), 3);
        s.answer(10 * MS, 3, Some((8 * MS, 6)), 9 * MS, [None; 3]);
        assert_eq!(s.session.timings[ANTI_LAG_SCREEN].count, 0);
        assert_eq!(s.session.timings[ANTI_LAG_SUBMIT].count, 1);
    }

    #[test]
    fn quantiles_interpolate_and_remain_bounded() {
        let mut h = Histogram::default();
        assert_eq!(h.percentiles(), None);
        for n in 0..=100 {
            h.add(n * 1000);
        }
        assert_eq!(h.percentiles(), Some([50, 95, 99]));
        for ns in [
            0,
            1,
            1000,
            1_023_000,
            1_024_000,
            1_025_000,
            2_047_999,
            29_600_000,
            999_999_999,
            u64::MAX,
        ] {
            let mut h = Histogram::default();
            h.add(ns);
            let us = h.percentiles().unwrap()[0];
            assert!(us.abs_diff(ns / 1000) <= 1 + ns / 1_000_000);
            assert!(h.bins.len() <= 26_000);
        }
    }

    #[test]
    fn real_copies_join_by_ordinal_and_never_use_generated_ticks() {
        let mut s = Stats::default();
        for n in 1..=4 {
            s.output(MS, tag(n, (n % 2) as usize), MS, 0, [0, 0]);
        }
        s.copy(MS, 1, [0, 45_000_000], 1.);
        s.copy(MS, 2, [10, 100_010], 2.);
        s.copy(MS, 2, [0, 900_000], 1.);
        s.copy(MS, 4, [20, 10], 1.);
        assert_eq!(s.session.timings[COPY].count, 1);
        assert_eq!(s.session.timings[COPY].percentiles(), Some([200; 3]));
    }

    #[test]
    fn placed_copies_do_not_displace_a_worker_query_or_count_twice() {
        let mut s = Stats::default();
        s.output(MS, tag(1, 0), MS, 0, [0, 0]);
        s.copy(MS, 2, [0, MS], 1.);
        s.copy(MS, 3, [0, 100_000], 2.);
        s.copy(MS, 3, [0, MS], 1.);
        s.output(MS, tag(2, 1), MS, 0, [0, 0]);
        s.output(MS, tag(3, 0), MS, 0, [0, 0]);
        s.copy(MS, 2, [0, MS], 1.);
        s.copy(MS, 3, [0, MS], 1.);
        s.output(MS, tag(3, 0), MS, 0, [0, 0]);
        assert_eq!(s.session.timings[COPY].count, 1);
        assert_eq!(s.session.timings[COPY].percentiles(), Some([200; 3]));
        for n in 4..4 + HISTORY as u64 {
            s.copy(MS, n, [0, 91_000], 1.);
            s.output(MS, tag(n, 0), MS, 0, [0, 0]);
        }
        assert!(s.early_copies.is_empty());
        s.copy(MS, 1, [0, 500_000], 1.);
        s.copy(MS, 1, [0, MS], 1.);
        assert!(s.copies.is_empty());
        assert_eq!(s.session.timings[COPY].count, HISTORY as u64 + 2);
    }

    #[test]
    fn missing_copy_records_are_bounded_and_stale_results_are_ignored() {
        let mut s = Stats::default();
        let n = HISTORY as u64 + 1;
        for ordinal in 1..=n {
            s.copy(MS, ordinal, [0, MS], 1.);
        }
        assert_eq!(s.early_copies.len(), HISTORY);
        for ordinal in n + 1..=2 * n {
            s.output(MS, tag(ordinal, 0), MS, 0, [0, 0]);
        }
        assert!(s.early_copies.is_empty());
        assert_eq!(s.copies.len(), HISTORY);
        s.copy(MS, n + 1, [0, MS], 1.);
        assert_eq!(s.session.timings[COPY].count, 0);
    }

    #[test]
    fn skips_break_only_the_incomplete_group_in_feedback_order() {
        let mut s = Stats::default();
        // A complete pair, two partial 4x batches, a complete 4x batch,
        // then a Target FPS interval spanning two sources.
        let outputs = [
            (1, 0, 1),
            (2, 1, 9),
            (2, 0, 17),
            (3, 1, 21),
            (3, 0, 33),
            (4, 1, 37),
            (4, 2, 41),
            (4, 0, 49),
            (5, 1, 53),
            (5, 2, 57),
            (5, 3, 61),
            (5, 0, 65),
            (6, 1, 73),
            (7, 0, 81),
        ];
        for (i, (source, generated, at)) in outputs.into_iter().enumerate() {
            let id = i as u64 + 1;
            if source == 3 && generated == 0 {
                s.skipped(MS, source, 2);
            }
            s.request(
                MS,
                Tag {
                    source,
                    ..tag(id, generated)
                },
                id,
            );
            if source == 4 && generated == 0 {
                s.skipped(MS, source, 1);
            }
            if id != 2 {
                s.feedback(MS, id, Some((at * MS, 8)));
            }
        }
        s.feedback(MS, 2, Some((9 * MS, 8)));
        assert_eq!(s.session.skipped, 3);
        assert_eq!(s.session.lost, 0);
        assert_eq!(s.session.timings[GAP].count, 4);
        assert_eq!(s.session.timings[MID].count, 2);
        assert_eq!(s.session.timings[MID].percentiles(), Some([0; 3]));
        assert_eq!(s.session.timings[MULTI].count, 3);
        assert_eq!(s.session.timings[MULTI].percentiles(), Some([0; 3]));
    }

    #[test]
    fn host_measurements_survive_bad_display_times_and_missing_feedback() {
        let mut s = Stats::default();
        for (i, (sent, entered)) in [(11, 1), (16, 4), (21, 11), (27, 12), (33, 23)]
            .into_iter()
            .enumerate()
        {
            let id = i as u64 + 1;
            let t = tag(id, i % 2);
            s.request(MS, t, id);
            s.output(MS, t, sent * MS, 0, [entered * MS, 0]);
            s.answer(MS, id, Some((4 * MS, 6)), sent * MS, [None; 3]);
        }
        assert_eq!(s.session.timings[SUBMIT_DELAY].count, 3);
        assert_eq!(s.session.timings[SUBMIT_GAP].percentiles(), Some([2000; 3]));
        assert_eq!(s.session.timings[SUBMIT_MID].percentiles(), Some([0; 3]));
        let mut out = String::new();
        s.write(&mut out, MS, 11);
        assert!(out.contains("session mid=0 multi=0 gap_count=0 latency=0 gap=2000,2000,2000 delay=10000,10000,10000"));
        s.output(2 * MS, tag(6, 0), 35 * MS, 0, [0, 0]);
        s.output(2 * MS, tag(7, 0), 40 * MS, 0, [41 * MS, 0]);
        assert_eq!(s.session.timings[SUBMIT_DELAY].count, 3);
        s.output(3 * MS, tag(8, 0), 50 * MS, 0, [42 * MS, 0]);
        assert_eq!(s.session.timings[SUBMIT_DELAY].count, 4);
    }

    #[test]
    fn repeated_display_times_do_not_replace_submission_measurements() {
        let mut s = Stats::default();
        for (i, us) in [1000, 6013, 11000].into_iter().enumerate() {
            let n = i as u64 + 1;
            let t = tag(n, usize::from(i == 1));
            s.request(MS, t, n);
            s.output(MS, t, us * 1000, 0, [0, 0]);
        }
        for (n, at) in [(2, 9), (1, 5), (3, 9)] {
            s.feedback(MS, n, Some((at * MS, 6)));
        }
        let mut out = String::new();
        s.write(&mut out, MS, 11);
        assert!(out.contains("session unreliable=1 midpoint=13,13,13"));
        assert!(out.contains("recent unreliable=1 midpoint=13,13,13"));
        assert!(out.contains("lost=0"));
        assert!(out.contains("vsync=0.0 midpoint=- gap=-"));
        out.clear();
        s.write(&mut out, 6 * SECOND, 11);
        assert!(out.contains("session unreliable=1"));
        assert!(out.contains("recent unreliable=0 midpoint=-"));
    }

    #[test]
    fn bad_feedback_preserves_earlier_modes_and_recovers_in_the_same_mode() {
        let mut s = Stats::default();
        let answer = |s: &mut Stats, i: u64, now: u64, flags: u32, early: bool| {
            let at = i * MS;
            s.request(now, tag(i, 0), i);
            s.answer(
                now,
                i,
                Some((at, flags)),
                if early { at + 1 } else { at - 1 },
                [None, Some(at), None],
            );
        };
        answer(&mut s, 1, MS, 15, false);
        answer(&mut s, 2, MS, 6, false);
        answer(&mut s, 3, 7 * SECOND, 6, false);
        answer(&mut s, 4, 7 * SECOND, 14, false);
        answer(&mut s, 5, 7 * SECOND, 14, true);
        assert_eq!(s.session.timings[APP].count, 3);
        assert_eq!(s.session.shown.count, 5);
        let mut text = String::new();
        s.write(&mut text, 7 * SECOND, 11);
        assert!(text
            .lines()
            .next()
            .unwrap()
            .contains("application=2000,2900,2980"));
        assert!(text
            .lines()
            .nth(1)
            .unwrap()
            .contains("application=3000,3000,3000"));
        answer(&mut s, 6, 8 * SECOND, 14, false);
        assert_eq!(s.session.timings[APP].count, 3);
        answer(&mut s, 7, 12 * SECOND, 14, false);
        assert_eq!(s.session.timings[APP].count, 4);
        answer(&mut s, 8, 12 * SECOND, 14, true);
        assert_eq!(s.session.timings[APP].count, 3);
        answer(&mut s, 9, 12 * SECOND, 15, false);
        assert_eq!(s.session.timings[APP].count, 4);
    }

    #[test]
    fn feedback_is_ordered_for_midpoint_gap_and_loss() {
        let mut s = Stats::default();
        for i in 1..=5 {
            s.request(MS, tag(i, usize::from(i % 2 == 0)), i);
        }
        for (i, t) in [
            (2, 15_050),
            (5, 30_090),
            (3, 20_000),
            (4, 25_095),
            (1, 10_000),
        ] {
            s.feedback(MS, i, Some((t * 1000, 9)));
        }
        assert_eq!(s.session.timings[MID].percentiles(), Some([50; 3]));
        assert_eq!(s.session.timings[GAP].percentiles(), Some([90; 3]));
        assert_eq!(s.session.shown.count, 5);
        assert_eq!(s.session.scanout, 5);
        assert_eq!(s.session.vsync, 5);
        emit(&mut s, 6, 1, None);
        emit(&mut s, 7, 0, Some(42 * MS));
        assert_eq!(s.session.lost, 1);
        assert_eq!(s.session.timings[MID].count, 2);
        assert_eq!(s.session.timings[GAP].count, 2);
        emit(&mut s, 9, 1, Some(46 * MS));
        emit(&mut s, 10, 0, Some(52 * MS));
        assert_eq!(s.session.timings[MID].count, 2);
        assert_eq!(s.session.timings[GAP].count, 2);
    }

    #[test]
    fn multiple_outputs_are_not_midpoints_and_timeouts_are_not_losses() {
        let mut s = Stats::default();
        for (i, g, t) in [(1, 0, 1), (2, 1, 6), (3, 2, 9), (4, 0, 13)] {
            emit(&mut s, i, g, Some(t * MS));
        }
        assert_eq!(
            s.session.timings[MULTI].percentiles(),
            Some([500, 950, 990])
        );
        assert_eq!(s.session.timings[MID].count, 0);
        s.request(MS, tag(5, 1), 5);
        emit(&mut s, 6, 0, Some(20 * MS));
        s.finish(SECOND + MS);
        assert_eq!(s.session.lost, 0);
        assert_eq!(s.session.timings[GAP].count, 0);
        s.feedback(2 * SECOND, 5, None);
        s.feedback(2 * SECOND, 5, None);
        assert_eq!(s.session.lost, 1);
        assert_eq!(s.session.timings[GAP].count, 0);
        s.request(2 * SECOND, tag(7, 1), 7);
        s.finish(3 * SECOND);
        let shown = s.session.shown.count;
        s.feedback(4 * SECOND, 7, Some((21 * MS, 8)));
        assert_eq!(s.session.shown.count, shown + 1);
        assert_eq!(s.session.timings[MID].count, 0);
    }

    #[test]
    fn last_five_seconds_expire_without_expiring_the_session() {
        let mut s = Stats::default();
        for t in [MS, 11 * MS, 6 * SECOND, 6 * SECOND + 20 * MS] {
            s.game(t, t);
            s.output(t, tag(t, 0), t, 0, [0, 0]);
            s.copy(t, t, [0, if t < SECOND { 10_000 } else { 200_000 }], 1.);
        }
        let mut out = String::new();
        s.write(&mut out, 6 * SECOND + 20 * MS, 11);
        let mut lines = out.lines();
        let all = lines.next().unwrap();
        let recent = lines.next().unwrap();
        assert!(all.contains("copy=105,200,200"), "{out}");
        assert!(
            recent.contains("recent game=50.00 shown=- output=50.00 lost=-"),
            "{out}"
        );
        assert!(recent.contains("copy=200,200,200"));
        out.clear();
        s.write(&mut out, 11 * SECOND + 20 * MS, 11);
        assert!(out
            .lines()
            .nth(1)
            .unwrap()
            .contains("recent game=- shown=- output=-"));
        assert!(out.lines().nth(1).unwrap().contains("copy=-"));
    }
}
