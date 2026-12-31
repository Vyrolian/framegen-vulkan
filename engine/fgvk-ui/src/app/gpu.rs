//! A profile restricts where generation may run. The global selector only
//! chooses which card's renderer settings the user is editing.
mod changes;

use super::{hint, App};
use crate::{
    config::{Profile, Settings},
    queues::{Active, Card},
    theme,
    tuning::name_id,
};
use egui::Ui;
use std::collections::BTreeSet;

fn known_names<'a>(
    settings: &'a Settings,
    cards: &'a [Card],
    mismatches: &'a [crate::live::Mismatch],
) -> BTreeSet<&'a str> {
    cards
        .iter()
        .map(|c| c.name.as_str())
        .chain(settings.gpus.keys().map(String::as_str))
        .chain(settings.profiles.iter().filter_map(|p| p.gpu.as_deref()))
        .chain(mismatches.iter().map(|m| m.actual.as_str()))
        .collect()
}

fn picker(
    ui: &mut Ui,
    current: Option<&str>,
    auto: Option<&str>,
    settings: &Settings,
    cards: &[Card],
    mismatches: &[crate::live::Mismatch],
) -> Option<String> {
    let mut selected = current.map(str::to_owned);
    ui.horizontal_wrapped(|ui| {
        ui.label("GPU");
        let label = current.or(auto).unwrap_or("Select a GPU");
        theme::dropdown("gpu")
            .width(ui.available_width().min(330.))
            .selected_text(label.to_owned())
            .truncate()
            .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
            .show_ui(ui, |ui| {
                if let Some(label) = auto {
                    if ui.selectable_value(&mut selected, None, label).clicked() {
                        ui.close();
                    }
                }
                // Include disconnected GPUs and old profile restrictions.
                let mut names = known_names(settings, cards, mismatches);
                names.extend(current);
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
            Some("Auto (game GPU)"),
            settings,
            cards.unwrap_or_default(),
            &self.live.mismatches,
        );
        if selected.is_some() {
            hint(
                ui,
                "This profile runs only on the selected GPU. The game chooses its own GPU.",
            );
        } else {
            hint(
                ui,
                "This profile uses the settings for the GPU chosen by the game.",
            );
        }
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
        } else if let Some(card) = self
            .live
            .routes
            .filter(|v| v.profile == profile_id)
            .and_then(|v| cards?.iter().find(|c| c.matches(v.gpu)))
        {
            hint(ui, &format!("Running on {}", card.name));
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
    ) -> Option<(String, Option<Card>)> {
        let current = self.queues.editing.take();
        let report = self.queues.poll(ui.ctx());
        let cards = report.unwrap_or_default();
        // Pick once. A later live report must never redirect an edit.
        let initial = current.as_deref().or_else(|| {
            let cards = report?;
            cards
                .iter()
                .find(|c| live.is_some_and(|r| c.matches(r.gpu)))
                .or_else(|| cards.first())
                .map(|c| c.name.as_str())
                .or_else(|| settings.gpus.keys().next().map(String::as_str))
                .or_else(|| settings.profiles.iter().find_map(|p| p.gpu.as_deref()))
        });
        let selected = picker(ui, initial, None, settings, cards, &self.live.mismatches);
        let card = cards
            .iter()
            .find(|c| Some(&c.name) == selected.as_ref())
            .cloned();
        if report.is_none() {
            hint(ui, "Checking GPU queues…");
        } else if card.is_none() {
            ui.horizontal_wrapped(|ui| {
                if selected.is_none() {
                    hint(
                        ui,
                        "Select a GPU or enter its Vulkan name to edit settings.",
                    );
                } else {
                    hint(ui, "GPU unavailable for preview.");
                }
                if ui.small_button("Retry").clicked() {
                    self.queues.refresh(ui.ctx());
                }
            });
        }
        let name = selected?;
        if current.as_deref() != Some(&name) {
            self.gpu_change = None;
            self.pacing_source = None;
        }
        self.queues.editing = Some(name.clone());
        if self.manage_gpu(ui, settings, &name) {
            return None;
        }
        Some((name, card))
    }
}
