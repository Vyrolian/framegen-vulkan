use super::App;
use crate::config::Profile;
use crate::picker::Picker;
use crate::processes;
use crate::theme;
use egui::text::{LayoutJob, TextWrapping};
use egui::{
    pos2, vec2, Align, CornerRadius, Key, Layout, Margin, Rect, RichText, Sense, Stroke, TextStyle,
    Ui, UiBuilder,
};

const ROW_HEIGHT: f32 = 26.0;
/// Entry text starts this far inside its row.
const ROW_TEXT_INSET: f32 = 8.0;
/// Outer width of the games box. A narrower space shrinks the box to fit.
const GAMES_BOX_WIDTH: f32 = 380.0;
/// Space between an entry's name and its Remove button.
const REMOVE_GAP: f32 = 2.0;
const NO_GAMES: &str = "No games yet. Add an executable name or pick a running program.";

impl App {
    pub(super) fn games(&mut self, ui: &mut Ui, profile: &Profile) {
        let remove = games_box(ui, &profile.active_in);
        ui.add_space(4.0);

        let (add, pick) = ui
            .horizontal_wrapped(|ui| {
                let response = ui.add(
                    egui::TextEdit::singleline(&mut self.new_game)
                        .desired_width(220.0)
                        .hint_text("Game.exe"),
                );
                let enter =
                    response.lost_focus() && ui.input(|input| input.key_pressed(Key::Enter));
                let add = enter || ui.button("Add").clicked();
                let pick = ui.button("Pick running…").clicked();
                (add, pick)
            })
            .inner;

        if add {
            self.add_game(profile);
        }
        if pick && self.picker.is_none() {
            self.picker = Some(Picker::new());
        }
        if let Some(index) = remove {
            let mut entries = profile.active_in.clone();
            entries.remove(index);
            let result = self.config.set_active_in(&profile.key, &entries);
            self.report(result);
        }
        self.picker_window(ui.ctx(), profile);
    }

    /// Shows the picker for the selected profile and adds the entries the user clicked.
    fn picker_window(&mut self, ctx: &egui::Context, profile: &Profile) {
        let Some(picker) = self.picker.as_mut() else {
            return;
        };
        let outcome = picker.show(ctx, &profile.active_in);
        if outcome.closed {
            self.picker = None;
        }
        self.add_picked(profile, &outcome.picked);
    }

    /// Adds picked entries in one write, skipping any already in the profile. Nothing is written
    /// when every picked entry is already there.
    fn add_picked(&mut self, profile: &Profile, picked: &[String]) {
        let entries = processes::with_added(&profile.active_in, picked);
        if entries.len() == profile.active_in.len() {
            return;
        }
        let result = self.config.set_active_in(&profile.key, &entries);
        self.report(result);
    }

    fn add_game(&mut self, profile: &Profile) {
        let entry = self.new_game.trim().to_owned();
        if entry.is_empty() {
            return;
        }
        if profile.active_in.contains(&entry) {
            self.new_game.clear();
            return;
        }
        let mut entries = profile.active_in.clone();
        entries.push(entry);
        let result = self.config.set_active_in(&profile.key, &entries);
        if result.is_ok() {
            self.new_game.clear();
        }
        self.report(result);
    }
}

/// The boxed list of executable names. Returns the index of the entry whose Remove button was
/// clicked.
fn games_box(ui: &mut Ui, entries: &[String]) -> Option<usize> {
    let palette = theme::current(ui.ctx());
    let mut remove = None;
    let frame = egui::Frame::NONE
        .fill(palette.mantle)
        .stroke(Stroke::new(1.0, palette.surface0))
        .corner_radius(CornerRadius::same(6))
        .inner_margin(Margin::same(4));
    // The box is GAMES_BOX_WIDTH wide, or as wide as the space when that is smaller. Its rows get
    // the width left inside the padding and the stroke.
    let outer_width = ui.available_width().min(GAMES_BOX_WIDTH);
    let inner_width = (outer_width - frame.total_margin().sum().x).max(0.0);
    frame.show(ui, |ui| {
        ui.set_width(inner_width);
        if entries.is_empty() {
            ui.horizontal_wrapped(|ui| {
                ui.add_space(ROW_TEXT_INSET);
                ui.label(RichText::new(NO_GAMES).small().color(palette.subtext0));
            });
            return;
        }
        // Rows touch each other, so the box's own item spacing does not apply between them.
        ui.spacing_mut().item_spacing.y = 0.0;
        for (index, entry) in entries.iter().enumerate() {
            if game_row(ui, index, entry) {
                remove = Some(index);
            }
        }
    });
    remove
}

/// One entry row: the name on the left and a Remove button on the right, shown on every row. The
/// name gets only the space the button leaves, so it never runs under the button. Returns true when
/// the button is clicked.
fn game_row(ui: &mut Ui, index: usize, entry: &str) -> bool {
    let palette = theme::current(ui.ctx());
    let (row, _) = ui.allocate_exact_size(vec2(ui.available_width(), ROW_HEIGHT), Sense::hover());
    let hovered = ui.rect_contains_pointer(row);

    let fill = if hovered {
        Some(palette.surface1)
    } else if index % 2 == 1 {
        Some(palette.stripe)
    } else {
        None
    };
    if let Some(fill) = fill {
        ui.painter().rect_filled(row, CornerRadius::same(4), fill);
    }

    // The button lays out right to left inside the row, so it keeps its own measured size, sits at
    // the right edge and is centred vertically. The row is already allocated, so this child adds no
    // space of its own.
    let mut right = ui.new_child(
        UiBuilder::new()
            .max_rect(row)
            .layout(Layout::right_to_left(Align::Center)),
    );
    let remove = right
        .small_button("Remove")
        .on_hover_text("Remove from this profile");

    let text_left = row.left() + ROW_TEXT_INSET;
    let text_rect = Rect::from_min_max(
        pos2(text_left, row.top()),
        pos2(
            (remove.rect.left() - REMOVE_GAP).max(text_left),
            row.bottom(),
        ),
    );
    name_text(ui, text_rect, index, entry);
    remove.clicked()
}

/// Paints an entry name inside `rect`, cut with an ellipsis when it does not fit. A cut name shows
/// its full text on hover.
fn name_text(ui: &mut Ui, rect: Rect, index: usize, entry: &str) {
    let palette = theme::current(ui.ctx());
    let font = TextStyle::Body.resolve(ui.style());
    let mut job = LayoutJob::simple_singleline(entry.to_owned(), font, palette.text);
    job.wrap = TextWrapping {
        max_width: rect.width(),
        max_rows: 1,
        break_anywhere: true,
        overflow_character: Some('…'),
    };
    let galley = ui.painter().layout_job(job);
    let elided = galley.elided;
    let pos = pos2(rect.left(), rect.center().y - galley.size().y / 2.0);
    ui.painter_at(rect).galley(pos, galley, palette.text);

    if elided {
        ui.interact(
            rect,
            ui.scope_id().with(("game-name", index)),
            Sense::hover(),
        )
        .on_hover_text(entry);
    }
}
