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

/// A cell owns its rectangle, including the space around its label. Borders
/// coincide where cells meet, including merged headers and two-row names.
struct ReadingsGrid {
    palette: theme::Palette,
    width: f32,
    height: f32,
    name: f32,
    period: f32,
    stacked_name: f32,
    wide: bool,
    narrow: bool,
}

impl ReadingsGrid {
    fn new(ui: &Ui, readings: &[Reading], columns: [&str; 2]) -> Self {
        let measure = |text: &str, style: TextStyle| {
            WidgetText::from(text)
                .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, style)
                .size()
                .x
                .ceil()
        };
        // Size from captions and representative values, never the latest sample.
        let name = readings
            .iter()
            .map(|r| measure(caption(r), TextStyle::Body))
            .fold(measure("Schedule accuracy", TextStyle::Body), f32::max)
            + 22.;
        let period = columns
            .map(|s| measure(s, TextStyle::Body))
            .into_iter()
            .fold(0., f32::max)
            + 12.;
        let number = measure("123.456 ms", TextStyle::Monospace) + 10.;
        let available = (ui.available_width() - 2.).max(1.);
        let has_percentiles = readings.iter().any(|r| r.distribution.is_some());
        let wide = has_percentiles && available >= name + 6. * number;
        let width = available.min(
            name + if has_percentiles {
                7. * number
            } else {
                2. * number
            },
        );
        let name = if wide {
            name
        } else {
            name.min((width - 2. * number).max(width * 0.42))
        };
        let stacked_name =
            (width - period - 3. * (measure("12.345 ms", TextStyle::Monospace) + 10.)).min(name);
        let narrow = !wide && stacked_name < measure("Schedule accuracy", TextStyle::Small) + 16.;
        Self {
            palette: theme::current(ui.ctx()),
            width,
            name,
            period,
            stacked_name,
            wide,
            narrow,
            height: ui
                .text_style_height(&TextStyle::Body)
                .max(ui.text_style_height(&TextStyle::Monospace))
                .ceil()
                + 4.,
        }
    }

    fn row(&self, ui: &mut Ui, lines: f32) -> egui::Response {
        ui.allocate_response(
            egui::vec2(self.width, lines * self.height),
            egui::Sense::hover(),
        )
    }

    fn cell(&self, ui: &mut Ui, rect: egui::Rect, text: RichText, fill: egui::Color32, left: bool) {
        let border = egui::Stroke::new(1., self.palette.surface1);
        ui.painter()
            .rect(rect, 0, fill, border, egui::StrokeKind::Middle);
        let pad = if left { 8. } else { 3. };
        let inner = rect.shrink2(egui::vec2(f32::min(pad, rect.width() * 0.25), 0.));
        let align = if left { Align::LEFT } else { Align::Center };
        let layout = Layout::left_to_right(Align::Center)
            .with_main_align(align)
            .with_main_justify(!left);
        let mut cell = ui.new_child(egui::UiBuilder::new().max_rect(inner).layout(layout));
        cell.shrink_clip_rect(inner);
        let label = Label::new(text).halign(align);
        cell.add(if rect.height() > self.height * 1.5 {
            label.wrap()
        } else {
            label.truncate()
        });
    }

    // One period spans the same width as its three percentiles.
    fn pair(
        &self,
        ui: &mut Ui,
        title: &str,
        values: [&str; 2],
        header: bool,
        fill: egui::Color32,
    ) -> egui::Response {
        let row = self.row(ui, 1.);
        let rect = row.rect;
        let fill = if !header && ui.rect_contains_pointer(rect) {
            self.palette.stripe
        } else {
            fill
        };
        let color = if header {
            self.palette.accent
        } else {
            self.palette.text
        };
        self.cell(
            ui,
            rect.with_max_x(rect.left() + self.name),
            RichText::new(title).color(color),
            fill,
            true,
        );
        let data = rect.with_min_x(rect.left() + self.name);
        for (i, s) in values.iter().enumerate() {
            let text = RichText::new(*s).color(color);
            self.cell(
                ui,
                column(data, i, 2),
                if header { text } else { text.monospace() },
                fill,
                false,
            );
        }
        self.divide(ui, data);
        row
    }

    fn divide(&self, ui: &Ui, rect: egui::Rect) {
        ui.painter().vline(
            rect.center().x,
            rect.y_range(),
            egui::Stroke::new(1.5, self.palette.overlay0),
        );
    }

    fn percentiles(
        &self,
        ui: &mut Ui,
        title: &str,
        columns: [&str; 2],
        values: Option<[[&str; 3]; 2]>,
        fill: egui::Color32,
    ) -> egui::Response {
        let header = values.is_none();
        let data_lines = if self.wide || header { 1. } else { 2. };
        let row = self.row(ui, data_lines + if self.narrow { 1. } else { 0. });
        let rect = row.rect;
        let fill = if !header && ui.rect_contains_pointer(rect) {
            self.palette.stripe
        } else {
            fill
        };
        let color = if header {
            self.palette.accent
        } else {
            self.palette.text
        };
        let name = if self.wide {
            self.name
        } else {
            self.stacked_name
        };
        let (title_rect, data) = if self.narrow {
            (
                rect.with_max_y(rect.top() + self.height),
                rect.with_min_y(rect.top() + self.height),
            )
        } else {
            (
                rect.with_max_x(rect.left() + name),
                rect.with_min_x(rect.left() + name),
            )
        };
        let title = RichText::new(title).color(color);
        self.cell(
            ui,
            title_rect,
            if header && !self.wide && !self.narrow {
                title.small()
            } else {
                title
            },
            fill,
            true,
        );
        let triples = values.unwrap_or([["Median", "P95", "P99"]; 2]);
        for (i, values) in triples.into_iter().enumerate() {
            let cells = if self.wide {
                column(data, i, 2)
            } else {
                if header && i == 1 {
                    break;
                }
                let y = data.top() + self.height * i as f32;
                let line = data.with_min_y(y).with_max_y(y + self.height);
                let period = if header { "Period" } else { columns[i] };
                let split = line.left() + self.period;
                self.cell(
                    ui,
                    line.with_max_x(split),
                    RichText::new(period).small().color(self.palette.subtext0),
                    fill,
                    false,
                );
                line.with_min_x(split)
            };
            for (j, text) in values.into_iter().enumerate() {
                let text = if header {
                    RichText::new(text).small().color(self.palette.text)
                } else {
                    RichText::new(text).monospace().color(self.palette.text)
                };
                self.cell(ui, column(cells, j, 3), text, fill, false);
            }
        }
        if self.wide {
            self.divide(ui, data);
        }
        row
    }
}

fn column(rect: egui::Rect, index: usize, count: usize) -> egui::Rect {
    let edge = |i: usize| rect.left() + rect.width() * i as f32 / count as f32;
    rect.with_min_x(edge(index)).with_max_x(edge(index + 1))
}

fn caption(r: &Reading) -> &str {
    r.label.strip_suffix(" — median").unwrap_or(&r.label)
}

/// The same grid and hover details serve Live and selections in saved logs.
pub(crate) fn readings_table(
    ui: &mut Ui,
    readings: &[Reading],
    columns: [&str; 2],
    footnote: &str,
) {
    let grid = ReadingsGrid::new(ui, readings, columns);
    let palette = grid.palette;
    ui.scope(|ui| {
        ui.spacing_mut().item_spacing = egui::Vec2::ZERO;
        ui.spacing_mut().interact_size.y = grid.height;
        grid.pair(ui, "Frame rate", columns, true, palette.surface0);
        let mut section = None;
        let mut even = true;
        for r in readings {
            let current = r.distribution.as_ref().map(|d| d.section);
            if current != section || r.group {
                if let Some(title) = current {
                    grid.percentiles(ui, title, columns, None, palette.surface0);
                } else {
                    let title = match section {
                        Some("GPU cost") => "Frame counts",
                        Some(_) => "Latency · median",
                        None => "Saved log",
                    };
                    grid.pair(ui, title, columns, true, palette.surface0);
                }
                section = current;
                even = true;
            }
            let fill = if even { palette.base } else { palette.mantle };
            even = !even;
            let response = if let Some(dist) = &r.distribution {
                let triples = [0, 1].map(|i| {
                    [
                        [r.session.as_str(), r.recent.as_str()][i],
                        dist.tails[i][0].as_str(),
                        dist.tails[i][1].as_str(),
                    ]
                });
                grid.percentiles(ui, caption(r), columns, Some(triples), fill)
            } else {
                grid.pair(ui, caption(r), [&r.session, &r.recent], false, fill)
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
    });
    hint(ui, footnote);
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
        assert!(second.top() - session.top() < 28.0);
        assert!((session.center().x - position("1.05 ms").center().x).abs() <= 1.);
        assert!((recent.center().x - position("0.21 ms").center().x).abs() <= 1.);
        assert!(session.right() < recent.left() && recent.right() <= width + 1.);
        // A wide window does not pull the numbers away from their labels.
        let label = position("Real frame gap change");
        assert!(width < 500. || second.left() - label.right() < 60.);
        assert!(recent.center().x - session.center().x < 110.);
        assert!((session.center().x - position("Session").center().x).abs() <= 1.);
        assert!((recent.center().x - position("Last 5 s").center().x).abs() <= 1.);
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
    for width in [340., 500., 536., 580., 976., 1400.] {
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
        // Each number has its own bordered cell. The two period headings
        // span the three corresponding columns at the wider settings sizes.
        for value in [
            "0.197 ms", "0.249 ms", "0.351 ms", "0.109 ms", "0.200 ms", "0.333 ms",
        ] {
            let text = first(value);
            let area = result
                .shapes
                .iter()
                .find_map(|s| match &s.shape {
                    egui::Shape::Rect(r)
                        if r.stroke.width > 0. && r.rect.contains(text.center()) =>
                    {
                        Some(r.rect)
                    }
                    _ => None,
                })
                .unwrap_or_else(|| panic!("no cell for {value} at {width}"));
            assert!(
                area.contains_rect(text),
                "{value} at {width} {text:?} {area:?}"
            );
            assert!(
                (area.center().x - text.center().x).abs() <= 1.,
                "{value} at {width} {text:?} {area:?}"
            );
        }
        if width >= 976. {
            for (period, p95) in [("Session", "0.249 ms"), ("Last 5 s", "0.200 ms")] {
                assert!((first(period).center().x - first(p95).center().x).abs() <= 1.);
            }
        }
        assert!(first("Real vs plan").top() < first("Generated vs plan").top());
        assert!(first("Generated vs plan").top() < first("Real gap vs plan").top());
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
