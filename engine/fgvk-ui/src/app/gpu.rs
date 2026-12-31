//! A profile restricts where generation may run. The global selector only
//! chooses which card's renderer settings the user is editing.
use super::{hint, App};
use crate::{
    config::{Profile, Settings},
    queues::{Active, Card},
    theme,
    tuning::name_id,
};
use egui::Ui;
use std::collections::BTreeSet;

fn picker(
    ui: &mut Ui,
    current: Option<&str>,
    default: &str,
    settings: &Settings,
    cards: &[Card],
    mismatches: &[crate::live::Mismatch],
) -> Option<String> {
    let mut selected = current.map(str::to_owned);
    ui.horizontal_wrapped(|ui| {
        ui.label("GPU");
        let label = current.unwrap_or(default);
        theme::dropdown("gpu")
            .width(ui.available_width().min(330.))
            .selected_text(label.to_owned())
            .truncate()
            .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
            .show_ui(ui, |ui| {
                if ui.selectable_value(&mut selected, None, default).clicked() {
                    ui.close();
                }
                // Include disconnected GPUs and old profile restrictions.
                let names: BTreeSet<_> = cards
                    .iter()
                    .map(|c| c.name.as_str())
                    .chain(settings.gpus.keys().map(String::as_str))
                    .chain(settings.profiles.iter().filter_map(|p| p.gpu.as_deref()))
                    .chain(mismatches.iter().map(|m| m.actual.as_str()))
                    .chain(current)
                    .collect();
                for name in names {
                    if ui
                        .selectable_value(&mut selected, Some(name.to_owned()), name)
                        .clicked()
                    {
                        ui.close();
                    }
                }
                // A game runtime may expose drivers the native UI cannot see.
                ui.separator();
                let id = ui.scope_id().with("gpu-name");
                let mut draft = ui
                    .data_mut(|d| d.remove_temp::<String>(id))
                    .unwrap_or_default();
                ui.horizontal(|ui| {
                    let entry = ui.add(
                        egui::TextEdit::singleline(&mut draft)
                            .desired_width((ui.available_width() - 65.).max(125.))
                            .hint_text("Exact Vulkan GPU name"),
                    );
                    let enter = entry.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    let name = draft.trim();
                    let valid =
                        !name.is_empty() && name.len() < 256 && !name.chars().any(char::is_control);
                    if (ui.add_enabled(valid, egui::Button::new("Use")).clicked() || enter) && valid
                    {
                        selected = Some(name.to_owned());
                        draft.clear();
                        ui.close();
                    }
                });
                ui.data_mut(|d| d.insert_temp(id, draft));
            })
            .response
            .on_hover_text(label);
    });
    selected
}

impl App {
    pub(super) fn profile_gpu(&mut self, ui: &mut Ui, settings: &Settings, profile: &Profile) {
        let cards = self.queues.poll(ui.ctx());
        let selected = picker(
            ui,
            profile.gpu.as_deref(),
            "Auto (game GPU)",
            settings,
            cards.unwrap_or_default(),
            &self.live.mismatches,
        );
        let profile_id = name_id(&profile.key.name);
        if let Some(warning) = self
            .live
            .mismatches
            .iter()
            .find(|m| m.profile == profile_id)
        {
            ui.colored_label(theme::current(ui.ctx()).error, format!(
                "Running on the wrong GPU. The game is using {}. This profile required {} at launch. Frame generation is off.",
                warning.actual, warning.required
            ));
            hint(
                ui,
                "Restart the game on the required GPU or select Auto and restart.",
            );
        } else if let Some(name) = &selected {
            if cards.is_some_and(|cards| !cards.iter().any(|c| c.name == *name)) {
                hint(
                    ui,
                    "This launcher can’t see the selected GPU. Check the game’s Vulkan drivers.",
                );
            }
            hint(
                ui,
                "Frame generation only runs on this GPU. The game chooses its GPU at launch.",
            );
        } else if let Some(card) = self
            .live
            .routes
            .filter(|v| v.profile == profile_id)
            .and_then(|v| cards?.iter().find(|c| c.matches(v.gpu)))
        {
            hint(ui, &format!("Running on {}", card.name));
        } else {
            hint(ui, "Uses the global settings for the GPU the game runs on.");
        }
        if selected != profile.gpu {
            let result = self.config.set_gpu(&profile.key, selected.as_deref());
            self.report(result);
        }
    }

    pub(super) fn global_gpu(
        &mut self,
        ui: &mut Ui,
        settings: &Settings,
        live: Option<Active>,
    ) -> Option<Card> {
        let current = self.queues.editing.clone();
        let report = self.queues.poll(ui.ctx());
        let cards = report.unwrap_or_default();
        let selected = picker(
            ui,
            current.as_deref(),
            "Shared defaults",
            settings,
            cards,
            &self.live.mismatches,
        );
        let card = if let Some(name) = &selected {
            cards.iter().find(|c| c.name == *name)
        } else {
            let eligible = |c: &&Card| !settings.gpus.contains_key(&c.name);
            cards
                .iter()
                .filter(eligible)
                .find(|c| live.is_some_and(|r| c.matches(r.gpu)))
                .or_else(|| cards.iter().find(eligible))
        }
        .cloned();
        if report.is_none() {
            hint(ui, "Checking GPU queues…");
        } else if card.is_none() && (selected.is_some() || cards.is_empty()) {
            ui.horizontal_wrapped(|ui| {
                hint(ui, "GPU unavailable for preview.");
                if ui.small_button("Retry").clicked() {
                    self.queues.refresh(ui.ctx());
                }
            });
        }
        if let Some(name) = &selected {
            if settings.gpus.contains_key(name) {
                if ui
                    .small_button("Restore shared defaults")
                    .on_hover_text("Discard this GPU’s custom output, copy and pacing settings.")
                    .clicked()
                {
                    let result = self.config.use_shared(name);
                    self.report(result);
                }
            } else {
                hint(
                    ui,
                    "Using shared defaults. Your first edit saves a separate set for this GPU.",
                );
            }
        } else {
            hint(ui, "Applies to GPUs without custom settings.");
            if let Some(card) = &card {
                hint(ui, &format!("Auto preview · {}", card.name));
            }
        }
        self.queues.editing = selected;
        card
    }
}
