// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Just-in-time release of a capped game. Each present may move the point
//! where the game starts its next frame later, never the cap deadline.
//! Signed durations and absolute times are nanoseconds.

const MS: i64 = 1_000_000;

/// Settles where presents arrive one margin before their cap deadline. The
/// margin grows with the frame-to-frame change of the lead.
#[derive(Default)]
pub struct Release {
    delay: i64,
    previous: Option<i64>,
    change: i64,
}

impl Release {
    /// `lead_ns` is the deadline minus the arrival, negative when late.
    pub fn update(&mut self, active: bool, lead_ns: i64, interval_ns: i64) -> i64 {
        if !active || interval_ns <= 0 {
            *self = Self::default();
            return 0;
        }
        // A pause or load screen cannot move the controller arbitrarily.
        let lead = lead_ns.max(-3 * interval_ns);
        if let Some(previous) = self.previous.replace(lead) {
            let change = (lead - previous).abs();
            self.change += (change.min(interval_ns) - self.change) / 16;
        }
        // A larger gain oscillates on a three-frame queue.
        self.delay += (lead - self.margin()) / 8;
        self.delay = self.delay.clamp(0, 3 * interval_ns);
        self.delay
    }

    pub fn margin(&self) -> i64 {
        MS + 3 * self.change
    }
}

#[derive(Clone, Copy)]
struct Arrival {
    source: u64,
    /// The hand-over, without the time that the driver blocked the game.
    at: i64,
    held: bool,
}

/// Predicts when the GPU frees the batch before a source, from the newest
/// reported batch end. The game should arrive one GPU deviation earlier.
pub struct Predictor {
    period: i64,
    gpu_deviation: i64,
    cpu: i64,
    cpu_deviation: i64,
    bias: i64,
    last: Option<(u64, i64)>,
    arrivals: [Option<Arrival>; 8],
    next: usize,
}

impl Predictor {
    const MAX_LAG: u64 = 4;

    pub fn new(period_ns: i64) -> Self {
        Self {
            period: period_ns,
            gpu_deviation: 0,
            cpu: 0,
            cpu_deviation: 0,
            bias: 0,
            last: None,
            arrivals: [None; 8],
            next: 0,
        }
    }

    fn find(&self, source: u64) -> Option<Arrival> {
        self.arrivals
            .iter()
            .flatten()
            .copied()
            .find(|a| a.source == source)
    }

    // Only a frame released by a prediction moves the bias. Otherwise the
    // error would not depend on it, and it would run to its clamp.
    //
    // A game can wait for a frame that is up to three presents old. The bias
    // then holds the time of those frames, as long as they really take. At
    // the GPU's limit that is longer than the cap's interval.
    fn resolve(&mut self, end: i64, arrival: Arrival, frame: i64) {
        if arrival.held {
            self.bias += (end - arrival.at - self.gpu_deviation) / 8;
            self.bias = self.bias.clamp(-3 * frame, 3 * self.period.max(frame));
        }
    }

    pub fn batch_end(&mut self, source: u64, end_ns: i64, frame_ns: i64) {
        if frame_ns <= 0 || self.last.is_some_and(|(last, _)| source <= last) {
            return;
        }
        if let Some((last, at)) = self.last {
            // A pause cannot move the period arbitrarily.
            let longest = 3 * self.period.max(frame_ns);
            let bound = |v: i64| v.max(MS).min(longest);
            let interval = bound((end_ns - at) / (source - last) as i64);
            // Only saturated frames measure the batch period, so the
            // prediction never measures its own hold.
            if self.find(source).is_some_and(|a| a.at <= at) {
                self.gpu_deviation += ((interval - self.period).abs() - self.gpu_deviation) / 16;
                self.period = bound(self.period + (interval - self.period) / 8);
            }
        }
        self.last = Some((source, end_ns));
        if let Some(next) = self.find(source + 1) {
            self.resolve(end_ns, next, frame_ns);
        }
    }

    /// A driver with a full queue blocks the game's submits until the GPU gets
    /// further. `blocked_ns` is that time for this frame. It says that the
    /// frame was early, not late.
    pub fn arrival(
        &mut self,
        source: u64,
        released_ns: i64,
        at_ns: i64,
        blocked_ns: u64,
        frame_ns: i64,
        held: bool,
    ) {
        if frame_ns <= 0 {
            return;
        }
        let at_ns = at_ns.saturating_sub_unsigned(blocked_ns).max(0);
        // The latest release can lie inside the blocked time.
        let sample = at_ns.max(released_ns) - released_ns;
        self.cpu_deviation += ((sample - self.cpu).abs() - self.cpu_deviation) / 16;
        self.cpu += (sample - self.cpu) / 8;
        for slot in &mut self.arrivals {
            if slot.is_some_and(|a| a.source == source) {
                *slot = None;
            }
        }
        let arrival = Arrival {
            source,
            at: at_ns,
            held,
        };
        self.arrivals[self.next] = Some(arrival);
        self.next = (self.next + 1) % self.arrivals.len();
        if let Some((last, end)) = self.last {
            if source == last + 1 {
                self.resolve(end, arrival, frame_ns);
            }
        }
    }

    /// None before the first batch end, or when the newest one is stale.
    pub fn release(&self, source: u64) -> Option<i64> {
        let (last, end) = self.last?;
        if last + Self::MAX_LAG < source {
            return None;
        }
        let ahead = source.saturating_sub(last + 1) as i64;
        Some(end + ahead * self.period - self.cpu - 2 * self.cpu_deviation + self.bias)
    }
}

/// A present this far ahead of its deadline must sleep before the release
/// wait can own the cap. Returns the wake time.
pub fn catch_up(arrival_ns: u64, deadline_ns: u64, interval_ns: u64) -> Option<u64> {
    let bound = 3 * interval_ns;
    (interval_ns > 0 && deadline_ns.saturating_sub(arrival_ns) > bound).then(|| deadline_ns - bound)
}

/// The least interval the game's own limiter may hold at an output cap.
pub fn reflex_interval_us(requested: u32, low_latency: bool, generating: bool, cap: f64) -> u32 {
    if !low_latency || !generating || cap <= 0.0 || cap.is_nan() {
        return requested;
    }
    requested.max(rounded_up(1e6 / cap))
}

/// Saturating, and without libm.
fn rounded_up(us: f64) -> u32 {
    let whole = us as u32;
    whole.saturating_add(u32::from(f64::from(whole) < us))
}

#[cfg(kani)]
mod proofs;
