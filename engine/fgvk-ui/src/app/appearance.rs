use super::{hint, section, App};
use crate::theme::{self, Accent, Flavour};
use crate::themes::Note;
use egui::{vec2, Color32, CornerRadius, Label, RichText, Sense, Ui};

impl App {
    /// Theme and Catppuccin accent, saved in `ui.toml`. A change applies at once.
    pub(super) fn appearance(&mut self, ui: &mut Ui) {
        let palette = theme::current(ui.ctx());
        section(ui, "Color scheme");

        let mut index = self.themes.selected();
        let mut accent = self.themes.accent();
        let mut reload = false;
        ui.horizontal(|ui| {
            egui::ComboBox::from_id_salt("theme")
                .width(200.0)
                .selected_text(self.themes.current().name.as_str())
                .show_ui(ui, |ui| {
                    for (position, listed) in self.themes.themes().iter().enumerate() {
                        ui.selectable_value(&mut index, position, listed.name.as_str());
                    }
                });
            reload = ui.button("Reload themes").clicked();
        });
        if index != self.themes.selected() {
            self.themes.select(index);
            self.theme_changed(ui.ctx());
        }

        let flavour: Option<Flavour> = self.themes.flavour();
        if let (Some(flavour), true) = (flavour, self.themes.current().follows_accent_setting()) {
            ui.horizontal(|ui| {
                egui::ComboBox::from_id_salt("accent")
                    .width(160.0)
                    .selected_text(accent.label())
                    .show_ui(ui, |ui| {
                        for choice in Accent::ALL {
                            ui.horizontal(|ui| {
                                swatch(ui, flavour.accent(choice));
                                ui.selectable_value(&mut accent, choice, choice.label());
                            });
                        }
                    });
            });
            if accent != self.themes.accent() {
                self.themes.set_accent(accent);
                self.theme_changed(ui.ctx());
            }
        }

        ui.horizontal_wrapped(|ui| {
            hint(ui, "Themes folder:");
            match self.themes.folder() {
                Ok(folder) => {
                    ui.add(
                        Label::new(
                            RichText::new(folder.display().to_string())
                                .small()
                                .color(palette.subtext0),
                        )
                        .selectable(true),
                    );
                }
                Err(message) => {
                    ui.label(RichText::new(message.as_str()).small().color(palette.error));
                }
            }
        });
        hint(
            ui,
            "Add a .toml file to this folder, then press Reload themes. The example is in share/doc/framegen-vulkan/themes.",
        );
        for note in self.themes.notes() {
            note_line(ui, note);
        }
        if reload {
            self.themes.reload();
            self.sync_theme(ui.ctx());
        }
    }

    /// Applies the catalogue's palette when the frame does not use it yet. The frame is then drawn
    /// again, so the change shows at once.
    pub(super) fn sync_theme(&self, ctx: &egui::Context) {
        let palette = self.themes.palette();
        if theme::current(ctx) != palette {
            theme::apply(ctx, &palette);
            ctx.request_discard("theme changed");
        }
    }

    /// Applies a changed theme and saves the choice. A failed save shows in the footer.
    fn theme_changed(&mut self, ctx: &egui::Context) {
        self.sync_theme(ctx);
        let result = self.themes.save();
        self.report(result);
    }
}

fn note_line(ui: &mut Ui, note: &Note) {
    let palette = theme::current(ui.ctx());
    let color = if note.problem {
        palette.error
    } else {
        palette.subtext0
    };
    ui.label(RichText::new(note.text.as_str()).small().color(color));
}

/// A small filled square in `color`, drawn beside a name in a list.
fn swatch(ui: &mut Ui, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(vec2(12.0, 12.0), Sense::hover());
    ui.painter().rect_filled(rect, CornerRadius::same(3), color);
}
