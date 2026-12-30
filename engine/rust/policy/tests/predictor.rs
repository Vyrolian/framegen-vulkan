// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
use fgvk_policy::predictor::*;

const MS: i64 = 1_000_000;
/// The cap is 120 FPS.
const FRAME: i64 = 8_333_333;

/// The game went on at the end that the prediction assumed.
const ON_TIME: Option<After> = Some(After {
    offset: 0,
    length: FRAME,
});

/// Nanoseconds for each frame.
type Load = fn(usize) -> i64;

/// A game whose next frame starts when the present `lag` older than its latest
/// one is finished and released. Times are in nanoseconds.
struct Game {
    lag: usize,
    /// From the start of a frame to the earliest start of the next one.
    own: i64,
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
    /// Before the hand-over it waits for the batch before, and then works for
    /// this long.
    after_gpu: Option<i64>,
    /// How much longer that work takes in each frame.
    uneven: Load,
    /// The cap lets a frame start so long after the start of the one before.
    cap: i64,
    /// A limiter of the game's own lets it hand a frame over so long after the
    /// one before. Zero without one.
    limit: Load,
    /// That limiter keeps a schedule: shorter frames follow a late one.
    schedule: bool,
}

const PLAIN: Game = Game {
    lag: 0,
    own: MS,
    cpu: |_| 6 * MS,
    gpu: |_| 12 * MS,
    early: &[],
    signals: true,
    room: i64::MAX,
    wake: 0,
    unseen: usize::MAX,
    after_gpu: None,
    uneven: |_| 0,
    cap: 0,
    limit: |_| 0,
    schedule: false,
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
    /// The largest change from the time between two ends to the next one.
    change: i64,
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

/// When a frame started, how the prediction saw that, and what it slept for.
type Start = (i64, Option<After>, Slept);

/// The game comes to its wait for this present at `own`. It sleeps until the
/// deadline of the cap and the hold, which every batch end in the meantime
/// corrects.
fn wait(
    game: &Game,
    predictor: &mut Predictor,
    ends: &mut Ends,
    (own, deadline): (i64, i64),
    present: u64,
) -> Start {
    while ends.report(predictor, own).is_some() {}
    let (mut now, mut slept) = (own, Slept::Not);
    loop {
        let hold = predictor.release(present + 1);
        let at = hold.map_or(deadline, |p| p.release.max(deadline));
        if at <= now {
            let late = slept != Slept::Not;
            let start = now + if late { game.wake } else { 0 };
            return (start, hold.and_then(|p| p.after(start)), slept);
        }
        slept = if at > deadline {
            Slept::Prediction
        } else {
            Slept::Deadline
        };
        now = ends.report(predictor, at).unwrap_or(at);
    }
}

/// Start the next frame, unless the game comes to its wait only after `until`.
fn start(
    game: &Game,
    predictor: &mut Predictor,
    ends: &mut Ends,
    starts: &mut Vec<Start>,
    until: i64,
) -> bool {
    let k = starts.len();
    let after = starts[k - 1].0 + game.own;
    let deadline = starts[k - 1].0 + game.cap;
    let awaited = k.checked_sub(1 + game.lag);
    let finished = awaited.map_or(Some(0), |i| ends.at.get(i).copied());
    let Some(own) = finished.map(|end| after.max(end)).filter(|&t| t <= until) else {
        return false;
    };
    starts.push(awaited.map_or((own, None, Slept::Not), |i| {
        wait(game, predictor, ends, (own, deadline), i as u64)
    }));
    true
}

fn play(game: &Game, frames: usize, skip: usize) -> Result {
    let mut predictor = Predictor::new(FRAME);
    let mut ends = Ends {
        at: Vec::new(),
        next: 0,
        unseen: game.unseen,
    };
    let (mut starts, mut hands): (Vec<Start>, _) = (vec![(0, None, Slept::Not)], Vec::new());
    let (mut free, mut due) = (0, 0);
    let (mut idle, mut delay, mut longest) = (0, 0, 0);
    for n in 0..frames {
        if starts.len() == n {
            start(game, &mut predictor, &mut ends, &mut starts, i64::MAX);
        }
        let began = starts[n].0;
        let mut ready = (began + (game.cpu)(n)).max(hands.last().map_or(0, |h| h + 1));
        if let (Some(work), Some(&end)) = (game.after_gpu, ends.at.last()) {
            ready = ready.max(end) + work + (game.uneven)(n);
        }
        let limit = (game.limit)(n);
        if limit > 0 {
            due += limit;
            if !game.schedule || ready > due + 4 * limit {
                due = due.max(ready);
            }
            ready = ready.max(due) + noise(n * 13 + 5, MS / 10);
        }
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
        // A game that waits for an older present starts the next frames before
        // it hands this one over.
        while start(game, &mut predictor, &mut ends, &mut starts, at) {}
        submit(at, left, &mut free);
        if !game.signals {
            (first, dry) = (ready, 0);
        }
        let end = free;
        if n >= skip {
            delay += end - began;
            longest = longest.max(end - began);
        }
        // The renderer cannot know which start belongs to this source. It
        // takes what it saw between the two presents.
        let before = hands.last().map_or(0, |&h| h);
        let between = |s: &&Start| s.0 > before && s.0 <= at;
        let latest = starts.iter().rev().find(between);
        let after = latest.and_then(|s| s.1);
        let slept = starts.iter().filter(between).map(|s| s.2).max();
        predictor.arrival(
            Arrival {
                source: n as u64,
                ready,
                first,
                dry,
                after,
                slept: slept.unwrap_or_default(),
            },
            FRAME.max(game.cap),
        );
        while ends.report(&mut predictor, at).is_some() {}
        hands.push(at);
        ends.at.push(end);
    }
    let count = (frames - skip) as i64;
    let gap = |n: usize| ends.at[n] - ends.at[n - 1];
    let changes = (skip + 1..frames).map(|n| (gap(n) - gap(n - 1)).abs());
    Result {
        frame: (ends.at[frames - 1] - ends.at[skip - 1]) / count / 1000,
        delay: delay / count / 1000,
        longest: longest / 1000,
        idle: idle / count / 1000,
        change: changes.max().unwrap_or(0) / 1000,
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

#[test]
fn a_long_batch_every_few_frames_does_not_stop_the_game() {
    for (every, long) in [(3, 5), (4, 4), (4, 8), (5, 8)] {
        for lag in 3..=4 {
            for own in 11..=13 {
                let gpu: Load = match (every, long) {
                    (3, _) => |n| if n % 3 == 0 { 18 * MS } else { 12 * MS },
                    (4, 4) => |n| if n % 4 == 0 { 17 * MS } else { 13 * MS },
                    (4, _) => |n| if n % 4 == 0 { 20 * MS } else { 12 * MS },
                    _ => |n| if n % 5 == 0 { 20 * MS } else { 12 * MS },
                };
                let game = Game {
                    lag,
                    own: own * MS,
                    cpu: |_| 26 * MS,
                    gpu,
                    ..PLAIN
                };
                let result = play(&game, 1500, 900);
                assert!(result.idle < 1000, "{every} {long} {lag} {own}: {result:?}");
            }
        }
    }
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
            after: ON_TIME,
            slept: Slept::Prediction,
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
fn a_game_that_is_frames_ahead_follows_a_jump_of_the_load_at_once() {
    // It starts a frame while the GPU still has two or three before it.
    let ahead = Game {
        lag: 3,
        cpu: |n| 24 * MS + noise(n, MS / 2),
        ..PLAIN
    };
    let steady = play(
        &Game {
            gpu: |_| 14 * MS,
            ..ahead
        },
        1500,
        900,
    );
    let jumps = Game {
        gpu: |n| {
            if (n / 100).is_multiple_of(2) {
                9 * MS
            } else {
                14 * MS
            }
        },
        ..ahead
    };
    // The game holds its first frames only with the next present, so the
    // GPU's work grows for about seven.
    let result = play(&jumps, 1130, 1110);
    assert!(result.delay < steady.delay + 1500, "{result:?}, {steady:?}");
}

#[test]
fn nothing_is_known_about_the_time_in_a_long_pause() {
    let mut p = Predictor::new(FRAME);
    let mut end = 1_000 * MS;
    for source in 1..40 {
        p.batch_end(source, end, FRAME);
        end += 12 * MS;
    }
    let length = period(&p, 39);
    // Eight ends that nobody saw are spread evenly, one more is a pause.
    p.batch_end(39 + 9, end + 9 * 2 * MS, FRAME);
    assert_eq!(period(&p, 48), length);
    p.batch_end(48 + 8, end + 9 * 2 * MS + 8 * 2 * MS, FRAME);
    assert!(period(&p, 56) < length);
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
    // The driver can hold more frames than that.
    assert_eq!(release(&p, 15), Some(end + 3 * FRAME));
    assert_eq!(release(&p, 1_000), Some(end + 3 * FRAME));
    // The game can wait for an older present than the last finished one.
    assert_eq!(release(&p, 7), Some(end - 4 * FRAME));
    assert_eq!(release(&p, 6), None);
    // Without a cap or for an old batch nothing changes.
    p.batch_end(12, 2_000 * MS, 0);
    p.batch_end(10, 2_000 * MS, FRAME);
    assert_eq!(release(&p, 11), Some(end));
}

#[test]
fn a_clipped_hold_cannot_teach_the_game_to_wait_for_unobserved_batches() {
    let frame = 11_764_706;
    for end_first in [false, true] {
        let mut p = Predictor::new(frame);
        p.batch_end(4, 4 * frame, frame);
        let limit = p.release(8).unwrap();
        assert!(limit.after(limit.end).is_some());
        assert!(p.release(9).unwrap().after(limit.end).is_none());
        // The worker gets no fresh observation for 53 batches. The game
        // resumes on its cap just before the worker observes end 57.
        let hold = p.release(58).unwrap();
        assert_eq!(hold.release, limit.release);
        let end = 57 * frame;
        let arrival = Arrival {
            source: 58,
            ready: end + 3 * MS,
            first: end + 2 * MS,
            dry: 0,
            after: hold.after(end - MS),
            slept: Slept::Deadline,
        };
        if end_first {
            p.batch_end(57, end, frame);
        }
        p.arrival(arrival, frame);
        if !end_first {
            p.batch_end(57, end, frame);
        }
        let fresh = p.release(59).unwrap();
        assert_eq!(fresh.release, end + frame);
        assert!(fresh.after(fresh.end).is_some());
    }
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
                    after: ON_TIME,
                    slept: Slept::Prediction,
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
    // game slept for, and where the release moves.
    for (first, dry, slept, moves) in [
        (end - MS, 0, Slept::Prediction, 1),
        (end - MS, end - MS / 2, Slept::Prediction, 1),
        (end - MS, 0, Slept::Not, 1),
        (end - MS, 0, Slept::Deadline, 1),
        (end + MS, 0, Slept::Prediction, -1),
        (end - 5 * MS, end + MS, Slept::Prediction, -1),
        (end + MS, 0, Slept::Not, 0),
        (end + MS, 0, Slept::Deadline, 0),
        (end - 5 * MS, end + MS, Slept::Not, 0),
    ] {
        let mut p = Predictor::new(FRAME);
        p.batch_end(1, end, FRAME);
        let arrival = Arrival {
            source: 2,
            ready: end,
            first,
            dry,
            after: ON_TIME,
            slept,
        };
        p.arrival(arrival, FRAME);
        let next = p.release(2).unwrap();
        assert_eq!((next.release - next.end).signum(), moves, "{arrival:?}");
    }
}

#[test]
fn a_hold_counts_for_the_source_that_comes_next_too() {
    let end = 1_000 * MS;
    // What the game slept for at the two sources before one that finds the GPU
    // idle.
    let (not, held) = (Slept::Not, Slept::Prediction);
    for (slept, moves) in [
        ([not, not], 0),
        ([not, Slept::Deadline], 0),
        ([not, held], -1),
        ([held, not], 0),
    ] {
        let mut p = Predictor::new(FRAME);
        p.batch_end(1, end - 2 * FRAME, FRAME);
        let source = |source, slept, after| Arrival {
            source,
            ready: end,
            first: end + MS,
            dry: 0,
            after,
            slept,
        };
        p.arrival(source(2, slept[0], None), FRAME);
        p.batch_end(2, end - FRAME, FRAME);
        p.arrival(source(3, slept[1], None), FRAME);
        p.batch_end(3, end, FRAME);
        p.arrival(source(4, not, ON_TIME), FRAME);
        let next = p.release(4).unwrap();
        assert_eq!((next.release - next.end).signum(), moves, "{slept:?}");
    }
}

#[test]
fn a_wrong_first_source_is_soon_forgotten() {
    let mut p = Predictor::new(FRAME);
    let mut end = 1_000 * MS;
    p.batch_end(1, end, FRAME);
    for source in 2..12 {
        // Only the first one comes 10 ms before the GPU is free.
        let early = if source == 2 { 10 * MS } else { 0 };
        p.arrival(
            Arrival {
                source,
                ready: end - early,
                first: end - early,
                dry: 0,
                after: ON_TIME,
                slept: Slept::Prediction,
            },
            FRAME,
        );
        end += FRAME;
        p.batch_end(source, end, FRAME);
    }
    // An average of ten leaves 1 ms, and a sixteenth for each leaves 5. The
    // margin has risen by 3, because the GPU always had work.
    let next = p.release(12).unwrap();
    let left = next.release - next.end;
    assert!((0..5 * MS).contains(&left), "{left}");
}

/// Sources in a row on a GPU that takes 20 ms for each. All are ready when the
/// batch before them ends. `source` tells how the game went on before it and
/// whether its first work found the GPU idle. Returns from the last end to the
/// release of the next one, and the length of a batch.
fn ready_in_time(
    p: &mut Predictor,
    sources: std::ops::Range<u64>,
    source: impl Fn(u64) -> (After, bool),
) -> (i64, i64) {
    let end = |n: u64| (1_000 + 20 * n as i64) * MS;
    if sources.start == 1 {
        p.batch_end(0, end(0), FRAME);
    }
    let last = sources.end - 1;
    for n in sources {
        let (after, idle) = source(n);
        let ready = end(n - 1);
        p.arrival(
            Arrival {
                source: n,
                ready,
                first: if idle { ready + 1 } else { ready - MS },
                dry: 0,
                after: Some(after),
                slept: Slept::Prediction,
            },
            FRAME,
        );
        p.batch_end(n, end(n), FRAME);
    }
    let next = p.release(last + 1).unwrap();
    (next.release - end(last), next.length)
}

#[test]
fn the_first_sources_count_at_once() {
    let late = |_| {
        (
            After {
                offset: 10 * MS,
                length: FRAME,
            },
            false,
        )
    };
    for sources in 1..=3 {
        let mut p = Predictor::new(FRAME);
        let (release, _) = ready_in_time(&mut p, 1..sources + 1, late);
        assert!(
            (0..MS / 50).contains(&(release - 10 * MS)),
            "{sources}: {release}"
        );
    }
}

#[test]
fn it_finds_how_many_batches_lie_between_from_16_sources() {
    // The game goes on one batch after the end that the prediction assumed,
    // however long that prediction thought a batch would be.
    let one_later = |n: u64| {
        let length = if n.is_multiple_of(2) { 8 * MS } else { 12 * MS };
        (
            After {
                offset: length,
                length,
            },
            false,
        )
    };
    let mut p = Predictor::new(FRAME);
    let (release, length) = ready_in_time(&mut p, 1..16, one_later);
    assert!((release - 10 * MS).abs() < 2 * MS, "{release}");
    assert_eq!(length, 20 * MS);
    let (release, _) = ready_in_time(&mut p, 16..40, one_later);
    assert!((release - length).abs() < 2 * MS, "{release}");
}

#[test]
fn an_uneven_time_leaves_no_early_release_behind() {
    // Everything comes too late for a while, by very different times.
    let uneven = |n: u64| {
        let offset = if n.is_multiple_of(2) { 8 * MS } else { -8 * MS };
        (
            After {
                offset,
                length: FRAME,
            },
            true,
        )
    };
    let mut p = Predictor::new(FRAME);
    let (release, _) = ready_in_time(&mut p, 1..60, uneven);
    assert!(release < -10 * MS, "{release}");
    let even = |_| {
        (
            After {
                offset: 0,
                length: FRAME,
            },
            false,
        )
    };
    let (release, _) = ready_in_time(&mut p, 60..160, even);
    assert!(release > -MS, "{release}");
}

/// Sources that go on `offset` after the end and arrive exactly at one. All of
/// them find the GPU idle, so only the limit keeps the margin from falling.
fn idle_after(offset: i64) -> impl Fn(u64) -> (After, bool) {
    move |_| {
        let length = FRAME;
        (After { offset, length }, true)
    }
}

#[test]
fn a_short_slow_stretch_is_soon_forgotten() {
    let mut p = Predictor::new(FRAME);
    let (usual, _) = ready_in_time(&mut p, 1..60, idle_after(0));
    // Twelve sources are 8 ms late, whatever the release.
    let (slow, _) = ready_in_time(&mut p, 60..72, idle_after(-8 * MS));
    assert!(slow < usual - 6 * MS, "{slow}");
    let (after, _) = ready_in_time(&mut p, 72..92, idle_after(0));
    assert!(after > usual - 4 * MS, "{after}");
    let (after, _) = ready_in_time(&mut p, 92..112, idle_after(0));
    assert!(after > usual - 3 * MS / 2, "{after}");
}

#[test]
fn a_game_that_waits_for_the_gpu_itself_does_not_stay_early() {
    // A slow stretch asks for early releases.
    let mut p = Predictor::new(FRAME);
    let slow = |n: u64| {
        let (offset, length) = (
            if n.is_multiple_of(2) {
                -7 * MS
            } else {
                -9 * MS
            },
            FRAME,
        );
        (After { offset, length }, true)
    };
    let (mut release, _) = ready_in_time(&mut p, 1..60, slow);
    assert!(release < -9 * MS, "{release}");
    // After it the hand-over always comes when the batch before ends, however
    // late the game went on: 10 ms before that end, or at the release.
    let mut early = 0;
    while release < 0 && early < 500 {
        let (offset, length) = (release.max(-10 * MS), FRAME);
        let source = 60 + early;
        let even = |_| (After { offset, length }, false);
        (release, _) = ready_in_time(&mut p, source..source + 1, even);
        early += 1;
    }
    assert!(early < 100, "{early}, {release}");
}

/// The GPU is idle for `work` in every frame, whatever the release.
fn own_wait(work: i64) -> Game {
    Game {
        lag: 2,
        // On average 8 and 14 ms.
        cpu: |n| 15 * MS / 2 + noise(n, MS),
        gpu: |n| 27 * MS / 2 + noise(n + 7, MS),
        after_gpu: Some(work),
        ..PLAIN
    }
}

#[test]
fn a_game_that_works_on_after_its_own_wait_for_the_gpu_still_starts_late() {
    for work in [MS / 2, MS, 3 * MS] {
        let result = play(&own_wait(work), 3000, 1000);
        // It cannot be faster than both together, nor start later than the
        // 8 ms that it needs before its wait.
        let least = (14 * MS + work) / 1000;
        assert!(result.frame < least + 200, "{work}: {result:?}");
        assert!(result.delay < least + 8000 + 3500, "{work}: {result:?}");
    }
}

#[test]
fn uneven_work_after_the_games_own_wait_does_not_end_the_search() {
    // The sum of four even ones comes close to a normal distribution, here
    // with a standard deviation of 0.6 ms.
    let normal: Load = |n| (0..4).map(|i| noise(4 * n + i, MS)).sum();
    // Every 33rd frame takes 2 to 6 ms longer.
    let slow: Load = |n| match n % 33 {
        0 => 2 * MS + noise(n, 4 * MS),
        _ => noise(n, MS),
    };
    for (work, uneven) in [(0, normal), (2 * MS, normal), (MS, slow), (3 * MS, slow)] {
        let game = Game {
            uneven,
            ..own_wait(work)
        };
        let result = play(&game, 6000, 3000);
        let longer: i64 = (3000..6000).map(uneven).sum::<i64>() / 3000;
        let least = (14 * MS + work + longer) / 1000;
        assert!(result.frame < least + 200, "{work}: {result:?}");
        // Without a hold it is over 20 ms more.
        assert!(result.delay < least + 8000 + 5000, "{work}: {result:?}");
    }
}

#[test]
fn chance_does_not_end_the_search_of_an_uneven_game() {
    // Each start of the game must work, not only most of them. The noise has
    // a standard deviation of 0.9 ms.
    thread_local!(static START: std::cell::Cell<usize> = const { std::cell::Cell::new(0) });
    let uneven: Load = |n| {
        let n = 4 * (n + 1000 * START.get());
        (0..4).map(|i| noise(n + i, 3 * MS / 2)).sum()
    };
    for start in 0..40 {
        START.set(start);
        let game = Game {
            uneven,
            ..own_wait(3 * MS)
        };
        let result = play(&game, 1000, 600);
        let longer: i64 = (600..1000).map(uneven).sum::<i64>() / 400;
        let least = (14 * MS + 3 * MS + longer) / 1000;
        assert!(result.frame < least + 200, "{start}: {result:?}");
        // It needs 8 ms before its wait. Without a hold it is 20 ms more.
        assert!(result.delay < least + 8000 + 8000, "{start}: {result:?}");
    }
}

#[test]
fn a_game_that_is_slow_itself_loses_no_speed_to_the_search() {
    // One frame after the other, 8 ms on the CPU and 14 ms on the GPU, which
    // is idle in the meantime. Each later start makes the frame later.
    let game = Game {
        lag: 0,
        ..own_wait(0)
    };
    let result = play(&game, 3000, 100);
    assert!(result.frame < 22_000 + 100, "{result:?}");
}

#[test]
fn a_load_that_gets_light_does_not_slow_the_game_down() {
    // Two threads that need 13 ms each for a frame. The GPU needs 15 ms and
    // then only 4, so that the game itself is the limit. The search after that
    // must not begin with the times of the old load.
    for lag in 2..=4 {
        let game = Game {
            lag,
            own: 13 * MS,
            cpu: |n| 26 * MS + noise(n, MS / 2),
            gpu: |n| if n < 200 { 15 * MS } else { 4 * MS },
            ..PLAIN
        };
        let result = play(&game, 400, 210);
        // One trial of a later release may fail, which costs 10 ms at most.
        assert!(result.frame < 13_000 + 10_000 / 190, "{lag}: {result:?}");
        assert!(result.change < 3000, "{lag}: {result:?}");
    }
}

#[test]
fn a_release_that_was_found_is_not_kept_for_another_load() {
    // The GPU needs 20 ms and then only 10. The search must not take the time
    // that its own release costs then for what is usual in this game.
    for (lag, work) in [(2, MS), (3, MS), (2, 3 * MS), (3, 3 * MS)] {
        let game = Game {
            lag,
            own: 8 * MS,
            cpu: |n| 14 * MS + noise(n, MS / 2),
            gpu: |n| if n < 300 { 20 * MS } else { 10 * MS },
            after_gpu: Some(work),
            ..PLAIN
        };
        let result = play(&game, 700, 310);
        let least = (10 * MS + work) / 1000;
        assert!(result.frame < least + 500, "{lag}, {work}: {result:?}");
    }
}

#[test]
fn a_search_that_failed_begins_again_with_more_work_for_the_gpu() {
    // For half a minute the game itself is the limit, so that every search
    // finds nothing and the next one waits longer. Then the GPU is the limit.
    for work in [MS, 3 * MS] {
        let game = Game {
            lag: 3,
            own: 8 * MS,
            cpu: |n| 14 * MS + noise(n, MS / 2),
            gpu: |n| if n < 4000 { 4 * MS } else { 20 * MS } + noise(n + 7, MS / 2),
            after_gpu: Some(work),
            ..PLAIN
        };
        let result = play(&game, 5000, 4300);
        // Without a hold it is over 80 ms.
        let least = (20 * MS + work + 14 * MS) / 1000;
        assert!(result.delay < least + 4000, "{work}: {result:?}");
    }
}

#[test]
fn a_cap_is_not_taken_for_a_wait_of_the_game() {
    // The GPU is idle for a part of each frame, because the cap holds the
    // game. No later release may be tried because of that.
    for (work, cap) in [(MS / 2, 20 * MS), (3 * MS, 20 * MS), (MS, 33 * MS)] {
        let uneven = Game {
            cap,
            ..own_wait(work)
        };
        let result = play(&uneven, 3000, 200);
        assert!(result.frame < cap / 1000 + 10, "{work}: {result:?}");
        // Nothing but the noise of the game's own work.
        assert!(result.change < 3000, "{work}: {result:?}");
    }
}

/// A limiter of the game's own at 100 FPS, not the GPU, holds the game back.
/// Every second frame is more work for the GPU.
fn limited(schedule: bool, lag: usize, gpu: Load) -> Game {
    Game {
        lag,
        own: 11 * MS / 2,
        cpu: |n| 11 * MS / 2 + noise(n * 3 + 1, MS / 5),
        gpu,
        limit: |_| 10 * MS,
        schedule,
        ..PLAIN
    }
}

fn longer(n: usize) -> i64 {
    if n.is_multiple_of(2) {
        noise(n * 7 + 3, 9 * MS / 2)
    } else {
        0
    }
}

#[test]
fn a_game_with_its_own_limiter_loses_no_speed() {
    let loads: [Load; 3] = [
        |n| 5 * MS + longer(n),
        |n| 6 * MS + longer(n),
        |n| 7 * MS + longer(n),
    ];
    for gpu in loads {
        for (schedule, lag) in [(false, 1), (false, 2), (false, 3), (true, 2), (true, 3)] {
            let result = play(&limited(schedule, lag, gpu), 4000, 500);
            let case = format!("{} ns, {schedule}, {lag} older: {result:?}", gpu(1));
            assert!(result.frame <= 10_020 && result.delay < 18_300, "{case}");
        }
    }
}

#[test]
fn a_limiter_that_goes_away_does_not_hold_the_game_to_its_old_beat() {
    for lag in 1..=3 {
        let game = |limit| Game {
            lag,
            own: 13 * MS / 2,
            cpu: |n| 13 * MS / 2 + noise(n * 3 + 1, MS / 5),
            gpu: |n| 17 * MS / 2 + longer(n) / 5,
            limit,
            schedule: true,
            ..PLAIN
        };
        let free = play(&game(|_| 0), 1000, 500);
        let result = play(&game(|n| if n < 500 { 31 * MS / 2 } else { 0 }), 1000, 550);
        let case = format!("{lag} older: {result:?}, always free: {free:?}");
        assert!(result.frame <= free.frame + 200, "{case}");
    }
}

#[test]
fn a_game_that_catches_up_after_a_probe_stays_held() {
    for lag in 1..=3 {
        let game = Game {
            lag,
            own: 12 * MS,
            cpu: |n| 12 * MS + noise(n * 3 + 1, MS / 5),
            gpu: |n| 10 * MS + noise(n * 7 + 3, MS),
            limit: |_| 33 * MS / 2,
            schedule: true,
            ..PLAIN
        };
        let result = play(&game, 4000, 1000);
        assert!(result.delay < 26_000, "{lag} older: {result:?}");
    }
}

#[test]
fn a_very_large_jump_leaves_the_margin_in_its_range() {
    // A low cap allows offsets that are far longer than a batch. Then the
    // latest sources can all need more than the margin may reach.
    let frame = 200 * MS;
    let end = |n: u64| (1_000 + 5 * n as i64) * MS;
    let mut p = Predictor::new(frame);
    p.batch_end(0, end(0), frame);
    for source in 1..120 {
        let offset = if source < 60 { -3 * frame } else { 3 * frame };
        let ready = end(source - 1);
        p.arrival(
            Arrival {
                source,
                ready,
                first: ready - MS,
                dry: 0,
                after: Some(After { offset, length: MS }),
                slept: Slept::Prediction,
            },
            frame,
        );
        p.batch_end(source, end(source), frame);
        let hold = p.release(source + 1).unwrap();
        assert!((hold.release - hold.end).abs() <= 7 * frame);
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
                after: ON_TIME,
                slept: Slept::Prediction,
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
