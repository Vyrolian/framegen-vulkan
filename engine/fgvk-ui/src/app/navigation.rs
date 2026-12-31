use crate::theme;
use egui::{vec2, Atom, Button, Color32, IdSalt, Rect, RichText, Stroke, StrokeKind, Ui};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(super) enum Page {
    #[default]
    Profiles,
    Global,
    Logs,
    Themes,
}

impl Page {
    pub(super) fn title(self) -> &'static str {
        match self {
            Self::Profiles => "Game profiles",
            Self::Global => "Global settings",
            Self::Logs => "Log analyzer",
            Self::Themes => "Themes",
        }
    }

    fn icon(self, ui: &Ui, rect: Rect, color: Color32) {
        let p = ui.painter();
        let c = rect.center();
        let line = Stroke::new(1.5, color);
        match self {
            Self::Profiles => {
                for x in [-4.5, 4.5] {
                    for y in [-4.5, 4.5] {
                        p.rect_stroke(
                            Rect::from_center_size(c + vec2(x, y), vec2(7., 7.)),
                            2,
                            line,
                            StrokeKind::Inside,
                        );
                    }
                }
            }
            Self::Global => {
                for (y, x) in [(-5., -3.), (0., 4.), (5., -1.)] {
                    p.line_segment([c + vec2(-8., y), c + vec2(8., y)], line);
                    p.circle_filled(c + vec2(x, y), 2., color);
                }
            }
            Self::Logs => {
                for (x, y) in [(-6., 0.), (-2., -7.), (2., -2.), (6., -5.)] {
                    p.line_segment([c + vec2(x, y), c + vec2(x, 7.)], Stroke::new(2.5, color));
                }
            }
            Self::Themes => {
                p.circle_stroke(c, 7.5, line);
                for (x, y) in [(-3., -2.), (3., -2.), (0., 3.)] {
                    p.circle_filled(c + vec2(x, y), 1.65, color);
                }
            }
        }
    }
}

pub(super) fn sidebar(ui: &mut Ui, current: Page) -> Page {
    let palette = theme::current(ui.ctx());
    let mut next = current;
    egui::Panel::left("navigation")
        .resizable(false)
        .exact_size(172.)
        .show_separator_line(false)
        .frame(
            egui::Frame::new()
                .fill(palette.mantle)
                .inner_margin(egui::Margin::symmetric(6, 10)),
        )
        .show(ui, |ui| {
            ui.add_space(6.);
            ui.horizontal(|ui| {
                ui.add_space(6.);
                let (r, _) = ui.allocate_exact_size(vec2(24., 24.), egui::Sense::hover());
                for offset in [0., 5.] {
                    let rect =
                        Rect::from_min_size(r.min + vec2(offset, 7. - offset), vec2(18., 14.));
                    ui.painter().rect(
                        rect,
                        3,
                        palette.mantle,
                        Stroke::new(2., palette.accent),
                        StrokeKind::Inside,
                    );
                }
                ui.label(RichText::new("fgvk").strong().size(21.));
            });
            ui.add_space(15.);
            for page in [Page::Profiles, Page::Global, Page::Logs, Page::Themes] {
                let selected = current == page;
                let color = if selected {
                    palette.accent
                } else {
                    palette.text
                };
                let id = IdSalt::new(page);
                let label = RichText::new(page.title()).color(color);
                let row = Button::selectable(
                    selected,
                    (Atom::custom(id, [18., 18.]), label, Atom::grow()),
                )
                .wrap_mode(egui::TextWrapMode::Extend)
                .min_size(vec2(ui.available_width(), 36.))
                .corner_radius(6)
                .atom_ui(ui);
                if let Some(rect) = row.rect(id) {
                    page.icon(ui, rect, color);
                }
                if row.response.clicked() {
                    next = page;
                }
            }
        });
    next
}

#[test]
fn sidebar_labels_fit_one_line_and_selected_rows_have_equal_size() {
    let ctx = egui::Context::default();
    theme::apply(&ctx, &theme::current(&ctx));
    let highlight = ctx.global_style().visuals.selection.bg_fill;
    for page in [Page::Profiles, Page::Global, Page::Logs, Page::Themes] {
        let mut output = ctx.run_ui(Default::default(), |ui| {
            sidebar(ui, page);
        });
        output.textures_delta.clear();
        let row = output
            .shapes
            .iter()
            .find_map(|s| match &s.shape {
                egui::Shape::Rect(r) if r.fill == highlight => Some(r.rect),
                _ => None,
            })
            .expect("selected sidebar button");
        assert_eq!(row.size(), vec2(160., 36.), "{page:?}");
        let text = output
            .shapes
            .iter()
            .find_map(|s| match &s.shape {
                egui::Shape::Text(t) if t.galley.text() == page.title() => Some(t),
                _ => None,
            })
            .unwrap();
        assert_eq!(text.galley.rows.len(), 1, "{page:?}");
        let label = text.galley.rect.translate(text.pos.to_vec2());
        assert!(row.contains_rect(label), "{page:?} {row:?} {label:?}");
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(super) enum LogPage {
    #[default]
    Saved,
    Live,
    Logging,
}

impl LogPage {
    pub(super) fn tabs(&mut self, ui: &mut Ui) {
        ui.horizontal_wrapped(|ui| {
            ui.selectable_value(self, Self::Saved, "Saved logs");
            ui.selectable_value(self, Self::Live, "Live readings");
            ui.selectable_value(self, Self::Logging, "Logging");
        });
    }
}
