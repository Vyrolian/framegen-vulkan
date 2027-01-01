//! The UI only supplies labels and units. Ranges and defaults come from policy.
use crate::tuning::{
    Rule::{self, *},
    Rules, Tuning,
};
use egui::Ui;

fn description(rule: Rule) -> (&'static str, &'static str) {
    match rule {
        TotalTransfer | ReservedTransfer => ("Transfer", "Copies on a dedicated transfer queue."),
        TotalCompute | ReservedCompute => ("Compute", "Compute copies, including fallback from another queue."),
        TotalGraphics | ReservedGraphics => ("Graphics", "Graphics output or real frames copied on the game's graphics queue. Only Direct generation uses the reserved count."),
        TotalEncode | ReservedEncode => ("Encode", "Copies on NVIDIA's encode queue."),
        IntervalSource => ("Frame interval source", "G1 uses GPU timestamps from the first generated frame. Real uses GPU timestamps from the source copy before generation. Both work at fixed 2×–5×, including FIFO. The worker supplies timing if GPU timestamps are unavailable."),
        HitchFilter => ("Outlier threshold", "At 2×, a 12 ms median keeps samples up to 24 ms. Longer samples are excluded from the average. Frame intervals and present times are filtered separately. Off includes all samples."),
        Smooth => ("Early frame smoothing", "Hold early frames to absorb small timing changes. Off uses even spacing across the available time."),
        PerImage => ("Later image allowance", "When the first image is early at fixed 3×–5×, FGVK calculates extra time per gap for the remaining images to finish. 100% uses the full adjustment, 50% uses half and Off adds none."),
        CenterStrength => ("Midpoint strength", "Scale the measured difference between real and generated presentation times. The correction stays within its limit."),
        CenterLimit => ("Midpoint limit", "Maximum shift of a generated frame as a fraction of the output interval. The default is 1/16."),
        OptimizeWaits => ("Optimize game waits", "Let FGVK time the start of the next game frame to reduce input latency. Turn this off to leave waits to the game and driver. FPS limits and output pacing still apply."),
        Response => ("Release adjustment", "Correct this fraction of the timing error per frame. Off keeps the cap and skips the adaptive delay."),
        Margin => ("Release margin", "How far ahead of the cap deadline the game should reach present, before the jitter allowance."),
        Jitter => ("Jitter allowance", "Add this many times the measured frame-to-frame change to the margin."),
        JitterHistory => ("Jitter response", "Weight of the newest change in the release margin estimate."),
        Prediction => ("GPU prediction", "When FGVK handles the wait, use GPU timing to choose when to release the game. Auto picks the more accurate of the latest duration and moving average."),
        GpuHistory => ("GPU response", "Weight of each new GPU duration and its prediction error in the moving averages."),
        IdleShare => ("GPU idle target", "Aim for one GPU starvation event in this many frames. A larger denominator favors keeping the GPU busy."),
        SpreadFloor => ("Minimum variation", "Minimum variation used when adjusting the GPU prediction margin."),
        OwnWait => ("Learn game waits", "Adapt to games that wait for GPU work before handing over a frame."),
        ReflexPredict => ("FGVK controls Reflex sleep", "Use GPU prediction to time the game’s wake when Reflex is active and VSync is off. Off leaves sleep timing to NVIDIA. Both modes keep the output target."),
        ReflexLimit => ("FGVK driver cap", "Apply an additional cap when NVIDIA controls Reflex sleep. Off preserves the game’s own request."),
        Cutoff => ("Normal wake cutoff", "How late a game can wake and still use the current slot, before any adaptive allowance. Off requires an on-time wake."),
        LeadGain => ("Early release strength", "Use this share of the measured simulation delay when shortening a long hold."),
        GraceGain => ("Late wake allowance", "Use this share of the extra time left for a slightly late wake."),
        EvenSamples => ("Even interpolation", "When simulation follows the target clock, evenly space the motion between two real frames. Off uses measured sample positions."),
        Multiplier => ("Game rate divisor", "Without exact simulation markers, divide the target by this number to cap the game. Auto adjusts the divisor to the measured load. A slow frame can still use up to four generated images."),
        Confirm => ("Confirm rate change", "How long to confirm a rate change from average load. Auto can raise game FPS after 16 consecutive frames with measured spare time if even the slowest fits the faster rate."),
        Tolerance => ("Cap tolerance", "Allow this much extra game time before lowering the cap. A confirmed increase must fit the faster rate. Early increases need this much spare time on every frame."),
        Short => ("Recent intervals", "Estimate the current sustainable rate over this many source intervals. Off skips the short average."),
        Long => ("Stable intervals", "Estimate a steady game rate over this many source intervals. Off disables matching the measured rate to the cap."),
        Lock => ("Grid lock", "On the optional free grid, require this many close intervals before following a whole ratio. Off disables locking."),
        Carry => ("Rounding error decay", "At a steady game cap, remove this share of the rounding error. Below the cap, keep the remainder so slow frames can earn an extra output. Off always keeps it."),
        Blocked => ("Account for blocked presents", "Avoid counting time blocked behind the previous batch as extra game motion."),
        Hitch => ("Hitch threshold", "Restart the target clock after an interval this many times longer than usual, with a 50 ms minimum. Off retains the 250 ms pause safeguard."),
        Calm => ("Maximum delay history", "With exact markers, lengthen the delay measurement window after stable periods. The shortest window is 16 batches."),
        Reserve => ("Delay reserve", "Extra time to retain after measuring how early the least favorable batch was ready."),
        RecoveryLimit => ("Recovery limit", "Maximum temporary speedup to remove measured spare delay. 0% turns recovery off. FIFO needs refresh headroom to catch up on screen."),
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
        && !QUEUES.contains(&rule)
        && !matches!(
            rule,
            IntervalSource
                | Multiplier
                | Tolerance
                | RecoveryLimit
                | Calm
                | Reserve
                | Margin
                | SpreadFloor
        )
    {
        return "Off".into();
    }
    match rule {
        TotalTransfer | TotalCompute | TotalGraphics | TotalEncode | ReservedTransfer
        | ReservedCompute | ReservedGraphics | ReservedEncode => n.to_string(),
        IntervalSource => ["G1", "Real"][usize::from(n)].into(),
        Multiplier if n == 0 => "Auto".into(),
        Multiplier => format!("{}×", n + 1),
        Prediction => ["Off", "Auto", "Latest", "Average"][usize::from(n)].into(),
        Short | Long | Lock => frames(n),
        Smooth | PerImage | CenterStrength | LeadGain | GraceGain => {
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
        Tolerance | RecoveryLimit => format!("{:.1}%", f32::from(n) / 10.),
        Jitter | Hitch | HitchFilter => format!("{n}×"),
        IdleShare => format!("1 in {n}"),
        Response | JitterHistory | GpuHistory | Carry => format!("1/{n}"),
        Calm => format!("{} batches", 16 << n),
        OptimizeWaits | Blocked | ReflexPredict | ReflexLimit | EvenSamples | OwnWait => {
            "On".into()
        }
        Confirm => format!("{} frames", u16::from(n) * 16),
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
        crate::theme::dropdown(key)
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
    let spec = rule.spec();
    let (name, help) = description(rule);
    if spec.1 == 0 && spec.2 == 1 && rule != IntervalSource {
        let mut checked = value != 0;
        ui.horizontal_wrapped(|ui| {
            ui.checkbox(&mut checked, name).on_hover_text(help);
            reset(ui, &mut checked, spec.3 != 0);
        });
        value = u8::from(checked);
    } else {
        choice(ui, &mut value, spec, (name, help), |n| label(rule, n));
    }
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

fn simulation(ui: &mut Ui, t: &mut Tuning) {
    // A profile's FPS limit affects the runtime fallback, not the global controls.
    let predict = t.rules[ReflexPredict] != 0 && t.rules[Prediction] != 0;
    if predict {
        super::hint(
            ui,
            "Driver cap and headroom only apply when NVIDIA controls sleep.",
        );
    } else if t.rules[ReflexPredict] != 0 {
        super::hint(ui, "FGVK needs GPU prediction to control Reflex sleep.");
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
    super::hint(ui, "Wake adjustments need Reflex timing and VSync off.");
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
const WAITS: &str = "Game waits";
const SIMULATION: &str = "Target FPS · simulation";
const IMAGES: &str = "Display images";
const QUEUES: &[Rule] = &[
    TotalTransfer,
    ReservedTransfer,
    TotalCompute,
    ReservedCompute,
    TotalGraphics,
    ReservedGraphics,
    TotalEncode,
    ReservedEncode,
];
const GROUPS: &[(&str, &[Rule])] = &[
    (
        FIXED,
        &[
            IntervalSource,
            HitchFilter,
            Smooth,
            PerImage,
            CenterStrength,
            CenterLimit,
        ],
    ),
    (
        WAITS,
        &[
            OptimizeWaits,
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
        SIMULATION,
        &[
            ReflexPredict,
            ReflexLimit,
            Cutoff,
            LeadGain,
            GraceGain,
            EvenSamples,
        ],
    ),
    (
        "Target FPS · rate selection",
        &[Multiplier, Confirm, Tolerance],
    ),
    (
        "Target FPS · source timing",
        &[Short, Long, Lock, Carry, Blocked, Hitch],
    ),
    (
        "Target FPS · output timing",
        &[Calm, Reserve, RecoveryLimit],
    ),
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

fn rows(ui: &mut Ui, t: &mut Tuning, members: &[Rule]) {
    for &rule in members {
        if rule == ReflexLimit {
            simulation(ui, t);
            continue;
        }
        let enabled = match rule {
            IntervalSource => t.cadence_history != 0,
            LeadGain => t.early_wake,
            GraceGain => t.late_grace && t.rules[Cutoff] != 0,
            Confirm => t.rules[Multiplier] == 0,
            _ => true,
        };
        ui.add_enabled_ui(enabled, |ui| row(ui, &mut t.rules, rule));
    }
}

fn group(ui: &mut Ui, t: &mut Tuning, title: &str, members: &[Rule], initially_open: bool) {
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
        SIMULATION => {
            usize::from(t.early_wake != d.early_wake)
                + usize::from(t.late_grace != d.late_grace)
                + usize::from(t.history != d.history)
                + usize::from(t.headroom != d.headroom)
        }
        _ => 0,
    };
    header(title, changed(members) + extra, initially_open).show(ui, |ui| {
        if title == IMAGES {
            display_images(ui, &mut t.rules, members);
            return;
        }
        if title == FIXED {
            fixed(ui, t);
        }
        let members = if let Some((OptimizeWaits, rest)) = members.split_first() {
            row(ui, &mut t.rules, OptimizeWaits);
            rest
        } else {
            members
        };
        let enabled = t.rules.optimize_waits() || !matches!(title, WAITS | SIMULATION);
        if !enabled {
            let hint = if title == WAITS {
                "The game and driver control waits. FPS limits and the display cap still apply."
            } else {
                "Enable Optimize game waits to use Reflex timing for Target FPS."
            };
            super::hint(ui, hint);
        }
        ui.add_enabled_ui(enabled, |ui| rows(ui, t, members));
    });
}

fn image_rules(encode: bool) -> &'static [Rule] {
    if encode {
        QUEUES
    } else {
        &QUEUES[..6]
    }
}

fn image_input(ui: &mut Ui, rules: &mut Rules, rule: Rule) {
    let (key, min, max, default) = rule.spec();
    let total = rule.display_total();
    let mut value = rules[rule];
    let id = ui.make_persistent_id(key);
    let mut text = ui
        .data_mut(|d| d.remove_temp::<String>(id))
        .unwrap_or_else(|| value.to_string());
    let mut edit = egui::TextEdit::singleline(&mut text)
        .id(id)
        .desired_width(50.)
        .min_size(egui::vec2(50., 0.))
        .hint_text(default.to_string())
        .show(ui);
    if edit.response.gained_focus() {
        edit.state
            .cursor
            .set_char_range(Some(egui::text::CCursorRange::select_all_str(&text)));
        edit.state.store(ui.ctx(), id);
    }
    let parsed = if text.is_empty() {
        Some(default)
    } else {
        text.parse::<u8>().ok().filter(|n| (min..=max).contains(n))
    };
    if edit.response.changed() {
        if let Some(n) = parsed {
            value = n;
        }
    }
    if edit.response.has_focus() {
        ui.data_mut(|d| d.insert_temp(id, text));
        if parsed.is_none() {
            ui.painter().rect_stroke(
                edit.response.rect,
                3.,
                egui::Stroke::new(1., ui.visuals().error_fg_color),
                egui::StrokeKind::Inside,
            );
        }
    }
    edit.response.response.on_hover_text(if total {
        "Requested display images, including reserved ones. The game and driver can require more."
    } else {
        "Images set aside for the first generated frame of each batch. Zero uses copies. Clear to restore 3."
    });
    reset(ui, &mut value, default);
    rules.set(rule, value);
}

fn display_images(ui: &mut Ui, rules: &mut Rules, members: &[Rule]) {
    super::hint(
        ui,
        "Total includes reserved images. For example, 7 total with 3 reserved leaves 4 for other frames.",
    );
    super::hint(
        ui,
        "Choose 2–64 total and reserve 0–6 for Direct generation. Higher totals use more memory and can increase latency.",
    );
    egui::Grid::new("display-image-counts")
        .spacing([8., 4.])
        .show(ui, |ui| {
            ui.strong("Queue");
            ui.strong("Total");
            ui.strong("Reserved");
            ui.end_row();
            for pair in members.as_chunks::<2>().0 {
                let (name, help) = description(pair[0]);
                ui.label(name).on_hover_text(help);
                for &rule in pair {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 4.;
                        image_input(ui, rules, rule);
                    });
                }
                ui.end_row();
            }
        });
}

pub(super) fn keep_images(t: &mut Tuning, saved: &Tuning) {
    for &rule in QUEUES {
        t.rules.set(rule, saved.rules[rule]);
    }
}

pub(super) fn controls(ui: &mut Ui, t: &mut Tuning, encode: bool, direct: bool) {
    super::hint(
        ui,
        "Hover for details. Changes apply on restart. Each Reset restores one setting.",
    );
    if direct {
        group(ui, t, IMAGES, image_rules(encode), false);
    }
    for &(title, members) in GROUPS {
        group(ui, t, title, members, false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wait_switch_preserves_tuning_and_the_menu_shows_its_scrollbar_at_rest() {
        let ctx = egui::Context::default();
        let palette = crate::theme::current(&ctx);
        crate::theme::apply(&ctx, &palette);
        let mut rules = Rules::DEFAULT;
        rules.set(Response, 7);
        let draw = |rules: &mut Rules, events| {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(400., 600.),
                )),
                events,
                ..Default::default()
            };
            let mut out = ctx.run_ui(input, |ui| {
                row(ui, rules, OptimizeWaits);
                ui.add_enabled_ui(rules.optimize_waits(), |ui| row(ui, rules, Response));
            });
            out.textures_delta.clear();
            out.shapes
        };
        let click = |rules: &mut Rules, name: &str| {
            let pos = draw(rules, vec![])
                .iter()
                .find_map(|s| match &s.shape {
                    egui::Shape::Text(t) if t.galley.text() == name => {
                        Some(t.galley.rect.center() + t.pos.to_vec2())
                    }
                    _ => None,
                })
                .unwrap();
            let event = |pressed| egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: Default::default(),
            };
            draw(rules, vec![egui::Event::PointerMoved(pos), event(true)]);
            draw(rules, vec![event(false)]);
        };
        let original = rules;
        click(&mut rules, "Optimize game waits");
        assert!(!rules.optimize_waits());
        assert_eq!(rules[Response], 7);
        click(&mut rules, "Reset");
        assert_eq!(rules, original);
        click(&mut rules, "1/7");
        draw(&mut rules, vec![egui::Event::PointerGone]);
        for _ in 0..10 {
            let shapes = draw(&mut rules, vec![]);
            if shapes.iter().any(|s| matches!(&s.shape, egui::Shape::Rect(r)
                if r.fill == palette.text && r.rect.width() == egui::style::ScrollStyle::solid().bar_width
                    && r.rect.height() > r.rect.width())) {
                return;
            }
        }
        panic!("no visible scrollbar in the open release menu");
    }

    #[test]
    fn image_settings_are_independent_and_encode_requires_support() {
        assert_eq!(image_rules(false), &QUEUES[..6]);
        assert_eq!(&image_rules(true)[6..], &[TotalEncode, ReservedEncode]);
        let tuning = Tuning::read(
            |_| None,
            |key| match key {
                "pacing_display_images_transfer" => Some(9),
                "pacing_display_images_compute" => Some(12),
                "pacing_display_images_graphics" => Some(16),
                "pacing_display_images_encode" => Some(64),
                "pacing_generated_images_transfer" => Some(0),
                "pacing_generated_images_compute" => Some(1),
                "pacing_generated_images_graphics" => Some(2),
                "pacing_generated_images_encode" => Some(3),
                _ => None,
            },
        );
        for (i, pair) in QUEUES.as_chunks::<2>().0.iter().enumerate() {
            assert_eq!(Rules::DEFAULT[pair[0]], [7, 7, 8, 7][i]);
            assert_eq!(Rules::DEFAULT[pair[1]], 3);
            assert_eq!(tuning.rules[pair[0]], [9, 12, 16, 64][i]);
            assert_eq!(tuning.rules[pair[1]], i as u8);
        }
        let invalid = Tuning::read(|_| None, |_| Some(1));
        assert_eq!(invalid.rules[TotalCompute], 7);
    }

    #[test]
    fn image_totals_are_numbers_in_the_themed_grid() {
        let ctx = egui::Context::default();
        crate::theme::apply(&ctx, &crate::theme::current(&ctx));
        for encode in [false, true] {
            let mut tuning = Tuning::DEFAULT;
            tuning.rules.set(TotalTransfer, 8);
            tuning.rules.set(ReservedTransfer, 2);
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(340., 500.),
                    )),
                    ..Default::default()
                },
                |ui| group(ui, &mut tuning, IMAGES, image_rules(encode), true),
            );
            output.textures_delta.clear();
            let mut totals = Vec::new();
            let mut resets = 0;
            for shape in output.shapes {
                if let egui::Shape::Text(t) = shape.shape {
                    assert_ne!(t.galley.text(), "Auto");
                    if matches!(t.galley.text(), "7" | "8") {
                        assert!(!t.galley.elided);
                        totals.push(t.galley.text().to_owned());
                    }
                    if t.galley.text() == "Reset" {
                        assert!(t.pos.x + t.galley.rect.right() <= 340.);
                        resets += 1;
                    }
                }
            }
            let expected = ["8", "7", "8", "7"];
            assert_eq!(totals, &expected[..if encode { 4 } else { 3 }]);
            assert_eq!(resets, 2);
        }
    }

    #[test]
    fn typing_a_total_and_a_reservation_changes_only_one_queue() {
        let ctx = egui::Context::default();
        let mut rules = Rules::DEFAULT;
        let mut draw = |events| {
            let mut out = ctx.run_ui(
                egui::RawInput {
                    events,
                    ..Default::default()
                },
                |ui| {
                    ui.horizontal(|ui| image_input(ui, &mut rules, TotalCompute));
                    ui.horizontal(|ui| image_input(ui, &mut rules, ReservedCompute));
                },
            );
            out.textures_delta.clear();
            (out.shapes, rules)
        };
        for (shown, typed, total, reserved) in
            [("7", "12", 12, 3), ("3", "2", 12, 2), ("2", "9", 12, 2)]
        {
            let pos = draw(vec![])
                .0
                .iter()
                .find_map(|s| match &s.shape {
                    egui::Shape::Text(t) if t.galley.text() == shown => {
                        Some(t.galley.rect.center() + t.pos.to_vec2())
                    }
                    _ => None,
                })
                .unwrap();
            let button = |pressed| egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: Default::default(),
            };
            draw(vec![
                egui::Event::PointerMoved(pos),
                button(true),
                button(false),
            ]);
            let (_, result) = draw(vec![egui::Event::Text(typed.into())]);
            let mut expected = Rules::DEFAULT;
            expected.set(TotalCompute, total);
            expected.set(ReservedCompute, reserved);
            assert_eq!(result, expected);
        }
    }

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
                group(ui, &mut t, IMAGES, image_rules(true), true);
                for &(title, members) in GROUPS {
                    group(ui, &mut t, title, members, true);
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
            let start = position("Fixed spacing · 8 changed");
            let end = position("Game waits · 10 changed");
            for name in fixed {
                assert!((start..end).contains(&position(name)));
            }
            let start = position("Target FPS · simulation · 10 changed");
            let rate = position("Target FPS · rate selection · 3 changed");
            let source = position("Target FPS · source timing · 6 changed");
            let output = position("Target FPS · output timing · 3 changed");
            for name in simulation
                .into_iter()
                .chain(["FGVK controls Reflex sleep", "FGVK driver cap"])
            {
                assert!((start..rate).contains(&position(name)));
            }
            for name in ["Game rate divisor", "Confirm rate change", "Cap tolerance"] {
                assert!((rate..source).contains(&position(name)));
            }
            assert!((source..output).contains(&position("Recent intervals")));
            assert!(position("Delay reserve") > output);
            assert!(position("Recovery limit") > output);
            for name in Rule::ALL
                .iter()
                .filter(|&&r| !QUEUES.contains(&r) || r.display_total())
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
