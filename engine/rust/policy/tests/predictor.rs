// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
use fgvk_policy::predictor::*;

const MS: i64 = 1_000_000;
/// The cap is 120 FPS.
const FRAME: i64 = 8_333_333;

/// Nanoseconds for each frame.
type Load = fn(usize) -> i64;

/// A game whose next frame starts when the present `lag` older than its latest
/// one is finished and released. Times are in nanoseconds.
struct Game {
    lag: usize,
    /// From the start of a frame to its hand-over.
    cpu: Load,
    /// The GPU's work on a frame.
    gpu: Load,
    /// Submissions before the hand-over, as (time before it, share in
    /// percent). The rest comes with the hand-over.
    early: &'static [(i64, i64)],
    /// The renderer can see when the GPU runs dry.
    signals: bool,
    /// The driver blocks a hand-over until the GPU has this much left.
    room: i64,
    /// How late the thread wakes up from a hold.
    wake: i64,
    /// Nobody sees the end of every batch whose number this divides.
    unseen: usize,
}

const PLAIN: Game = Game {
    lag: 0,
    cpu: |_| 6 * MS,
    gpu: |_| 12 * MS,
    early: &[],
    signals: true,
    room: i64::MAX,
    wake: 0,
    unseen: usize::MAX,
};

/// What the frames after `skip` got, in microseconds.
#[derive(Debug)]
struct Result {
    /// From one end on the GPU to the next, on average.
    frame: i64,
    /// From the start of a frame to its end, on average.
    delay: i64,
    longest: i64,
    /// The GPU's idle time per frame.
    idle: i64,
}

/// The batch ends that the renderer reports to the predictor, in order.
struct Ends {
    at: Vec<i64>,
    /// The next one to report.
    next: usize,
    unseen: usize,
}

impl Ends {
    /// Report the next end if it comes before `until`.
    fn report(&mut self, predictor: &mut Predictor, until: i64) -> Option<i64> {
        let end = *self.at.get(self.next).filter(|&&end| end <= until)?;
        if !self.next.is_multiple_of(self.unseen) {
            predictor.batch_end(self.next as u64, end, FRAME);
        }
        self.next += 1;
        Some(end)
    }
}

/// When a frame started, how long after the predicted end, and whether the
/// prediction chose that.
type Start = (i64, Option<i64>, bool);

/// The game comes to its wait for this present at `own`. It sleeps until the
/// hold, which every batch end in the meantime corrects.
fn wait(game: &Game, predictor: &mut Predictor, ends: &mut Ends, own: i64, present: u64) -> Start {
    while ends.report(predictor, own).is_some() {}
    let (mut now, mut held) = (own, false);
    loop {
        let hold = predictor.release(present + 1);
        let Some(at) = hold.map(|p| p.release).filter(|&at| at > now) else {
            let start = now + if held { game.wake } else { 0 };
            return (start, hold.map(|p| start - p.end), held);
        };
        held = true;
        now = ends.report(predictor, at).unwrap_or(at);
    }
}

fn play(game: &Game, frames: usize, skip: usize) -> Result {
    let mut predictor = Predictor::new(FRAME);
    let mut ends = Ends {
        at: Vec::new(),
        next: 0,
        unseen: game.unseen,
    };
    let (mut starts, mut hands): (Vec<Start>, _) = (vec![(0, None, false)], Vec::new());
    let mut free = 0;
    let (mut idle, mut delay, mut longest) = (0, 0, 0);
    for n in 0..frames {
        let mut start = |predictor: &mut Predictor, ends: &mut Ends, k: usize| {
            let after = starts[k - 1].0 + MS;
            let awaited = k.checked_sub(1 + game.lag);
            starts.push(awaited.map_or((after, None, false), |i| {
                wait(game, predictor, ends, after.max(ends.at[i]), i as u64)
            }));
        };
        // A game that waits for an older present starts the next frame before
        // it hands this one over.
        if n > 0 && game.lag == 0 {
            start(&mut predictor, &mut ends, n);
        } else if game.lag > 0 {
            start(&mut predictor, &mut ends, n + 1);
        }
        let (began, after, held) = starts[n];
        let ready = (began + (game.cpu)(n)).max(hands.last().map_or(0, |h| h + 1));
        let work = (game.gpu)(n);
        let (mut left, mut first, mut dry) = (work, i64::MAX, 0);
        let mut submit = |at: i64, work: i64, free: &mut i64| {
            if first == i64::MAX {
                first = at;
            } else if *free <= at {
                dry = at;
            }
            if n >= skip {
                idle += (at - *free).max(0);
            }
            *free = at.max(*free) + work;
        };
        for &(lead, share) in game.early {
            let part = work * share / 100;
            submit(ready - lead, part, &mut free);
            left -= part;
        }
        let at = ready.max(free.saturating_sub(game.room));
        submit(at, left, &mut free);
        if !game.signals {
            (first, dry) = (ready, 0);
        }
        let end = free;
        if n >= skip {
            delay += end - began;
            longest = longest.max(end - began);
        }
        predictor.arrival(
            Arrival {
                source: n as u64,
                ready,
                first,
                dry,
                after,
                held,
            },
            FRAME,
        );
        while ends.report(&mut predictor, at).is_some() {}
        hands.push(at);
        ends.at.push(end);
    }
    let count = (frames - skip) as i64;
    Result {
        frame: (ends.at[frames - 1] - ends.at[skip - 1]) / count / 1000,
        delay: delay / count / 1000,
        longest: longest / 1000,
        idle: idle / count / 1000,
    }
}

#[test]
fn a_slow_gpu_gets_no_queue_however_old_the_frame_that_the_game_waits_for() {
    // The cap is 120 FPS. The GPU makes 111, 83, 71, 50 and 33.
    let loads: [(Load, i64); 5] = [
        (|_| 9 * MS, 9),
        (|_| 12 * MS, 12),
        (|_| 14 * MS, 14),
        (|_| 20 * MS, 20),
        (|_| 30 * MS, 30),
    ];
    for (gpu, ms) in loads {
        for lag in 0..=2 {
            // With the present before it, it cannot start in time by itself.
            let result = play(&Game { lag, gpu, ..PLAIN }, 1500, 900);
            let alone = if lag == 0 { 6000 } else { 0 };
            assert!(
                result.frame < ms * 1000 + alone + 100,
                "{ms} ms, {lag} older: {result:?}"
            );
            assert!(
                result.longest < (ms + 6) * 1000 + 500,
                "{ms} ms, {lag} older: {result:?}"
            );
        }
    }
}

/// A steady game that starts frames ahead and hands most of its work over
/// before the present, some of it long before.
const PIECES: Game = Game {
    lag: 2,
    cpu: |_| 16 * MS,
    gpu: |_| 12 * MS,
    early: &[(5 * MS, 10), (3 * MS, 60)],
    ..PLAIN
};

#[test]
fn work_before_the_hand_over_lets_the_frame_start_later() {
    let seen = play(&PIECES, 2000, 1200);
    let unseen = play(
        &Game {
            signals: false,
            ..PIECES
        },
        2000,
        1200,
    );
    for result in [&seen, &unseen] {
        assert!(result.frame < 12_200, "{result:?}");
    }
    // The GPU has work for 1.2 ms from 5 ms and for 7.2 ms more from 3 ms
    // before the hand-over.
    assert!(
        seen.delay + 1500 < unseen.delay,
        "{seen:?} against {unseen:?}"
    );
}

#[test]
fn a_game_that_the_driver_blocks_does_not_start_earlier_and_earlier() {
    let game = Game {
        lag: 3,
        cpu: |_| 21 * MS,
        gpu: |_| 15 * MS,
        room: MS,
        ..PLAIN
    };
    let result = play(&game, 1500, 900);
    assert!(result.frame < 15_100, "{result:?}");
    assert!(result.longest < 37_000, "{result:?}");
}

/// Between 0 and `range`, the same for the same frame.
fn noise(n: usize, range: i64) -> i64 {
    let mut x = (n as u64 + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    x ^= x >> 29;
    x = x.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    ((x >> 40) % range as u64) as i64
}

#[test]
fn an_uneven_game_loses_little_speed_for_its_short_delay() {
    let game = Game {
        lag: 2,
        cpu: |n| 9 * MS + noise(n, 3 * MS),
        gpu: |n| 13 * MS + noise(n * 7 + 3, 2 * MS),
        ..PLAIN
    };
    let result = play(&game, 6000, 1000);
    // 10.5 ms and 14 ms on average, so 24.5 ms at best.
    assert!(result.idle < 250, "{result:?}");
    assert!(result.delay < 26_500, "{result:?}");
}

#[test]
fn a_thread_that_always_wakes_up_late_loses_no_speed() {
    for wake in [60_000, 150_000, 400_000] {
        for lag in 1..=3 {
            let game = Game {
                lag,
                cpu: |n| 6 * MS + noise(n, MS),
                gpu: |n| 13 * MS + noise(n * 7 + 3, 2 * MS),
                wake,
                ..PLAIN
            };
            let result = play(&game, 4000, 1000);
            assert!(result.idle < 400, "{wake} ns, {lag} older: {result:?}");
        }
    }
}

#[test]
fn batch_ends_that_nobody_sees_cost_little() {
    for unseen in [2, 3] {
        for early in [&[][..], &[(5 * MS, 30)]] {
            let game = Game {
                lag: 1,
                cpu: |n| 6 * MS + noise(n, MS),
                gpu: |n| 13 * MS + noise(n * 7 + 3, 2 * MS),
                unseen,
                early,
                ..PLAIN
            };
            let result = play(&game, 4000, 1000);
            assert!(result.idle < 600, "one in {unseen}: {result:?}");
            assert!(result.delay < 23_000, "one in {unseen}: {result:?}");
        }
    }
}

#[test]
fn a_source_whose_batch_ended_unseen_still_counts() {
    // The GPU waits 2 ms for every other source, and nobody sees the end
    // before it.
    let mut p = Predictor::new(FRAME);
    for n in 1..=400 {
        let end = n * FRAME;
        let ready = end + if n % 2 == 0 { 2 * MS } else { -MS };
        let arrival = Arrival {
            source: n as u64,
            ready,
            first: ready,
            dry: 0,
            after: Some(0),
            held: true,
        };
        if n % 2 == 1 {
            p.batch_end(n as u64 - 1, end, FRAME);
        }
        p.arrival(arrival, FRAME);
    }
    // One in two is far more than one in five.
    let next = p.release(401).unwrap();
    assert!(next.release < next.end - 2 * MS, "{next:?}");
}

#[test]
fn it_follows_a_load_that_changes_and_changes_back() {
    let game = Game {
        lag: 2,
        gpu: |n| {
            if (n / 200).is_multiple_of(2) {
                18 * MS
            } else {
                10 * MS
            }
        },
        ..PLAIN
    };
    let result = play(&game, 4000, 400);
    assert!(result.frame < 14_300, "{result:?}");
    assert!(result.delay < 24_000, "{result:?}");
}

#[test]
fn it_says_nothing_without_a_recent_batch() {
    let mut p = Predictor::new(FRAME);
    let release = |p: &Predictor, source| p.release(source).map(|p| p.release);
    assert_eq!(release(&p, 1), None);
    p.batch_end(10, 1_000 * MS, FRAME);
    let end = 1_000 * MS;
    assert_eq!(release(&p, 11), Some(end));
    assert_eq!(release(&p, 14), Some(end + 3 * FRAME));
    assert_eq!(release(&p, 15), None);
    // The game can wait for an older present than the last finished one.
    assert_eq!(release(&p, 7), Some(end - 4 * FRAME));
    assert_eq!(release(&p, 6), None);
    // Without a cap or for an old batch nothing changes.
    p.batch_end(12, 2_000 * MS, 0);
    p.batch_end(10, 2_000 * MS, FRAME);
    assert_eq!(release(&p, 11), Some(end));
}

/// The length of a batch that the predictor assumes after these.
fn period(p: &Predictor, source: u64) -> i64 {
    p.release(source + 2).unwrap().end - p.release(source + 1).unwrap().end
}

#[test]
fn an_idle_gpu_only_bounds_the_length_of_the_batch_after_it() {
    let mut p = Predictor::new(FRAME);
    let mut end = 1_000 * MS;
    p.batch_end(1, end, FRAME);
    // The next work comes `idle` after an end and takes `work`.
    let mut feed = |p: &mut Predictor, sources: std::ops::Range<u64>, idle: i64, work: i64| {
        for source in sources {
            let ready = end + idle;
            let first = ready;
            p.arrival(
                Arrival {
                    source,
                    ready,
                    first,
                    dry: 0,
                    after: Some(0),
                    held: true,
                },
                FRAME,
            );
            end = ready.max(end) + work;
            p.batch_end(source, end, FRAME);
        }
    };
    // Between 15 and 20 ms, so the known 8.3 ms were too short.
    feed(&mut p, 2..5, 5 * MS, 15 * MS);
    assert_eq!(period(&p, 4), 15 * MS);
    // Between 9 and 12 ms, so 15 ms were too long.
    feed(&mut p, 5..8, 3 * MS, 9 * MS);
    assert_eq!(period(&p, 7), 12 * MS);
    // Between 7 and 20 ms says nothing new.
    feed(&mut p, 8..12, 13 * MS, 7 * MS);
    assert_eq!(period(&p, 11), 12 * MS);
    // A busy GPU shows the length itself.
    feed(&mut p, 12..13, -MS, 10 * MS);
    assert_eq!(period(&p, 12), 10 * MS);
}

#[test]
fn a_batch_of_an_unknown_source_only_bounds_the_length() {
    let mut p = Predictor::new(FRAME);
    p.batch_end(1, 1_000 * MS, FRAME);
    // The GPU may have waited for a part of these 20 ms.
    p.batch_end(2, 1_020 * MS, FRAME);
    assert_eq!(period(&p, 2), FRAME);
    // It cannot have been longer than 5 ms.
    p.batch_end(3, 1_025 * MS, FRAME);
    p.batch_end(4, 1_030 * MS, FRAME);
    assert_eq!(period(&p, 4), 5 * MS);
}

#[test]
fn an_idle_gpu_moves_the_release_forward_only_if_the_release_caused_it() {
    let end = 1_000 * MS;
    // The first work, the latest work that found the GPU idle, whether the
    // hold chose when the game went on, and where the release moves.
    for (first, dry, held, moves) in [
        (end - MS, 0, true, 1),
        (end - MS, end - MS / 2, true, 1),
        (end - MS, 0, false, 1),
        (end + MS, 0, true, -1),
        (end - 5 * MS, end + MS, true, -1),
        (end + MS, 0, false, 0),
        (end - 5 * MS, end + MS, false, 0),
    ] {
        let mut p = Predictor::new(FRAME);
        p.batch_end(1, end, FRAME);
        let arrival = Arrival {
            source: 2,
            ready: end,
            first,
            dry,
            after: Some(0),
            held,
        };
        p.arrival(arrival, FRAME);
        let next = p.release(2).unwrap();
        assert_eq!((next.release - next.end).signum(), moves, "{arrival:?}");
    }
}

#[test]
fn it_follows_a_moving_load_and_averages_a_jittering_one() {
    let mut p = Predictor::new(FRAME);
    let mut end = 1_000 * MS;
    p.batch_end(1, end, FRAME);
    let mut feed = |p: &mut Predictor, source: u64, work: i64| {
        let (first, ready) = (end - MS, end - MS);
        p.arrival(
            Arrival {
                source,
                ready,
                first,
                dry: 0,
                after: Some(0),
                held: true,
            },
            FRAME,
        );
        end += work;
        p.batch_end(source, end, FRAME);
        period(p, source)
    };
    for source in 2..200 {
        let work = 10 * MS + if source % 2 == 0 { 2 * MS } else { -2 * MS };
        let guess = feed(&mut p, source, work);
        assert!(source < 100 || (guess - 10 * MS).abs() < MS / 5, "{guess}");
    }
    // One long batch changes the average a little.
    assert!(feed(&mut p, 200, 30 * MS) < 12 * MS);
    for source in 201..300 {
        let work = 10 * MS + (source as i64 - 200) * MS / 10;
        let guess = feed(&mut p, source, work);
        assert!(source < 230 || guess == work, "{guess} for {work}");
    }
}

#[test]
fn time_at_the_games_own_limit_leaves_no_queue_behind() {
    // First the game needs 30 ms for a frame and the GPU waits for it.
    let game = Game {
        cpu: |n| if n < 1500 { 30 * MS } else { 6 * MS },
        gpu: |n| if n < 1500 { 5 * MS } else { 12 * MS },
        lag: 1,
        ..PLAIN
    };
    // The first frames also have to learn that the game got faster.
    let result = play(&game, 1560, 1510);
    assert!(result.delay < 20_500, "{result:?}");
}
