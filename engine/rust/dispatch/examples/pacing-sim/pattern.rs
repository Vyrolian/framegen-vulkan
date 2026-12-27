// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! Classify gaps within 25 µs of the fastest refresh as short, the rest as long.
//! A gap above four refresh periods or impossibly early breaks the sequence.

pub(super) fn short(gap: u64, period: u64) -> bool {
    gap.abs_diff(period) <= 25_000
}

/// Compare at the original ordinal first. Also expose a possible one-flip
/// phase difference without silently moving the prediction into alignment.
pub(super) fn compare(observed: &[u64], predicted: &[u64], period: u64) {
    let gaps = |times: &[u64]| {
        times
            .windows(2)
            .map(|w| short(w[1] - w[0], period))
            .collect::<Vec<_>>()
    };
    let seen = gaps(observed);
    let model = gaps(predicted);
    let matching = |a: &[bool], b: &[bool]| a.iter().zip(b).filter(|(x, y)| x == y).count();
    println!("Short/long matches at the same ordinal {}/{}, model delayed one flip {}/{}, advanced one flip {}/{}",
        matching(&seen,&model), seen.len(), matching(&seen[1..],&model),seen.len()-1,
        matching(&seen,&model[1..]), seen.len()-1);
}

pub(super) fn detect(shown: &[u64], period: u64) -> String {
    if period == 0 {
        return "-".into();
    }
    let gaps: Vec<_> = shown
        .windows(2)
        .map(|w| {
            let gap = w[1].checked_sub(w[0])?;
            if short(gap, period) {
                Some(true)
            } else if gap > period && gap <= period.saturating_mul(4) {
                Some(false)
            } else {
                None
            }
        })
        .collect();
    let mut cycles = Vec::new();
    for size in 2..=16 {
        let mut longest = 0;
        for run in gaps.split(Option::is_none) {
            // A match at distance size extends the repeating run by one gap.
            let mut matched = 0;
            let mut primitive = false;
            for pair in run.windows(size + 1) {
                if pair[0] != pair[size] {
                    matched = 0;
                    continue;
                }
                matched += 1;
                let len = matched + size;
                // Exclude constant runs and multiples of a shorter motif.
                if matched == 2 * size {
                    primitive =
                        !(1..size).any(|p| size % p == 0 && pair[..size - p] == pair[p..size]);
                }
                if matched >= 2 * size && primitive {
                    longest = longest.max(len);
                }
            }
        }
        if longest > 0 {
            cycles.push((longest, size));
        }
    }
    if cycles.is_empty() {
        return "-".into();
    }
    cycles.sort_by_key(|&(len, _)| std::cmp::Reverse(len));
    cycles
        .iter()
        .take(2)
        .map(|(len, width)| format!("{width}x{}", len / width))
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    const PERIOD: u64 = 5_882_353;

    fn shown(motif: &[u64], repeats: usize) -> Vec<u64> {
        let mut times = vec![0];
        for gap in motif.repeat(repeats) {
            times.push(times.last().unwrap() + gap);
        }
        times
    }

    #[test]
    fn finds_shortest_period_of_longest_run() {
        let (s, l) = (PERIOD + 25_000, 8_100_000);
        assert_eq!(detect(&shown(&[s, s, l, l, l, l, l], 18), PERIOD), "7x18");
        assert_eq!(detect(&shown(&[s, s, s, l, s, l, l, l], 3), PERIOD), "8x3");
    }

    #[test]
    fn requires_both_lengths_and_three_uninterrupted_repeats() {
        let (s, l) = (PERIOD, 8_100_000);
        assert_eq!(detect(&shown(&[s], 48), PERIOD), "-");
        assert_eq!(detect(&shown(&[l], 48), PERIOD), "-");
        assert_eq!(detect(&shown(&[s, l, s, l, 800_000_000], 5), PERIOD), "-");
        assert_eq!(detect(&shown(&[s, l], 10), 0), "-");
    }
}
