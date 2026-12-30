// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
use fgvk_policy::{
    latency::Release,
    predictor::{Arrival, Predictor, Slept},
    steady::Steady,
    tuning::{Rule, Rules, Tuning},
    Time,
};

#[test]
fn bounds_and_factory_values_are_shared_by_the_reader() {
    let mut keys = std::collections::BTreeSet::new();
    for &rule in Rule::ALL {
        let (key, min, max, default) = rule.spec();
        assert!(keys.insert(key));
        for n in [
            -1,
            0,
            i64::from(min),
            i64::from(max),
            i64::from(max) + 1,
            256,
        ] {
            let tuned = Tuning::read(|_| None, |k| (k == key).then_some(n));
            let expected = if (i64::from(min)..=i64::from(max)).contains(&n) {
                n as u8
            } else {
                default
            };
            assert_eq!(tuned.rules[rule], expected, "{key}");
        }
    }
}

#[test]
fn outlier_and_missing_timestamp_rules_can_be_disabled() {
    for active in [true, false] {
        let mut t = Tuning::default();
        if !active {
            t.rules.set(Rule::HitchFilter, 0);
            t.rules.set(Rule::Fallback, 0);
        }
        let mut s = Steady::configured(t);
        let at = |ms| Time::from_ns(ms * 1_000_000u64);
        for ms in [0, 16, 32, 48, 112] {
            s.finished(at(ms));
        }
        assert_eq!(
            s.usual(),
            Some(if active { 16_000_000 } else { 28_000_000 })
        );
        for i in 0..5 {
            s.observe_first(4, at(120 + i * 8), None, None);
        }
        assert_eq!(s.usual(), Some(if active { 8_000_000 } else { 28_000_000 }));
    }
}

#[test]
fn release_off_and_cap_margin_work_without_prediction() {
    let mut release = Release::default();
    let mut rules = Rules::default();
    rules.set(Rule::Margin, 20);
    assert_eq!(
        release.tuned(true, 10_000_000, 12_500_000, &rules),
        1_000_000
    );
    rules.set(Rule::Response, 0);
    assert_eq!(release.tuned(true, 10_000_000, 12_500_000, &rules), 0);
    for response in 1..=32 {
        rules.set(Rule::Response, response);
        for jitter in [0, 8] {
            rules.set(Rule::Jitter, jitter);
            for lead in [-100_000_000, 500_000_000, 0] {
                assert!((0..=30_000_000).contains(&release.tuned(true, lead, 10_000_000, &rules)));
            }
        }
    }
}

#[test]
fn prediction_can_use_the_latest_duration_the_mean_or_neither() {
    for mode in 0..=3 {
        let mut rules = Rules::default();
        rules.set(Rule::Prediction, mode);
        rules.set(Rule::GpuHistory, 2);
        let mut predictor = Predictor::configured(10_000_000, rules);
        predictor.batch_end(1, 10_000_000, 10_000_000);
        predictor.arrival(
            Arrival {
                source: 2,
                first: 9_000_000,
                ready: 9_000_000,
                dry: 0,
                after: None,
                slept: Slept::Not,
            },
            10_000_000,
        );
        predictor.batch_end(2, 24_000_000, 10_000_000);
        let predicted = predictor.release(3).map(|p| p.length);
        assert_eq!(
            predicted,
            match mode {
                0 => None,
                2 => Some(14_000_000),
                _ => Some(12_000_000),
            }
        );
    }
}
