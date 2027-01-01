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
        fn caption(r: &Reading) -> &str {
            r.label.strip_suffix(" — median").unwrap_or(&r.label)
        }
        let available = ui.available_width();
        let label_width = readings
            .iter()
            .map(|r| measure(caption(r), TextStyle::Body))
            .fold(0.0, f32::max)
            + 2.0;
        let period = columns
            .map(|c| measure(c, TextStyle::Body))
            .into_iter()
            .fold(0., f32::max)
            + 2.;
        let full = measure("123.456 ms", TextStyle::Monospace) + 1.;
        let section_width = measure("Schedule accuracy", TextStyle::Body) + 2.;
        let column = full.min(((available - 12.0) * 0.32).max(0.));
        let name = label_width.min((available - 2.0 * column - 12.).max(0.));

        // Use the same three percentiles at every width. Stack the two
        // periods on small windows, then move the label above them if needed.
        let wide = available >= label_width + 6. * (full + 6.);
        let number = full.min(((available - period - 18.) / 3.).max(0.));
        let block = 3. * number + 12.;
        let stacked = available < label_width + period + block + 12.;
        let left = if stacked {
            (available - block - 6.).max(0.)
        } else {
            label_width + period + 6.
        };
        let cell = |ui: &mut Ui, width: f32, text: RichText, right: bool| {
            let layout = if right {
                Layout::right_to_left(Align::Center)
            } else {
                Layout::left_to_right(Align::Center)
            };
            ui.allocate_ui_with_layout(egui::vec2(width, height), layout, |ui| {
                ui.set_min_width(width);
                ui.add(Label::new(text).truncate());
            });
        };
        let heading = |s: &str| RichText::new(s).color(palette.accent);
        let pair = |ui: &mut Ui, label: &str, values: [&str; 2], strong: bool, header: bool| {
            let color = if header {
                palette.accent
            } else if strong {
                palette.text
            } else {
                palette.subtext0
            };
            ui.horizontal(|ui| {
                cell(ui, name, RichText::new(label).color(color), false);
                for text in values {
                    let text = RichText::new(text).color(color);
                    cell(
                        ui,
                        column,
                        if header { text } else { text.monospace() },
                        true,
                    );
                }
            })
            .response
        };
        let triple = |ui: &mut Ui, values: [&str; 3], header: bool| {
            for text in values {
                let text = if header {
                    heading(text)
                } else {
                    RichText::new(text).monospace().color(palette.text)
                };
                cell(ui, number, text, true);
            }
        };
        let mut section = None;
        pair(ui, "Frame rate", columns, true, true);
        for r in readings {
            let response = if let Some(dist) = &r.distribution {
                if section != Some(dist.section) {
                    section = Some(dist.section);
                    ui.add_space(5.);
                    let own_line = !wide && left < section_width;
                    if own_line {
                        ui.label(heading(dist.section));
                    }
                    ui.horizontal(|ui| {
                        if wide {
                            cell(ui, label_width, heading(dist.section), false);
                            for column in columns {
                                cell(ui, block, heading(column), true);
                            }
                        } else {
                            cell(
                                ui,
                                left,
                                heading(if own_line { "" } else { dist.section }),
                                false,
                            );
                            triple(ui, ["Median", "P95", "P99"], true);
                        }
                    });
                    if wide {
                        ui.horizontal(|ui| {
                            cell(ui, label_width, heading(""), false);
                            for _ in columns {
                                triple(ui, ["Median", "P95", "P99"], true);
                            }
                        });
                    }
                }
                let values = |i: usize| {
                    [
                        [r.session.as_str(), r.recent.as_str()][i],
                        &dist.tails[i][0],
                        &dist.tails[i][1],
                    ]
                };
                if wide {
                    ui.horizontal(|ui| {
                        cell(ui, label_width, RichText::new(&r.label), false);
                        for i in 0..2 {
                            triple(ui, values(i), false);
                        }
                    })
                    .response
                } else {
                    ui.scope(|ui| {
                        if stacked {
                            ui.label(&r.label);
                        }
                        for (i, column) in columns.iter().enumerate() {
                            ui.horizontal(|ui| {
                                if !stacked {
                                    cell(
                                        ui,
                                        label_width,
                                        RichText::new(if i == 0 { &r.label } else { "" }),
                                        false,
                                    );
                                }
                                cell(
                                    ui,
                                    if stacked { left } else { period },
                                    RichText::new(*column).color(palette.subtext0),
                                    false,
                                );
                                triple(ui, values(i), false);
                            });
                        }
                    })
                    .response
                }
            } else {
                if let Some(previous) = section.take() {
                    ui.add_space(5.);
                    pair(
                        ui,
                        if previous == "GPU cost" {
                            "Frame counts"
                        } else {
                            "Latency · median"
                        },
                        columns,
                        true,
                        true,
                    );
                } else if r.group {
                    ui.add(egui::Separator::default().spacing(4.));
                }
                pair(ui, caption(r), [&r.session, &r.recent], r.emphasis, false)
            };
            response.on_hover_ui(|ui| {
                ui.label(r.detail);
                for (column, extra) in columns.iter().zip(&r.extra) {
                    if !extra.is_empty() {
                        ui.label(format!("{column} · {extra}"));
                    }
                }
            });
        }
        hint(ui, footnote);
    });
}

#[test]
fn live_columns_stay_aligned_at_the_default_and_narrow_widths() {
    let line = |name: &str, a: &str, b: &str| Reading {
        label: name.into(),
        distribution: None,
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

#[test]
fn pacing_columns_keep_real_first_and_show_all_copy_percentiles() {
    use crate::live::{table, Period};
    let rows = table([
        Period {
            copy: Some([197, 249, 351]),
            ..Default::default()
        },
        Period {
            copy: Some([109, 200, 333]),
            ..Default::default()
        },
    ]);
    for width in [340., 500., 580., 1400.] {
        let ctx = egui::Context::default();
        theme::apply(&ctx, &theme::current(&ctx));
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(width, 1600.),
            )),
            ..Default::default()
        };
        let mut result = ctx.run_ui(input, |ui| {
            readings_table(ui, &rows, ["Session", "Last 5 s"], "")
        });
        result.textures_delta.clear();
        let positions = |name: &str| {
            result
                .shapes
                .iter()
                .filter_map(|s| match &s.shape {
                    egui::Shape::Text(t) if t.galley.text() == name && !t.galley.elided => {
                        Some(t.galley.rect.translate(t.pos.to_vec2()))
                    }
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let first = |name: &str| {
            *positions(name)
                .first()
                .unwrap_or_else(|| panic!("missing {name} at {width}"))
        };
        assert!(first("Real gap vs plan").top() < first("Generated time vs plan").top());
        for (i, title) in ["Sent to driver", "Shown on screen"]
            .into_iter()
            .enumerate()
        {
            let real = positions("Real gap vs previous gap")[i];
            let generated = positions("Generated vs even spacing")[i];
            assert!(first(title).top() < real.top() && real.top() < generated.top());
        }
        for group in [
            ["Median", "P95", "P99"],
            ["0.197 ms", "0.249 ms", "0.351 ms"],
            ["0.109 ms", "0.200 ms", "0.333 ms"],
        ] {
            let [a, b, c] = group.map(first);
            assert!(
                a.right() < b.left() && b.right() < c.left() && c.right() <= width + 1.,
                "{group:?} at {width}"
            );
            assert!((a.center().y - c.center().y).abs() <= 1.);
        }
    }
}
