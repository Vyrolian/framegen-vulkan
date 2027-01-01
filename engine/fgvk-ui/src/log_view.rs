//! A pacing log on screen: a chart over time in which a period can be selected, and the live
//! table for the whole log beside that period.

use crate::app::diagnostics::readings_table;
use crate::live::Reading;
use crate::pacing::{Log, Point, Timing};
use crate::theme;
use egui::{
    pos2, vec2, Align2, DragValue, Pos2, Rect, RichText, Sense, Shape, Stroke, TextStyle, Ui,
};
use std::ops::Range;

const SECOND: f64 = 1e9;
/// The shortest part of the chart, so that FPS come from several frames.
const PART: u64 = 250_000_000;

/// The charts, with the names of the main and the second line.
const CHARTS: [(&str, Option<Timing>); 11] = [
    ("FPS", None),
    ("Latency", Some(Timing::Simulation)),
    ("Displayed gap", Some(Timing::ShownGap)),
    ("Real vs plan", Some(Timing::RealTime)),
    ("Generated vs plan", Some(Timing::GeneratedTime)),
    ("Real gap vs plan", Some(Timing::RealGapError)),
    ("Real gap change · driver", Some(Timing::SubmitGap)),
    ("Generated spacing · driver", Some(Timing::SubmitSpacing)),
    ("Real gap change · screen", Some(Timing::GapChange)),
    ("Generated spacing · screen", Some(Timing::DisplaySpacing)),
    ("Reflex hold", Some(Timing::Hold)),
];

type Lines = [Vec<Point>; 2];
/// The chart, the period and the number of parts that lines were made for.
type Shown = (usize, Range<u64>, usize);

pub struct LogView {
    log: Log,
    chart: usize,
    view: Range<u64>,
    selection: Option<Range<u64>>,
    drag: Option<u64>,
    table: Vec<Reading>,
    lines: Option<(Shown, Lines)>,
}

fn clock(seconds: f64, decimals: usize) -> String {
    let minutes = (seconds / 60.0).floor();
    let width = if decimals == 0 { 2 } else { decimals + 3 };
    format!(
        "{minutes:.0}:{:0width$.decimals$}",
        seconds - minutes * 60.0
    )
}

/// A round step that divides `span` into at most `count` parts.
fn step(span: f64, count: f64, steps: &[f64]) -> f64 {
    let least = span / count;
    let scale = 10f64.powf(least.max(1e-6).log10().floor());
    steps
        .iter()
        .copied()
        .find(|&s| s >= least)
        .unwrap_or_else(|| {
            [1.0, 2.0, 5.0, 10.0]
                .map(|s| s * scale)
                .into_iter()
                .find(|&s| s >= least)
                .unwrap_or(least)
        })
}

impl LogView {
    pub fn new(log: Log) -> Self {
        let view = 0..log.length;
        let table = log.table([Some(&view), None]);
        Self {
            log,
            chart: 0,
            view,
            selection: None,
            drag: None,
            table,
            lines: None,
        }
    }

    fn select(&mut self, period: Option<Range<u64>>) {
        self.selection = period;
        let whole = 0..self.log.length;
        self.table = self.log.table([Some(&whole), self.selection.as_ref()]);
    }

    pub fn markdown(&self) -> String {
        use std::fmt::Write;
        let seconds = |at: u64| clock(at as f64 / SECOND, 1);
        let mut text = format!("Whole log: {}\n", seconds(self.log.length));
        if let Some(period) = &self.selection {
            let _ = writeln!(
                text,
                "Selection: {} to {}\n{}",
                seconds(period.start),
                seconds(period.end),
                self.log.modes(period)
            );
        }
        let _ = writeln!(
            text,
            "\n| Reading | Whole log | Selection |\n| --- | ---: | ---: |"
        );
        for (label, a, b) in self.table.iter().flat_map(Reading::export_rows) {
            let _ = writeln!(text, "| {label} | {a} | {b} |");
        }
        text
    }

    pub fn show(&mut self, ui: &mut Ui) {
        let palette = theme::current(ui.ctx());
        if self.log.dropped > 0 {
            let text = format!("{} records are missing from this log.", self.log.dropped);
            ui.label(RichText::new(text).color(palette.error));
        }
        ui.horizontal_wrapped(|ui| {
            for (index, (name, timing)) in CHARTS.into_iter().enumerate() {
                if timing.is_none_or(|kind| self.log.has(kind) || self.fallback(kind).is_some()) {
                    ui.selectable_value(&mut self.chart, index, name);
                }
            }
        });
        self.plot(ui);
        let hint = "Drag in the chart to select a period. A click clears it.";
        ui.label(RichText::new(hint).small().color(palette.subtext0));
        self.controls(ui);
        let period = self.selection.clone().unwrap_or(0..self.log.length);
        ui.label(self.log.modes(&period));
        readings_table(
            ui,
            &self.table,
            ["Whole log", "Selection"],
            "Timings show medians unless labeled. Hover for details. A dash means insufficient data.",
        );
    }

    /// Games without Reflex markers have only the latency from their present call.
    fn fallback(&self, kind: Timing) -> Option<Timing> {
        (kind == Timing::Simulation && self.log.has(Timing::Application))
            .then_some(Timing::Application)
    }

    fn controls(&mut self, ui: &mut Ui) {
        let length = self.log.length as f64 / SECOND;
        let shown = self.selection.clone().unwrap_or(0..self.log.length);
        let mut start = shown.start as f64 / SECOND;
        let mut end = shown.end as f64 / SECOND;
        ui.horizontal_wrapped(|ui| {
            let mut field = |label: &str, value: &mut f64, range| {
                ui.label(label);
                let field = DragValue::new(value).range(range).speed(0.1);
                ui.add(field.max_decimals(1).min_decimals(1).suffix(" s"))
                    .changed()
            };
            let mut changed = field("From", &mut start, 0.0..=(end - 0.1).max(0.0));
            changed |= field("to", &mut end, (start + 0.1).min(length)..=length);
            if changed {
                let period = (start * SECOND) as u64..((end * SECOND) as u64).min(self.log.length);
                self.select((period.end > period.start).then_some(period));
            }
            let zoomed = self.view != (0..self.log.length);
            if let Some(period) = self.selection.clone() {
                if self.view != period && ui.button("Zoom in").clicked() {
                    self.view = period;
                }
            }
            if zoomed && ui.button("Zoom out").clicked() {
                self.view = 0..self.log.length;
            }
            if ui
                .button("Copy")
                .on_hover_text("Copy the table as Markdown")
                .clicked()
            {
                ui.ctx().copy_text(self.markdown());
            }
        });
    }

    fn lines(&mut self, width: f32) -> &Lines {
        let span = self.view.end - self.view.start;
        let parts = ((width / 2.0) as u64).min(span / PART).max(2) as usize;
        let key = (self.chart, self.view.clone(), parts);
        if self
            .lines
            .as_ref()
            .is_none_or(|(made_for, _)| *made_for != key)
        {
            let lines = match CHARTS[self.chart].1 {
                None => self.log.fps(&self.view, parts),
                Some(kind) => {
                    let kind = Some(kind)
                        .filter(|&k| self.log.has(k))
                        .or(self.fallback(kind));
                    let kind = kind.unwrap_or(Timing::ShownGap);
                    self.log.spreads(kind, &self.view, parts)
                }
            };
            self.lines = Some((key, lines));
        }
        &self.lines.as_ref().expect("made above").1
    }

    fn plot(&mut self, ui: &mut Ui) {
        let palette = theme::current(ui.ctx());
        let font = TextStyle::Small.resolve(ui.style());
        let line = ui.text_style_height(&TextStyle::Small);
        let (names, unit) = match CHARTS[self.chart].1 {
            None if self.log.has_displayed() => (["Displayed", "Game"], "FPS"),
            None => (["Submitted", "Game"], "FPS"),
            Some(_) => (["Median", "Longest"], "ms"),
        };
        let size = vec2(ui.available_width(), 9.0 * line);
        let (area, response) = ui.allocate_exact_size(size, Sense::click_and_drag());
        let plot = Rect::from_min_max(
            area.min + vec2(3.0 * line, 1.4 * line),
            area.max - vec2(0.5 * line, 1.4 * line),
        );
        if plot.width() < 10.0 {
            return;
        }
        let view = self.view.clone();
        let (from, span) = (view.start as f64, (view.end - view.start) as f64);
        let at = |x: f32| {
            let share = f64::from(((x - plot.left()) / plot.width()).clamp(0.0, 1.0));
            (from + span * share) as u64
        };
        let x = |ns: f64| plot.left() + ((ns - from) / span) as f32 * plot.width();

        // Dragging selects a period, a click clears it.
        let pointer = response.interact_pointer_pos().map(|p| at(p.x));
        if response.drag_started() {
            self.drag = ui.input(|i| i.pointer.press_origin()).map(|p| at(p.x));
        }
        if let (Some(start), Some(now)) = (self.drag, pointer) {
            let period = start.min(now)..start.max(now);
            if period.end > period.start && self.selection.as_ref() != Some(&period) {
                self.select(Some(period));
            }
        }
        if response.drag_stopped() {
            self.drag = None;
        }
        if response.clicked() && self.selection.is_some() {
            self.select(None);
        }
        let selection = self.selection.clone();
        let chart = self.chart;
        let lines = self.lines(plot.width()).clone();

        // A few extreme parts, such as a loading screen, do not set the scale.
        let mut values: Vec<f32> = lines.iter().flatten().flatten().map(|p| p[1]).collect();
        values.sort_unstable_by(f32::total_cmp);
        let high = values
            .get(values.len().saturating_sub(1) * 97 / 100)
            .copied();
        let high = f64::from(high.unwrap_or_default().max(0.01)) * 1.15;
        let y = |value: f64| plot.bottom() - (value / high).min(1.0) as f32 * plot.height();

        let painter = ui.painter_at(area);
        painter.rect_filled(area, 4.0, palette.crust);
        let faint = Stroke::new(1.0, palette.surface0);
        let label = |at: Pos2, align, text: String| {
            painter.text(at, align, text, font.clone(), palette.subtext0);
        };
        let rise = step(high, 3.0, &[]);
        for value in (0..)
            .map(|n| f64::from(n) * rise)
            .take_while(|&v| v <= high)
        {
            painter.hline(plot.x_range(), y(value), faint);
            let decimals = if rise < 0.1 {
                2
            } else {
                usize::from(rise < 1.0)
            };
            let at = pos2(plot.left() - 0.4 * line, y(value));
            label(at, Align2::RIGHT_CENTER, format!("{value:.decimals$}"));
        }
        let seconds = span / SECOND;
        let count = f64::from(plot.width() / (5.0 * line)).max(1.0);
        let minutes = [
            1.0, 2.0, 5.0, 10.0, 15.0, 30.0, 60.0, 120.0, 300.0, 600.0, 1200.0, 3600.0,
        ];
        let tick = step(
            seconds,
            count,
            if seconds / count < 0.5 { &[] } else { &minutes },
        );
        let first = (from / SECOND / tick).ceil() as u64;
        for time in (first..)
            .map(|n| n as f64 * tick)
            .take_while(|t| t * SECOND <= from + span)
        {
            let at = pos2(x(time * SECOND), plot.bottom() + 0.2 * line);
            label(at, Align2::CENTER_TOP, clock(time, usize::from(tick < 1.0)));
        }
        if let Some(period) = &selection {
            let range =
                x(period.start as f64).max(plot.left())..=x(period.end as f64).min(plot.right());
            if range.start() < range.end() {
                let band = Rect::from_x_y_ranges(range, plot.y_range());
                painter.rect_filled(band, 0.0, theme::with_alpha(palette.accent, 0x30));
                for edge in [band.left(), band.right()] {
                    painter.vline(edge, plot.y_range(), Stroke::new(1.0, palette.accent));
                }
            }
        }
        let strokes = [
            Stroke::new(2.0, palette.accent),
            Stroke::new(1.0, palette.text),
        ];
        for (points, stroke) in lines.iter().zip(strokes).rev() {
            for run in points.split(Option::is_none) {
                let run = run.iter().flatten();
                let run = run.map(|p| pos2(x(f64::from(p[0]) * SECOND), y(f64::from(p[1]))));
                painter.add(Shape::line(run.collect(), stroke));
            }
        }

        // The legend doubles as the readout of the part under the pointer.
        let hover = response
            .hover_pos()
            .filter(|p| plot.x_range().contains(p.x));
        let index = hover.map(|p| {
            let share = (p.x - plot.left()) / plot.width();
            ((share * lines[0].len() as f32) as usize).min(lines[0].len() - 1)
        });
        let mut left = plot.left();
        let row = area.top() + 0.7 * line;
        for ((name, points), stroke) in names.into_iter().zip(&lines).zip(strokes) {
            painter.hline(left..=left + line, row, stroke);
            let value = index.map(|i| points[i]).map(|point| match point {
                Some([_, value]) if chart == 0 => format!(" {value:.1}"),
                Some([_, value]) => format!(" {value:.2} {unit}"),
                None => " —".to_owned(),
            });
            let text = format!("{name}{}", value.unwrap_or_default());
            let at = pos2(left + 1.4 * line, row);
            painter.text(at, Align2::LEFT_CENTER, text, font.clone(), palette.text);
            left += 9.5 * line;
        }
        let right = pos2(plot.right(), row);
        if let Some(hover) = hover {
            painter.vline(hover.x, plot.y_range(), Stroke::new(1.0, palette.overlay0));
            label(
                right,
                Align2::RIGHT_CENTER,
                clock(at(hover.x) as f64 / SECOND, 1),
            );
        } else {
            label(right, Align2::RIGHT_CENTER, unit.to_owned());
        }
        response.on_hover_cursor(egui::CursorIcon::Crosshair);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pacing::tests::{log, text};
    use egui::{Event, Modifiers, PointerButton};

    #[test]
    fn a_drag_selects_and_a_click_clears() {
        let mut view = LogView::new(log(&text()));
        let ctx = egui::Context::default();
        theme::apply(&ctx, &theme::current(&ctx));
        let frame = |view: &mut LogView, events: Vec<Event>| {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(500.0, 900.0))),
                events,
                ..Default::default()
            };
            // A headless test has no GPU to receive the font atlas.
            let mut result = ctx.run_ui(input, |ui| view.show(ui));
            result.textures_delta.clear();
            result
        };
        // Locate the actual chart even when the list of available metrics wraps.
        let first = frame(&mut view, vec![]);
        let y = first
            .shapes
            .iter()
            .find_map(|s| match &s.shape {
                egui::Shape::LineSegment { points, .. }
                    if (points[1].x - points[0].x).abs() > 300. =>
                {
                    Some(points[0].y)
                }
                _ => None,
            })
            .expect("chart grid");
        let button = |x: f32, pressed| Event::PointerButton {
            pos: pos2(x, y),
            button: PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        };
        frame(&mut view, vec![Event::PointerMoved(pos2(150.0, y))]);
        frame(&mut view, vec![button(150.0, true)]);
        frame(&mut view, vec![Event::PointerMoved(pos2(300.0, y))]);
        frame(&mut view, vec![Event::PointerMoved(pos2(350.0, y))]);
        frame(&mut view, vec![button(350.0, false)]);
        let period = view.selection.clone().expect("a selected period");
        let share = (period.end - period.start) as f64 / view.log.length as f64;
        assert!((0.35..0.5).contains(&share), "{share}");
        assert_ne!(view.table[0].recent, "—");
        let exported = view.markdown();
        assert!(exported.contains("Selection: "));
        assert!(exported.contains("Sent to driver · Real gap vs previous gap — p95"));
        assert!(exported.contains("Shown on screen · Real gap vs previous gap — p95"));
        assert!(exported.contains("GPU cost · Real GPU copy — p99"));
        frame(&mut view, vec![button(200.0, true)]);
        frame(&mut view, vec![button(200.0, false)]);
        assert_eq!(view.selection, None);
        assert_eq!(view.table[0].recent, "—");
    }

    #[test]
    fn times_and_steps_are_round() {
        assert_eq!(clock(64.25, 1), "1:04.2");
        assert_eq!(clock(5.0, 0), "0:05");
        assert_eq!(step(100.0, 3.0, &[]), 50.0);
        assert_eq!(step(100.0, 3.0, &[30.0, 60.0]), 60.0);
    }
}
