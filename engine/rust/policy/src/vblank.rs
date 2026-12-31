// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! Give each output its own refresh on a display with a fixed rate. Sources
//! arrive unevenly, so rounding every output by itself would move some of
//! them by one refresh. Plan the distance between batches instead.

/// The refreshes of a display, from one that was observed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Grid {
    pub at_ns: u64,
    pub period_ns: u64,
}

impl Grid {
    /// One output per fixed refresh. Allow a nanosecond of rounding on
    /// each period when the cap and reported refresh use different units.
    pub fn fills(&self, source_ns: u64, outputs: usize) -> bool {
        let outputs = outputs as u64;
        outputs > 0
            && source_ns > 0
            && self
                .period_ns
                .checked_mul(outputs)
                .is_some_and(|span| source_ns.abs_diff(span) <= outputs)
    }

    pub fn new(at_ns: u64, period_ns: u64) -> Option<Self> {
        (at_ns > 0 && period_ns > 0).then_some(Self { at_ns, period_ns })
    }

    fn since(&self, ns: u64) -> i64 {
        ns as i64 - self.at_ns as i64
    }

    fn first_from(&self, ns: u64) -> i64 {
        -(-self.since(ns)).div_euclid(self.period_ns as i64)
    }

    fn nearest(&self, ns: u64) -> i64 {
        let period = self.period_ns as i64;
        (self.since(ns) + period / 2).div_euclid(period)
    }

    fn time(&self, refresh: i64) -> i64 {
        self.at_ns as i64 + refresh * self.period_ns as i64
    }
}

/// The refreshes of one batch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Shown {
    grid: Grid,
    last: i64,
    spread: i64,
    outputs: i64,
}

impl Shown {
    /// Outputs that cannot be evenly apart are closer to the one after them.
    /// They need the time to reach the display more than the real one does.
    fn refresh(&self, index: usize) -> i64 {
        self.last - (self.outputs - 1 - index as i64) * self.spread / self.outputs
    }

    /// The refresh itself.
    pub fn at_ns(&self, index: usize) -> u64 {
        self.grid.time(self.refresh(index)).max(0) as u64
    }

    /// Halfway from the refresh before. Compositors show an output at the
    /// first refresh from its time on, and there a small error of either
    /// clock changes nothing.
    pub fn from_ns(&self, index: usize) -> u64 {
        (self.grid.time(self.refresh(index)) - self.grid.period_ns as i64 / 2).max(0) as u64
    }
}

#[derive(Default)]
pub struct Refreshes {
    /// Time of the refresh for the last output. The grid moves with every
    /// observation, so its numbers do not last.
    last_ns: Option<u64>,
}

impl Refreshes {
    pub fn reset(&mut self) {
        self.last_ns = None;
    }

    /// The last output of the batch is due at `due_ns`, and batches are
    /// usually `span_ns` apart. It gets one of the first two refreshes from
    /// then on: the one that keeps that distance, or else the closer one. A
    /// source can so be early or late by up to a refresh without an effect.
    ///
    /// The other outputs spread evenly over the usual distance before it. A
    /// correction by one refresh is shared by all of them, but not a pause.
    ///
    /// The application may ask that nothing is shown before `floor_ns`. That
    /// moves the whole batch.
    pub fn assign(
        &mut self,
        grid: Grid,
        due_ns: u64,
        span_ns: u64,
        outputs: usize,
        floor_ns: Option<u64>,
    ) -> Shown {
        let period = grid.period_ns;
        let usual = ((span_ns + period / 2) / period) as i64;
        let first = grid.first_from(due_ns);
        let count = outputs.max(1) as i64;
        let floor = floor_ns.map(|ns| grid.first_from(ns) + (count - 1) * usual / count);
        let reach = |last: i64| floor.map_or(last, |floor| last.max(floor));
        let (last, spread) = match self.last_ns.map(|ns| grid.nearest(ns)) {
            Some(before) => {
                let last = reach((before + usual).clamp(first, first + 1));
                // The floor leaves room for the usual distance only.
                let more = last - before == usual + 1 && floor.is_none_or(|floor| last > floor);
                (last, (usual + i64::from(more)).min(last - before).max(0))
            }
            None => (reach(first), usual),
        };
        self.last_ns = Some(grid.time(last).max(0) as u64);
        Shown {
            grid,
            last,
            spread,
            outputs: count,
        }
    }
}

#[cfg(kani)]
mod proofs;

#[cfg(test)]
mod tests {
    use super::*;

    const HZ240: u64 = 4_167_395;
    const START: u64 = 1_000_000_000_000;

    fn grid() -> Grid {
        Grid::new(START, HZ240).unwrap()
    }

    /// Refresh numbers of every output for sources due at these times.
    fn run(due: impl Iterator<Item = u64>, span: u64, outputs: usize) -> [i64; 512] {
        let (mut plan, mut all, mut n) = (Refreshes::default(), [0; 512], 0);
        for at in due {
            // Another observation moves the grid, but not its refreshes.
            let moved = Grid::new(grid().time(n as i64 * 3) as u64, HZ240).unwrap();
            let shown = plan.assign(moved, at, span, outputs, None);
            for i in 0..outputs {
                let from = shown.from_ns(i);
                all[n] = grid().first_from(from);
                // Either neighbour is half a refresh away.
                assert!(grid().time(all[n]) as u64 - from >= HZ240 / 2 - 1);
                n += 1;
            }
        }
        all
    }

    #[test]
    fn full_refresh_requires_a_matching_source_period() {
        let grid = Grid::new(1, 5_882_353).unwrap();
        assert!(grid.fills(11_764_705, 2));
        assert!(grid.fills(23_529_411, 4));
        assert!(!grid.fills(0, 2));
        assert!(!grid.fills(12_500_000, 2));
        assert!(!grid.fills(11_764_705, 4));
        assert!(!grid.fills(u64::MAX, usize::MAX));
    }

    #[test]
    fn one_output_per_refresh_includes_fractional_source_caps() {
        let grid = Grid::new(1, 2_941_176).unwrap();
        for outputs in 2..=5 {
            let source = crate::rate::interval(340.0 / outputs as f64);
            assert!(grid.fills(source, outputs));
            assert!(!grid.fills(source * 2, outputs));
            assert_eq!(
                grid.fills(crate::rate::interval(85.0), outputs),
                outputs == 4
            );
        }
    }

    #[test]
    fn uneven_sources_are_evenly_apart_on_whole_refreshes() {
        // 60 FPS, each up to 1.9 ms early or late.
        let jitter = [
            0, 1_900_000, -1_900_000, 700_000, -1_200_000, 1_500_000, -300_000,
        ];
        let due = (0..250).map(|i| {
            let jitter = if i < 2 { 0 } else { jitter[i % 7] };
            (START as i64 + i as i64 * 4 * HZ240 as i64 + jitter) as u64
        });
        let shown = run(due, 4 * HZ240, 2);
        // At most one correction finds the middle of the allowance.
        let odd = shown[..500].windows(2).filter(|w| w[1] - w[0] != 2).count();
        assert!(odd <= 2, "{odd}");
        assert!(shown[20..500].windows(2).all(|w| w[1] - w[0] == 2));
    }

    #[test]
    fn a_rate_between_refreshes_never_drifts() {
        // 84 FPS, 2x: 2.86 refreshes per source.
        let span = 11_904_762;
        let due = |i: u64| START + 50 + i * span;
        let shown = run((0..250).map(due), span, 2);
        for i in 0..250 {
            let real = grid().time(shown[2 * i + 1]) - due(i as u64) as i64;
            assert!((0..2 * HZ240 as i64).contains(&real), "{i} {real}");
        }
        assert!(shown[..500]
            .windows(2)
            .all(|w| (1..=2).contains(&(w[1] - w[0]))));
    }

    #[test]
    fn a_floor_moves_the_whole_batch_and_later_ones_follow() {
        let (span, tick) = (4 * HZ240, |n: u64| START + n * HZ240);
        let mut plan = Refreshes::default();
        let shown = plan.assign(grid(), tick(4), span, 2, None);
        assert_eq!((shown.refresh(0), shown.refresh(1)), (2, 4));
        // A floor the plan keeps anyway changes nothing.
        let shown = plan.assign(grid(), tick(8), span, 2, Some(tick(6)));
        assert_eq!((shown.refresh(0), shown.refresh(1)), (6, 8));
        let shown = plan.assign(grid(), tick(12), span, 2, Some(tick(13)));
        assert_eq!((shown.refresh(0), shown.refresh(1)), (13, 15));
        assert_eq!(shown.at_ns(0), tick(13));
        // Never earlier than asked, for any number of outputs.
        for outputs in 1..=5 {
            for floor in 0..40 {
                let mut plan = Refreshes::default();
                let _ = plan.assign(grid(), tick(4), span, outputs, None);
                let shown = plan.assign(grid(), tick(8), span, outputs, Some(tick(floor)));
                assert!(shown.refresh(0) >= floor as i64);
            }
        }
    }

    #[test]
    fn one_refresh_more_than_usual_is_shared_but_not_a_pause() {
        let tick = |n: u64| START + n * HZ240;
        let shown = |last: u64, usual: u64, outputs: usize, floor: Option<u64>| {
            let mut plan = Refreshes::default();
            let span = usual * HZ240;
            let _ = plan.assign(grid(), tick(8), span, outputs, None);
            let shown = plan.assign(grid(), tick(last), span, outputs, floor.map(tick));
            core::array::from_fn::<_, 4, _>(|i| shown.refresh(i.min(outputs - 1)))
        };
        // Usually three refreshes, now three, four and five.
        assert_eq!(shown(11, 3, 2, None)[..2], [10, 11]);
        assert_eq!(shown(12, 3, 2, None)[..2], [10, 12]);
        assert_eq!(shown(13, 3, 2, None)[..2], [12, 13]);
        assert_eq!(shown(16, 7, 4, None), [10, 12, 14, 16]);
        assert_eq!(shown(48, 7, 4, None), [43, 45, 47, 48]);
        // Never before the time that the application asked for.
        assert_eq!(shown(12, 3, 2, Some(10))[..2], [10, 12]);
        assert_eq!(shown(12, 3, 2, Some(11))[..2], [11, 12]);
    }

    #[test]
    fn four_outputs_take_each_refresh_once() {
        let shown = run((0..100).map(|i| START + 9 + i * 4 * HZ240), 4 * HZ240, 4);
        assert!(shown[..400].windows(2).all(|w| w[1] - w[0] == 1));
    }

    #[test]
    fn a_hitch_keeps_generated_outputs_next_to_their_source() {
        let mut plan = Refreshes::default();
        let span = 4 * HZ240;
        let _ = plan.assign(grid(), START + 1, span, 2, None);
        let shown = plan.assign(grid(), START + 40 * HZ240 + 1, span, 2, None);
        assert_eq!((shown.refresh(0), shown.refresh(1)), (39, 41));
        // Too many outputs for the display cannot push later ones away.
        let mut plan = Refreshes::default();
        for i in 0..100 {
            let due = START + i * HZ240 / 2;
            let shown = plan.assign(grid(), due, HZ240 / 2, 4, None);
            assert!(grid().time(shown.last) as u64 - due < 2 * HZ240);
            assert!((1..4).all(|i| shown.refresh(i) >= shown.refresh(i - 1)));
        }
    }
}
