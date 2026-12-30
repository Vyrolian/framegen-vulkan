//! The UI only supplies labels and units. Ranges and defaults come from policy.
use crate::tuning::{
    Rule::{self, *},
    Rules,
};
use egui::{ComboBox, Ui};

fn description(rule: Rule) -> (&'static str, &'static str) {
    match rule {
        HitchFilter => ("Outlier threshold", "At 2×, a 12 ms median keeps samples up to 24 ms. Longer samples are excluded from the average. Frame intervals and present times are filtered separately. Off includes all samples."),
        Fallback => ("Missing timestamps", "After this many intervals without GPU timing, a faster game can correct a stale estimate. Off keeps the last measured rate."),
        Smooth => ("Early frame smoothing", "Hold early frames to absorb small timing changes. Off uses even spacing across the available time."),
        PerImage => ("Later image allowance", "When the first image is early at fixed 3×–5×, FGVK calculates extra time per gap for the remaining images to finish. 100% uses the full adjustment, 50% uses half and Off adds none."),
        CenterStrength => ("Midpoint strength", "Scale the measured difference between real and generated presentation times. The correction stays within its limit."),
        CenterLimit => ("Midpoint limit", "Maximum shift of a generated frame as a fraction of the output interval. The default is 1/16."),
        Response => ("Release adjustment", "Correct this fraction of the timing error per frame. Off keeps the cap and skips the adaptive delay."),
        Margin => ("Release margin", "How far ahead of the cap deadline the game should reach present, before the jitter allowance."),
        Jitter => ("Jitter allowance", "Add this many times the measured frame-to-frame change to the margin."),
        JitterHistory => ("Jitter response", "Weight of the newest change in the release margin estimate."),
        Prediction => ("GPU prediction", "When FGVK handles the wait, use GPU timing to choose when to release the game. Auto picks the more accurate of the latest duration and moving average."),
        GpuHistory => ("GPU response", "Weight of each new GPU duration and its prediction error in the moving averages."),
        IdleShare => ("GPU idle target", "Aim for one GPU starvation event in this many frames. A larger denominator favors keeping the GPU busy."),
        SpreadFloor => ("Minimum variation", "Minimum variation used when adjusting the GPU prediction margin."),
        OwnWait => ("Learn game waits", "Adapt to games that wait for GPU work before handing over a frame."),
        ReflexLimit => ("FGVK driver cap", "Apply FGVK’s additional Reflex cap with exact game markers. Off preserves the game’s own request. Output timing still follows the target."),
        Cutoff => ("Normal wake cutoff", "How late a game can wake and still use the current slot, before any adaptive allowance. Off requires an on-time wake."),
        LeadGain => ("Early release strength", "Use this share of the measured simulation delay when shortening a long hold."),
        GraceGain => ("Late wake allowance", "Use this share of the extra time left for a slightly late wake."),
        EvenSamples => ("Even interpolation", "When simulation follows the target clock, evenly space the motion between two real frames. Off uses measured sample positions."),
        Multiplier => ("Game rate divisor", "Without exact simulation markers, Auto finds a multiplier. A fixed choice sets the desired game cap to target divided by that number. Lower game limits still apply."),
        Raise => ("Slow windows before raising", "How many consecutive slow measurement windows trigger a higher multiplier."),
        Probe => ("Try a faster game rate", "After this long at a stable rate, test a lower multiplier. Off stops these tests."),
        Ignore => ("Slow intervals ignored", "Exclude the slowest intervals from each 16-frame multiplier search window."),
        Gain => ("Required FPS gain", "Reject a higher multiplier when it repeatedly delivers less than this share of its expected gain."),
        Tolerance => ("Cap tolerance", "Allow this much difference from the expected rate when testing a multiplier and recognizing a stable cap."),
        Short => ("Recent intervals", "Estimate the current sustainable rate over this many source intervals. Off skips the short average."),
        Long => ("Stable intervals", "Estimate a steady game rate over this many source intervals. Off disables matching the measured rate to the cap."),
        Lock => ("Grid lock", "On the optional free grid, require this many close intervals before following a whole ratio. Off disables locking."),
        Carry => ("Rounding error decay", "Remove this share of accumulated fractional spacing error at a steady cap. Off leaves the remainder for the next frame."),
        Blocked => ("Account for blocked presents", "Avoid counting time blocked behind the previous batch as extra game motion."),
        Hitch => ("Hitch threshold", "Restart the target clock after an interval this many times longer than usual, with a 50 ms minimum. Off retains the 250 ms pause safeguard."),
        Tail => ("Late image correction", "Compensate for repeated late generated images even if the real frames arrived on time."),
        Calm => ("Maximum delay history", "With exact markers, lengthen the delay measurement window after stable periods. The shortest window is 16 batches."),
        Reserve => ("Delay reserve", "Extra time to retain after measuring how early the least favorable batch was ready."),
        Decay => ("Delay recovery", "Remove this fraction of excess delay per output. A minimum recovery step prevents getting stuck behind schedule."),
    }
}

fn label(rule: Rule, n: u8) -> String {
    if n == 0
        && !matches!(
            rule,
            Multiplier | Ignore | Gain | Tolerance | Calm | Reserve | Margin | SpreadFloor
        )
    {
        return "Off".into();
    }
    match rule {
        Multiplier if n == 0 => "Auto".into(),
        Multiplier => format!("{}×", n + 1),
        Prediction => ["Off", "Auto", "Latest", "Average"][usize::from(n)].into(),
        Fallback | Short | Long | Lock => {
            if n == 1 {
                "1 frame".into()
            } else {
                format!("{n} frames")
            }
        }
        Smooth | PerImage | CenterStrength | LeadGain | GraceGain | Gain => {
            format!("{}%", 10 * u16::from(n))
        }
        CenterLimit | Cutoff | Reserve => {
            let divisor = if rule == Reserve { 64 } else { 256 };
            if n == 0 {
                return "0".into();
            }
            let factor = 1u16 << n.trailing_zeros();
            format!("{}/{} slot", u16::from(n) / factor, divisor / factor)
        }
        Margin => format!("{:.1} ms", f32::from(n) / 10.),
        SpreadFloor => format!("{} µs", u16::from(n) * 50),
        Tolerance => format!("{:.1}%", f32::from(n) / 10.),
        Jitter | Hitch | HitchFilter => format!("{n}×"),
        IdleShare => format!("1 in {n}"),
        Response | JitterHistory | GpuHistory | Decay | Carry => format!("1/{n}"),
        Calm => format!("{} batches", 16 << n),
        Probe => format!("{n} s"),
        Tail | Blocked | ReflexLimit | EvenSamples | OwnWait => "On".into(),
        Raise | Ignore => n.to_string(),
    }
}

fn row(ui: &mut Ui, rules: &mut Rules, rule: Rule) {
    let (key, min, max, default) = rule.spec();
    let (name, help) = description(rule);
    let mut value = rules[rule];
    let explain = |ui: &mut Ui| {
        ui.set_max_width(280.);
        ui.label(help);
    };
    ui.horizontal_wrapped(|ui| {
        ui.label(name).on_hover_ui(explain);
        ComboBox::from_id_salt(key)
            .width(100.)
            .selected_text(label(rule, value))
            .show_ui(ui, |ui| {
                ui.selectable_value(
                    &mut value,
                    default,
                    format!("{} (default)", label(rule, default)),
                );
                for n in min..=max {
                    if n != default {
                        ui.selectable_value(&mut value, n, label(rule, n));
                    }
                }
            })
            .response
            .on_hover_ui(explain);
        if value != default && ui.small_button("Reset").clicked() {
            value = default;
        }
    });
    if value != rules[rule] {
        rules.set(rule, value);
    }
}

const GROUPS: &[(&str, &[Rule])] = &[
    (
        "Fixed spacing",
        &[
            HitchFilter,
            Fallback,
            Smooth,
            PerImage,
            CenterStrength,
            CenterLimit,
        ],
    ),
    (
        "Game waits",
        &[
            Response,
            Margin,
            Jitter,
            JitterHistory,
            Prediction,
            GpuHistory,
            IdleShare,
            SpreadFloor,
            OwnWait,
        ],
    ),
    (
        "Target FPS · simulation",
        &[ReflexLimit, Cutoff, LeadGain, GraceGain, EvenSamples],
    ),
    (
        "Target FPS · rate selection",
        &[Multiplier, Raise, Probe, Ignore, Gain, Tolerance],
    ),
    (
        "Target FPS · source timing",
        &[Short, Long, Lock, Carry, Blocked, Hitch],
    ),
    ("Target FPS · output timing", &[Tail, Calm, Reserve, Decay]),
];

fn group(ui: &mut Ui, rules: &mut Rules, title: &str, members: &[Rule], initially_open: bool) {
    let changed = members
        .iter()
        .filter(|&&key| rules[key] != key.spec().3)
        .count();
    let header = if changed == 0 {
        title.to_owned()
    } else {
        format!("{title} · {changed} changed")
    };
    egui::CollapsingHeader::new(header)
        .id_salt(title)
        .default_open(initially_open)
        .show(ui, |ui| {
            for &rule in members {
                row(ui, rules, rule);
            }
        });
}

pub(super) fn controls(ui: &mut Ui, rules: &mut Rules) {
    super::section(ui, "Manual pacing");
    super::hint(
        ui,
        "Hover for details. Changes apply on restart. Each Reset restores one setting.",
    );
    for &(title, members) in GROUPS {
        group(ui, rules, title, members, false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn all_settings_fit_once_with_the_groups_open() {
        let ctx = egui::Context::default();
        crate::theme::apply(&ctx, &crate::theme::current(&ctx));
        for width in [340., 500.] {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(width, 4200.),
                )),
                ..Default::default()
            };
            let mut r = Rules::default();
            for &rule in Rule::ALL {
                let (_, min, max, default) = rule.spec();
                r.set(rule, if default == min { max } else { min });
            }
            let mut output = ctx.run_ui(input, |ui| {
                for &(title, members) in GROUPS {
                    group(ui, &mut r, title, members, true);
                }
            });
            output.textures_delta.clear();
            let labels: Vec<_> = output
                .shapes
                .iter()
                .filter_map(|s| match &s.shape {
                    egui::Shape::Text(t) => {
                        let rect = t.galley.rect.translate(t.pos.to_vec2());
                        assert!(rect.right() <= width + 1., "{} {rect:?}", t.galley.text());
                        Some(t.galley.text())
                    }
                    _ => None,
                })
                .collect();
            for &rule in Rule::ALL {
                let name = description(rule).0;
                assert_eq!(
                    labels.iter().filter(|&&s| s == name).count(),
                    1,
                    "{name}: {labels:?}"
                );
            }
            assert_eq!(
                labels.iter().filter(|&&s| s == "Reset").count(),
                Rule::ALL.len()
            );
        }
    }

    #[test]
    fn every_rule_has_distinct_choices_and_a_valid_default() {
        for &rule in Rule::ALL {
            let (_, min, max, default) = rule.spec();
            assert_eq!(Rules::DEFAULT[rule], default);
            assert!((min..=max).contains(&default));
            let mut seen = std::collections::BTreeSet::new();
            for n in min..=max {
                assert!(seen.insert(label(rule, n)), "{rule:?} {n}");
            }
        }
    }
}
