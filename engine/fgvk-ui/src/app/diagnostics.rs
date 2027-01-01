use super::{hint, section, App, LogPage, Page, Profile};
use crate::launcher_conf::{Logging, Switch};
use crate::live::{Reading, Row, View};
use crate::theme;
use egui::{Align, Label, Layout, RichText, TextStyle, TextWrapMode, Ui, WidgetText};

/// The Logging section, in launcher order: the switch, its checkbox label and the hint under it.
const LOGGING: [(Switch, &str, &str); 3] = [
    (
        Switch::Pacing,
        "Pacing log",
        "Records presentation timing, source IDs and waits when available.",
    ),
    (
        Switch::Wayland,
        "On-screen times",
        "Records when the compositor displayed or discarded each frame.",
    ),
    (
        Switch::GpuCost,
        "GPU cost",
        "Records GPU timestamps for the source copy, the first generated frame and output copies.",
    ),
];

impl App {
    pub(super) fn live_switch(&mut self, ui: &mut Ui, profile: &Profile) {
        section(ui, "Diagnostics");
        let mut enabled = profile
            .live_readings
            .unwrap_or_else(|| self.launcher.view().unwrap_or_default().get(Switch::Live));
        ui.horizontal_wrapped(|ui| {
            if ui.checkbox(&mut enabled, "Live readings").changed() {
                let result = self.config.set_live_readings(&profile.key, enabled);
                self.report(result);
            }
            if ui
                .link(RichText::new("Open in Log analyzer").small().underline())
                .clicked()
            {
                self.page = Page::Logs;
                self.log_page = LogPage::Live;
            }
        });
        hint(ui, "Changes apply the next time you start the game.");
    }

    pub(super) fn live_readings(&mut self, ui: &mut Ui) {
        let palette = theme::current(ui.ctx());
        match self.live.view() {
            View::NoGame => hint(
                ui,
                "Enable Live readings in Game profiles, then start the game.",
            ),
            View::Readings(rows) => {
                if let Some(device) = self.live.routes.and_then(|r| r.device) {
                    ui.add(
                        Label::new(
                            RichText::new(device.label())
                                .small()
                                .color(palette.subtext0),
                        )
                        .truncate(),
                    );
                }
                for row in rows {
                    match row {
                        Row::Table(readings) => readings_table(
                            ui,
                            readings,
                            ["Session", "Last 5 s"],
                            "Timings show medians unless labeled. Hover for details. A dash means insufficient data.",
                        ),
                        Row::Display(_) => {
                            ui.add(Label::new(row.to_string()).truncate())
                                .on_hover_text("Latest compositor feedback. Direct scanout uses the zero-copy flag. Tearing means the VSync flag was clear. This cannot confirm a visible tear. A dash means no current feedback.");
                        }
                        Row::Text(text) => {
                            ui.add(Label::new(text).truncate());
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
        let logging = match self.launcher.view() {
            Ok(logging) => logging,
            Err(message) => {
                ui.label(RichText::new(message).color(palette.error));
                Logging::default()
            }
        };
        hint(
            ui,
            "Applies to all games on their next launch. Logs are saved in ~/fgvk-logs.",
        );
        for (switch, label, text) in LOGGING {
            let mut on =
                logging.get(switch) || (switch == Switch::Pacing && logging.get(Switch::Trace));
            if ui.checkbox(&mut on, label).changed() {
                let result = self.launcher.set(switch, on);
                self.report(result);
            }
            hint(ui, text);
        }
        hint(
            ui,
            "On-screen times and GPU cost also enable the pacing log.",
        );
    }
}

/// The table of the live readings and of the log analyzer.
pub(crate) fn readings_table(
    ui: &mut Ui,
    readings: &[Reading],
    columns: [&str; 2],
    footnote: &str,
) {
    let palette = theme::current(ui.ctx());
    ui.scope(|ui| {
        // horizontal() normally reserves the full height of a button. These
        // read-only rows only need one line, including at a larger text scale.
        let height = ui
            .text_style_height(&TextStyle::Body)
            .max(ui.text_style_height(&TextStyle::Monospace));
        ui.spacing_mut().interact_size.y = height;
        ui.spacing_mut().item_spacing = egui::vec2(6.0, 1.0);
        // As wide as the content, so that the numbers stay beside their labels
        // in a wide window. The columns do not depend on the current numbers,
        // or the table would move with them.
        let measure = |text: &str, style: TextStyle| {
            WidgetText::from(text)
                .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, style)
                .size()
                .x
                .ceil()
        };
        let room = (ui.available_width() - 12.0).max(0.0);
        let column = (measure("123.456 ms", TextStyle::Monospace) + 1.0).min(room * 0.32);
        fn caption(r: &Reading) -> &str {
            r.label.strip_suffix(" — median").unwrap_or(&r.label)
        }
        let name = readings
            .iter()
            .map(|r| measure(caption(r), TextStyle::Body))
            .fold(0.0, f32::max)
            .min(room - 2.0 * column);
        let row = |ui: &mut Ui, label: &str, values: [&str; 2], strong: bool, header: bool| {
            let color = if header {
                palette.accent
            } else if strong {
                palette.text
            } else {
                palette.subtext0
            };
            ui.horizontal(|ui| {
                let label = RichText::new(label).color(color);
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
        ui.scope(|ui| {
            ui.set_max_width(name + 2.0 * column + 12.0);
            row(ui, "Reading", columns, true, true);
            ui.add(egui::Separator::default().spacing(4.0));
            for r in readings {
                if r.group {
                    ui.add(egui::Separator::default().spacing(4.0));
                }
                row(ui, caption(r), [&r.session, &r.recent], r.emphasis, false).on_hover_ui(|ui| {
                    ui.label(r.detail);
                    for (column, extra) in columns.iter().zip(&r.extra) {
                        if !extra.is_empty() {
                            ui.label(format!("{column} · {extra}"));
                        }
                    }
                });
            }
        });
        hint(ui, footnote);
    });
}

#[test]
fn live_columns_stay_aligned_at_the_default_and_narrow_widths() {
    let line = |name: &str, a: &str, b: &str| Reading {
        label: name.into(),
        session: a.into(),
        recent: b.into(),
        detail: "readings",
        extra: Default::default(),
        emphasis: true,
        group: false,
    };
    for width in [340., 500., 1400.] {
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
                    line("Real GPU copy", "123.456 ms", "123.456 ms"),
                ],
                ["Session", "Last 5 s"],
                "",
            );
        });
        // A headless layout test has no GPU to receive the font atlas.
        result.textures_delta.clear();
        let full_times = result
            .shapes
            .iter()
            .filter(|s| {
                matches!(&s.shape,
                    egui::Shape::Text(t) if t.galley.text() == "123.456 ms" && !t.galley.elided
                )
            })
            .count();
        assert_eq!(full_times, 2, "truncated GPU time at width {width}");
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
        // A wide window does not pull the numbers away from their labels.
        let label = position("Real frame gap change");
        assert!(width < 500. || second.left() - label.right() < 60.);
        assert!(recent.right() - session.right() < 100.);
    }
}
