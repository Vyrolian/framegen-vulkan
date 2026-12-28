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
const SERIES: [&str; 6] = [
    "midpoint",
    "gap",
    "simulation",
    "application",
    "copy",
    "multi",
];

/// One microsecond resolution through 1024 µs. Double the bucket width every
/// 512 buckets thereafter. Even an arbitrarily long session takes bounded space.
#[derive(Default)]
struct Histogram {
    bins: Vec<u64>,
    count: u64,
}

impl Histogram {
    fn add(&mut self, ns: u64) {
        let us = ns.saturating_add(500) / 1000;
        let shift = us.max(1).ilog2().saturating_sub(9);
        let rounded = (us + ((1 << shift) / 2)) >> shift;
        let bin = rounded as usize + 512 * shift as usize;
        if bin >= self.bins.len() {
            self.bins.resize(bin + 1, 0);
        }
        self.bins[bin] += 1;
        self.count += 1;
    }

    fn percentiles(&self) -> Option<[u64; 3]> {
        // Linear interpolation between the observations on either side of the rank.
        let n = self.count.checked_sub(1)?;
        let value = |mut rank: u64| {
            // In a short window the lower rank of p95 can precede the
            // upper rank of the median. Look each rank up independently.
            for (index, &count) in self.bins.iter().enumerate() {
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
    Game(u64),
    Output(u64),
    Shown(u64, u32),
    Lost,
    Skipped(usize),
    Timing(usize, u64),
}

#[derive(Default)]
struct Period {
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
        for (key, series) in SERIES.into_iter().zip(&self.timings) {
            let _ = match series.percentiles() {
                Some([a, b, c]) => write!(out, " {key}={a},{b},{c}"),
                None => write!(out, " {key}=-"),
            };
        }
        out.push('\n');
    }
}

struct Pending {
    id: u64,
    tag: Tag,
    entered: u64,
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
    fn next(&mut self, tag: Tag, shown: Option<u64>, samples: &mut Vec<Sample>) {
        if self
            .ordinal
            .is_some_and(|last| last.checked_add(1) != Some(tag.ordinal))
        {
            // A missing event might have been a real frame.
            *self = Self::default();
        }
        self.ordinal = Some(tag.ordinal);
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
    sequence: Sequence,
    copies: VecDeque<u64>,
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
    }

    pub(super) fn game(&mut self, now: u64, entered: u64) {
        self.add(now, Sample::Game(if entered == 0 { now } else { entered }));
    }

    pub(super) fn output(&mut self, now: u64, tag: Tag, started: u64) {
        self.add(now, Sample::Output(started));
        if tag.generated == 0 && tag.ordinal != 0 {
            if self.copies.len() == HISTORY {
                self.copies.pop_front();
            }
            self.copies.push_back(tag.ordinal);
        }
    }

    pub(super) fn copy(&mut self, now: u64, ordinal: u64, ticks: [u64; 2], period: f32) {
        // Queries retire a few copies later, after the current source changed.
        let Some(index) = self.copies.iter().position(|&n| n == ordinal) else {
            return;
        };
        self.copies.remove(index);
        if let Some(delta) = ticks[1].checked_sub(ticks[0]) {
            if period.is_finite() && period > 0.0 {
                self.add(
                    now,
                    Sample::Timing(COPY, (delta as f64 * f64::from(period)).round() as u64),
                );
            }
        }
    }

    pub(super) fn latency(&mut self, now: u64, simulation: bool, ns: f64) {
        self.add(
            now,
            Sample::Timing(if simulation { SIM } else { APP }, ns.round() as u64),
        );
    }

    pub(super) fn skipped(&mut self, now: u64, count: usize) {
        self.add(now, Sample::Skipped(count));
    }

    pub(super) fn request(&mut self, now: u64, tag: Tag, id: u64) {
        if self.pending.len() == HISTORY {
            self.pending.pop_front();
            self.sequence = Sequence::default();
        }
        self.pending.push_back(Pending {
            id,
            tag,
            entered: now,
            result: None,
        });
    }

    pub(super) fn feedback(&mut self, now: u64, id: u64, shown: Option<(u64, u32)>) {
        let Some(p) = self
            .pending
            .iter_mut()
            .find(|p| p.id == id && p.result.is_none())
        else {
            return;
        };
        p.result = Some(shown.map(|(at, _)| at));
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
                self.sequence.next(p.tag, shown, &mut self.ready);
                while let Some(sample) = self.ready.pop() {
                    self.add(now, sample);
                }
            } else {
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
        }
    }

    fn emit(s: &mut Stats, i: u64, g: usize, t: Option<u64>) {
        s.request(MS, tag(i, g), i);
        s.feedback(MS, i, t.map(|n| (n, 8)));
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
            s.output(MS, tag(n, (n % 2) as usize), MS);
        }
        s.copy(MS, 1, [0, 45_000_000], 1.);
        s.copy(MS, 2, [10, 100_010], 2.);
        s.copy(MS, 2, [0, 900_000], 1.);
        s.copy(MS, 4, [20, 10], 1.);
        assert_eq!(s.session.timings[COPY].count, 1);
        assert_eq!(s.session.timings[COPY].percentiles(), Some([200; 3]));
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
    }

    #[test]
    fn last_five_seconds_expire_without_expiring_the_session() {
        let mut s = Stats::default();
        for t in [MS, 11 * MS, 6 * SECOND, 6 * SECOND + 20 * MS] {
            s.game(t, t);
            s.output(t, tag(t, 0), t);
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
