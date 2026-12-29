use super::{hint, section, App};
use crate::launcher_conf::{Logging, Switch};
use crate::live::{Reading, Row, View};
use crate::theme;
use egui::{Align, Label, Layout, RichText, Ui};

/// The Logging section, in launcher order: the switch, its checkbox label and the hint under it.
const LOGGING: [(Switch, &str, &str); 4] = [
    (
        Switch::Pacing,
        "Pacing log",
        "Records presentation timing, source IDs and waits when available.",
    ),
    (
        Switch::Trace,
        "Detailed trace",
        "Also enables the pacing log. The Rust renderer records the same events with either switch.",
    ),
    (
        Switch::Wayland,
        "On-screen times",
        "Compositor presentation feedback.",
    ),
    (
        Switch::GpuCost,
        "GPU cost",
        "Records GPU timestamps for output copies.",
    ),
];

impl App {
    pub(super) fn live_readings(&mut self, ui: &mut Ui) {
        let palette = theme::current(ui.ctx());
        section(ui, "Live");
        let mut enabled = self.launcher.view().unwrap_or_default().get(Switch::Live);
        if ui.checkbox(&mut enabled, "Live readings").changed() {
            let result = self.launcher.set(Switch::Live, enabled);
            self.report(result);
        }
        match self.live.view() {
            View::NoGame if enabled => hint(ui, "Start a game with fgvk to see live readings."),
            View::NoGame => hint(ui, "Applies when the game starts."),
            View::Readings(rows) => {
                for row in rows {
                    match row {
                        Row::Table(readings) => readings_table(ui, readings),
                        Row::Text(text) => {
                            ui.label(text);
                        }
                        Row::Needs { reading, checkbox } => {
                            ui.horizontal(|ui| {
                                ui.label(format!("{reading}:"));
                                ui.label(
                                    RichText::new(format!("needs \"{checkbox}\""))
                                        .small()
                                        .color(palette.subtext0),
                                );
                            });
                        }
                    }
                }
            }
        }
    }

    /// Logging switches in `launcher.conf`. The launcher exports them as renderer variables when it
    /// starts a game. A file that fails the strict rules is shown as an error and left unchanged.
    pub(super) fn logging(&mut self, ui: &mut Ui) {
        let palette = theme::current(ui.ctx());
        section(ui, "Logging");
        let logging = match self.launcher.view() {
            Ok(logging) => logging,
            Err(message) => {
                ui.label(RichText::new(message).color(palette.error));
                Logging::default()
            }
        };
        let mut checkbox = |ui: &mut Ui, (switch, label, text): (Switch, &str, &str)| {
            let mut on = logging.get(switch);
            if ui.checkbox(&mut on, label).changed() {
                let result = self.launcher.set(switch, on);
                self.report(result);
            }
            hint(ui, text);
        };
        checkbox(ui, LOGGING[0]);
        hint(
            ui,
            "Applies when the game starts. Captures are saved in ~/fgvk-logs.",
        );
        egui::CollapsingHeader::new("Extra logging options").show(ui, |ui| {
            for option in &LOGGING[1..] {
                checkbox(ui, *option);
            }
        });
        self.captures.show(ui);
    }
}

fn readings_table(ui: &mut Ui, readings: &[Reading]) {
    let palette = theme::current(ui.ctx());
    ui.scope(|ui| {
        // horizontal() normally reserves the full height of a button. These
        // read-only rows only need one line, including at a larger text scale.
        let height = ui
            .text_style_height(&egui::TextStyle::Body)
            .max(ui.text_style_height(&egui::TextStyle::Monospace));
        ui.spacing_mut().interact_size.y = height;
        ui.spacing_mut().item_spacing = egui::vec2(6.0, 1.0);
        let row = |ui: &mut Ui, label: &str, values: [&str; 2], strong: bool, header: bool| {
            let width = ui.available_width();
            let column = ((width - 12.0) * 0.235).clamp(0.0, 125.0);
            let color = if header {
                palette.accent
            } else if strong {
                palette.text
            } else {
                palette.subtext0
            };
            ui.horizontal(|ui| {
                let label = RichText::new(label).color(color);
                let name = (width - 12.0 - 2.0 * column).max(0.0);
                ui.allocate_ui_with_layout(
                    egui::vec2(name, height),
                    Layout::left_to_right(Align::Center),
                    |ui| {
                        ui.set_min_width(name);
                        ui.add(Label::new(if strong { label.strong() } else { label }).truncate());
                    },
                );
                for text in values {
                    ui.allocate_ui_with_layout(
                        egui::vec2(column, height),
                        Layout::right_to_left(Align::Center),
                        |ui| {
                            ui.set_min_width(column);
                            let number = RichText::new(text).color(color);
                            let number = if header { number } else { number.monospace() };
                            ui.add(
                                Label::new(if strong { number.strong() } else { number })
                                    .truncate(),
                            );
                        },
                    );
                }
            })
            .response
        };
        row(ui, "Reading", ["Session", "Last 5 s"], true, true);
        ui.add(egui::Separator::default().spacing(4.0));
        for r in readings {
            if r.group {
                ui.add(egui::Separator::default().spacing(4.0));
            }
            row(ui, &r.label, [&r.session, &r.recent], r.emphasis, false).on_hover_text(r.detail);
        }
        hint(
            ui,
            "Session resets when frame generation changes. A dash means no samples.",
        );
    });
}

#[test]
fn live_columns_stay_aligned_at_the_default_and_narrow_widths() {
    let line = |name: &str, a: &str, b: &str| Reading {
        label: name.into(),
        session: a.into(),
        recent: b.into(),
        detail: "readings",
        emphasis: true,
        group: false,
    };
    for width in [340., 500.] {
        let ctx = egui::Context::default();
        theme::apply(&ctx, &theme::current(&ctx));
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(width, 720.),
            )),
            ..Default::default()
        };
        let mut result = ctx.run_ui(input, |ui| {
            readings_table(
                ui,
                &[
                    line("Game FPS", "84.19", "153.47"),
                    line("Real frame gap change — median", "1.05 ms", "0.21 ms"),
                ],
            );
        });
        // A headless layout test has no GPU to receive the font atlas.
        result.textures_delta.clear();
        let position = |value: &str| {
            result
                .shapes
                .iter()
                .find_map(|s| match &s.shape {
                    egui::Shape::Text(t) if t.galley.text() == value => {
                        Some(t.galley.rect.translate(t.pos.to_vec2()))
                    }
                    _ => None,
                })
                .unwrap_or_else(|| panic!("missing {value}"))
        };
        let session = position("84.19");
        let recent = position("153.47");
        let second = position("1.05 ms");
        assert!(second.top() >= session.bottom());
        assert!(second.top() - session.top() < 23.0);
        assert!((session.right() - position("1.05 ms").right()).abs() <= 1.);
        assert!((recent.right() - position("0.21 ms").right()).abs() <= 1.);
        assert!(session.right() < recent.left() && recent.right() <= width + 1.);
    }
}
