//! The UI only supplies labels and units. Ranges and defaults come from policy.
use crate::tuning::{
    Rule::{self, *},
    Rules, Tuning,
};
use egui::{ComboBox, Ui};

fn description(rule: Rule) -> (&'static str, &'static str) {
    match rule {
        IntervalSource => ("Frame interval source", "G1 measures when the first generated frame finishes. Real measures when the GPU finishes copying the game frame, before generation. Requires frame interval history and IMMEDIATE or MAILBOX. Falls back to G1 if GPU timing is unavailable."),
        HitchFilter => ("Outlier threshold", "At 2×, a 12 ms median keeps samples up to 24 ms. Longer samples are excluded from the average. Frame intervals and present times are filtered separately. Off includes all samples."),
        Fallback => ("Missing timestamps", "Fixed 3×–5× uses the GPU time of the first generated frame when available. If timing is missing for this many intervals, faster game presents can correct a stale estimate. Off disables that fallback."),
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
        ReflexPredict => ("FGVK controls Reflex sleep", "Use GPU prediction to time the game’s wake when Reflex is active, the game has no FPS cap and VSync is off. Off leaves sleep timing to NVIDIA. Both modes keep the output target."),
        ReflexLimit => ("FGVK driver cap", "Apply an additional cap when NVIDIA controls Reflex sleep. Off preserves the game’s own request."),
        Cutoff => ("Normal wake cutoff", "How late a game can wake and still use the current slot, before any adaptive allowance. Off requires an on-time wake."),
        LeadGain => ("Early release strength", "Use this share of the measured simulation delay when shortening a long hold."),
        GraceGain => ("Late wake allowance", "Use this share of the extra time left for a slightly late wake."),
        EvenSamples => ("Even interpolation", "When simulation follows the target clock, evenly space the motion between two real frames. Off uses measured sample positions."),
        Multiplier => ("Game rate divisor", "Without exact simulation markers, Auto finds a multiplier. A fixed choice sets the desired game cap to target divided by that number. Lower game limits still apply."),
        Raise => ("Raise after", "Increase the divisor after this many consecutive groups of 16 game frame intervals fall short of the target."),
        Probe => ("Retry lower divisor", "After this long at a stable rate, briefly relax the game cap to see if fewer generated frames suffice. Off stops these trials."),
        Ignore => ("Ignore slowest", "Leave this many of the slowest intervals out of each group of 16 so brief hitches do not change the divisor."),
        Gain => ("Required FPS gain", "Undo an increase if it repeatedly delivers less than this fraction of the expected gain in displayed FPS."),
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

fn frames(n: u8) -> String {
    match n {
        0 => "Off".to_owned(),
        1 => "1 frame".to_owned(),
        _ => format!("{n} frames"),
    }
}

fn label(rule: Rule, n: u8) -> String {
    if n == 0
        && !matches!(
            rule,
            IntervalSource
                | Multiplier
                | Ignore
                | Gain
                | Tolerance
                | Calm
                | Reserve
                | Margin
                | SpreadFloor
        )
    {
        return "Off".into();
    }
    match rule {
        IntervalSource => ["G1", "Real"][usize::from(n)].into(),
        Multiplier if n == 0 => "Auto".into(),
        Multiplier => format!("{}×", n + 1),
        Prediction => ["Off", "Auto", "Latest", "Average"][usize::from(n)].into(),
        Fallback | Short | Long | Lock => frames(n),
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
        Tail | Blocked | ReflexPredict | ReflexLimit | EvenSamples | OwnWait => "On".into(),
        Raise if n == 1 => "1 group".into(),
        Raise => format!("{n} groups"),
        Ignore => frames(n),
    }
}

fn reset<T: PartialEq>(ui: &mut Ui, value: &mut T, default: T) {
    if *value != default && ui.small_button("Reset").clicked() {
        *value = default;
    }
}

fn choice(
    ui: &mut Ui,
    value: &mut u8,
    (key, min, max, default): (&str, u8, u8, u8),
    (name, help): (&str, &str),
    format: impl Fn(u8) -> String,
) {
    let explain = |ui: &mut Ui| {
        ui.set_max_width(280.);
        ui.label(help);
    };
    ui.horizontal_wrapped(|ui| {
        ui.label(name).on_hover_ui(explain);
        ComboBox::from_id_salt(key)
            .width(100.)
            .selected_text(format(*value))
            .show_ui(ui, |ui| {
                ui.selectable_value(value, default, format!("{} (default)", format(default)));
                for n in min..=max {
                    if n != default {
                        ui.selectable_value(value, n, format(n));
                    }
                }
            })
            .response
            .on_hover_ui(explain);
        reset(ui, value, default);
    });
}

fn row(ui: &mut Ui, rules: &mut Rules, rule: Rule) {
    let mut value = rules[rule];
    choice(ui, &mut value, rule.spec(), description(rule), |n| {
        label(rule, n)
    });
    if value != rules[rule] {
        rules.set(rule, value);
    }
}

fn fixed(ui: &mut Ui, t: &mut Tuning) {
    super::hint(
        ui,
        "Fixed 2×–5×. One frame uses the latest measurement. Off disables that adjustment.",
    );
    choice(
        ui,
        &mut t.cadence_history,
        ("cadence_history", 0, Tuning::MAX_SAMPLES, Tuning::DEFAULT.cadence_history),
        ("Frame interval history", "Estimate the next interval from recent frames. A longer history smooths noise but reacts more slowly to changes."),
        frames,
    );
    if t.cadence_history == 0 {
        super::hint(ui, "Off uses only the game or display cap for spacing. Without a cap, frames can arrive together.");
    }
    choice(
        ui,
        &mut t.midpoint_history,
        ("midpoint_history", 0, Tuning::MAX_SAMPLES, Tuning::DEFAULT.midpoint_history),
        ("Midpoint correction", "Use recent real and generated present times to center generated frames between real frames."),
        frames,
    );
}

fn simulation(ui: &mut Ui, t: &mut Tuning, capped: bool) {
    let predict = t.rules[ReflexPredict] != 0 && t.rules[Prediction] != 0 && !capped;
    if predict {
        super::hint(
            ui,
            "Driver cap and headroom only apply when NVIDIA controls sleep.",
        );
    } else if t.rules[ReflexPredict] != 0 {
        super::hint(ui, "FGVK needs GPU prediction enabled and no game FPS cap.");
    }
    ui.add_enabled_ui(!predict, |ui| row(ui, &mut t.rules, ReflexLimit));
    ui.add_enabled_ui(!predict && t.rules[ReflexLimit] != 0, |ui| {
        choice(
            ui,
            &mut t.headroom,
            ("target_reflex_headroom", 0, Tuning::MAX_HEADROOM, Tuning::DEFAULT.headroom),
            ("Reflex headroom", "Relaxes the additional NVIDIA driver cap. Zero keeps the cap at the requested rate."),
            |n| format!("{n}%"),
        );
    });
    super::hint(
        ui,
        "Wake adjustments need Reflex timing, no game FPS cap and VSync off.",
    );
    ui.horizontal_wrapped(|ui| {
        ui.checkbox(&mut t.early_wake, "Compensate for simulation start delay")
            .on_hover_text("After a missed slot, shorten a long wait by part of the measured delay between releasing the game and starting simulation.");
        reset(ui, &mut t.early_wake, Tuning::DEFAULT.early_wake);
    });
    ui.horizontal_wrapped(|ui| {
        ui.checkbox(&mut t.late_grace, "Allow extra time for late wakes")
            .on_hover_text("If the game wakes just past the cutoff and can still start simulation in time, let it start now instead of waiting a whole slot.");
        reset(ui, &mut t.late_grace, Tuning::DEFAULT.late_grace);
    });
    ui.add_enabled_ui(t.early_wake || t.late_grace, |ui| {
        choice(
            ui,
            &mut t.history,
            ("target_wake_history", 1, Tuning::MAX_HISTORY, Tuning::DEFAULT.history),
            ("Wake history", "How many recent delays from release to simulation start to use for both wake adjustments."),
            frames,
        );
    });
}

const FIXED: &str = "Fixed spacing";
const TARGET: &str = "Target FPS";
const GROUPS: &[(&str, &[Rule])] = &[
    (
        FIXED,
        &[
            IntervalSource,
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
    (TARGET, &[ReflexPredict, Multiplier]),
];

const EXPERT: &[(&str, &[Rule])] = &[
    (
        "Simulation",
        &[ReflexLimit, Cutoff, LeadGain, GraceGain, EvenSamples],
    ),
    ("Automatic divisor", &[Raise, Probe, Ignore, Gain]),
    (
        "Source timing",
        &[Tolerance, Short, Long, Lock, Carry, Blocked, Hitch],
    ),
    ("Output timing", &[Tail, Calm, Reserve, Decay]),
];

fn header(title: &str, changes: usize, open: bool) -> egui::CollapsingHeader {
    let label = if changes == 0 {
        title.to_owned()
    } else {
        format!("{title} · {changes} changed")
    };
    egui::CollapsingHeader::new(label)
        .id_salt(title)
        .default_open(open)
}

fn rows(ui: &mut Ui, t: &mut Tuning, members: &[Rule], capped: bool) {
    for &rule in members {
        if rule == ReflexLimit {
            simulation(ui, t, capped);
            continue;
        }
        let enabled = match rule {
            IntervalSource => t.cadence_history != 0,
            LeadGain => t.early_wake,
            GraceGain => t.late_grace && t.rules[Cutoff] != 0,
            Raise | Probe | Ignore | Gain => t.rules[Multiplier] == 0,
            _ => true,
        };
        ui.add_enabled_ui(enabled, |ui| row(ui, &mut t.rules, rule));
    }
}

fn group(
    ui: &mut Ui,
    t: &mut Tuning,
    title: &str,
    members: &[Rule],
    initially_open: bool,
    capped: bool,
) {
    let changed = |keys: &[Rule]| {
        keys.iter()
            .filter(|&&key| t.rules[key] != key.spec().3)
            .count()
    };
    let d = Tuning::DEFAULT;
    let extra = match title {
        FIXED => {
            usize::from(t.cadence_history != d.cadence_history)
                + usize::from(t.midpoint_history != d.midpoint_history)
        }
        TARGET => {
            usize::from(t.early_wake != d.early_wake)
                + usize::from(t.late_grace != d.late_grace)
                + usize::from(t.history != d.history)
                + usize::from(t.headroom != d.headroom)
                + EXPERT.iter().map(|(_, keys)| changed(keys)).sum::<usize>()
        }
        _ => 0,
    };
    header(title, changed(members) + extra, initially_open).show(ui, |ui| {
        if title == FIXED {
            fixed(ui, t);
        }
        rows(ui, t, members, capped);
        if title == TARGET {
            super::hint(
                ui,
                "The divisor applies when exact simulation timing is unavailable.",
            );
            header("Expert tuning", extra, initially_open).show(ui, |ui| {
                for &(name, keys) in EXPERT {
                    ui.strong(name);
                    rows(ui, t, keys, capped);
                }
            });
        }
    });
}

pub(super) fn controls(ui: &mut Ui, t: &mut Tuning, capped: bool) {
    super::section(ui, "Manual pacing");
    super::hint(
        ui,
        "Hover for details. Changes apply on restart. Each Reset restores one setting.",
    );
    for &(title, members) in GROUPS {
        group(ui, t, title, members, false, capped);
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
            let mut t = Tuning {
                cadence_history: 0,
                midpoint_history: 32,
                early_wake: false,
                late_grace: false,
                history: 1,
                headroom: 0,
                ..Tuning::DEFAULT
            };
            for &rule in Rule::ALL {
                let (_, min, max, default) = rule.spec();
                t.rules.set(rule, if default == min { max } else { min });
            }
            let before = t;
            let mut output = ctx.run_ui(input, |ui| {
                for &(title, members) in GROUPS {
                    group(ui, &mut t, title, members, true, false);
                }
            });
            assert_eq!(t, before);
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
            let fixed = ["Frame interval history", "Midpoint correction"];
            let simulation = [
                "Compensate for simulation start delay",
                "Allow extra time for late wakes",
                "Wake history",
                "Reflex headroom",
            ];
            let position = |name| labels.iter().position(|&s| s == name).unwrap();
            let start = position("Fixed spacing · 9 changed");
            let end = position("Game waits · 9 changed");
            for name in fixed {
                assert!((start..end).contains(&position(name)));
            }
            let target = position("Target FPS · 26 changed");
            let start = position("Expert tuning · 24 changed");
            for name in ["FGVK controls Reflex sleep", "Game rate divisor"] {
                assert!((target..start).contains(&position(name)));
            }
            let end = position("Automatic divisor");
            for name in simulation {
                assert!((start..end).contains(&position(name)));
            }
            for name in Rule::ALL
                .iter()
                .map(|&r| description(r).0)
                .chain(fixed)
                .chain(simulation)
            {
                assert_eq!(
                    labels.iter().filter(|&&s| s == name).count(),
                    1,
                    "{name}: {labels:?}"
                );
            }
            assert_eq!(
                labels.iter().filter(|&&s| s == "Reset").count(),
                Rule::ALL.len() + fixed.len() + simulation.len()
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
