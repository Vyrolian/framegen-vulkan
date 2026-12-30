// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! Replay one sequential producer. The previous simulated marker starts the
//! next interval of work. The measured costs stay fixed as the timestamps change.
use crate::rules::{History, Rule};
use fgvk_policy::{
    beat::{Beat, MarkerDelay, Pace},
    resample::{Grid, Limits, Spacing},
    Time,
};

struct Frame {
    work: u64,
    handoff: u64,
    history: History,
}

pub struct Run {
    pub name: String,
    pub hz: u64,
    pub measured: bool,
    frames: Vec<Frame>,
}

#[derive(Default, Debug, Clone, Copy)]
pub struct Score {
    pub count: u64,
    pub elapsed: u64,
    pub outside: u64,
    pub error: u64,
    pub empty: u64,
    pub outputs: u64,
}

impl Score {
    pub fn fps(self) -> f64 {
        self.count as f64 * 1e9 / self.elapsed as f64
    }
}

impl Run {
    pub fn new(name: String, hz: u64, measured: bool, rows: &[(u64, u64)]) -> Self {
        assert!((30..=500).contains(&hz) && !rows.is_empty());
        let mut past = Vec::new();
        let mut frames = Vec::with_capacity(rows.len());
        for &(work, handoff) in rows {
            assert!(work > 0 && work.saturating_add(handoff) <= 250_000_000);
            let history = History::new(&past, 1_000_000_000 / hz);
            frames.push(Frame {
                work,
                handoff,
                history,
            });
            past.push(handoff);
        }
        Self {
            name,
            hz,
            measured,
            frames,
        }
    }

    /// Check every baseline release against the renderer, including the
    /// separate lead on long holds.
    pub fn play<const VERIFY: bool>(&self, rule: Rule) -> Score {
        self.replay::<VERIFY>(rule, |_| {})
    }

    pub fn replay<const VERIFY: bool>(&self, rule: Rule, mut observe: impl FnMut(u64)) -> Score {
        let limits = Limits {
            target: self.hz as f64,
            multiplier: 5,
            capacity: 4,
            whole: true,
            exact: true,
        };
        let step = 1_000_000_000 / self.hz;
        let mut grid = Grid::default();
        let mut beat = Beat::default();
        let mut reference = Beat::default();
        let mut delays = MarkerDelay::default();
        let start = Time::from_ns(1_000_000_000);
        let mut marker = start;
        let mut slot = start;
        grid.source(start, &limits);
        let mut count = 0;
        let mut learning = false;
        let mut score = Score::default();
        for (i, frame) in self.frames.iter().enumerate() {
            let origin = grid.beat().unwrap();
            let pace = Pace {
                origin,
                step_ns: step,
                least: 1,
            };
            beat.follow(pace);
            let ready = marker + frame.work;
            let extra = rule.extra(step, count, &frame.history, marker.since(slot));
            // Shift only the cutoff. Beat saves the ideal grid point. A
            // late choice returns the shifted time, so recover its grid
            // point before applying the chosen release rule.
            let chosen = beat.start(ready - extra);
            let lead = if count >= 8 {
                rule.lead(
                    step,
                    &frame.history,
                    marker.since(slot),
                    ready.since(slot) > step,
                    chosen.since(ready),
                )
            } else {
                0
            };
            slot = chosen - ((chosen.ns() % step + step - origin.ns() % step) % step);
            let release = chosen.max(ready) - lead;
            if VERIFY {
                reference.follow(pace);
                assert_eq!(
                    reference.start_with_markers(ready, &delays),
                    release,
                    "{} frame {i}",
                    self.name
                );
            }
            let previous = marker;
            marker = release + frame.handoff;
            if VERIFY {
                delays.observe(release, marker);
            }
            let batch = grid.source(marker, &limits).ending_on_real(Spacing::Even);
            count = if learning && !batch.restart {
                count + 1
            } else {
                0
            };
            learning = !batch.restart;
            if VERIFY {
                delays.follow(if learning { step } else { 0 });
            }
            score.count += 1;
            score.outside += u64::from(marker.ns().abs_diff(slot.ns()) > step / 8);
            let n = batch.outputs() as u64;
            score.empty += u64::from(n == 0);
            score.outputs += n;
            let error = marker.since(previous).abs_diff(n * step);
            score.error += error;
            observe(error);
        }
        score.elapsed = marker.since(start);
        score
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn short_and_late_work_match_the_actual_clock_even_across_a_pause() {
        let mut rows = vec![(6_000_000, 200_000); 40];
        rows.extend([
            (6_450_000, 230_000),
            (7_500_000, 90_000),
            (100_000_000, 120_000),
        ]);
        rows.extend([(6_520_000, 215_000); 40]);
        for hz in [60, 144, 160, 240, 360] {
            Run::new("pause".into(), hz, false, &rows).play::<true>(Rule::Current);
        }
    }

    #[test]
    fn saving_a_slot_moves_the_next_ready_time_too() {
        let mut rows = vec![(5_000_000, 200_000); 10];
        rows.push((6_450_000, 200_000));
        rows.push((5_000_000, 200_000));
        let run = Run::new("near".into(), 160, false, &rows);
        let old = run.play::<false>(Rule::NoGrace);
        let new = run.play::<true>(Rule::Current);
        assert_eq!(old.elapsed - new.elapsed, 6_250_000);
        assert_eq!(old.outputs - new.outputs, 1);
        assert_eq!(new.outside, 0);
    }
}
