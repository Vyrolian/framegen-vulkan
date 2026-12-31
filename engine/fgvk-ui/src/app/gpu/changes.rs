//! Copying timing choices is independent of retiring an old GPU.
use super::{hint, known_names, name_id, theme, App, Settings, Ui};
use crate::{config::GpuChange, tuning::Tuning};
use std::collections::BTreeSet;

impl App {
    pub(in crate::app) fn copy_settings(
        &mut self,
        ui: &mut Ui,
        settings: &Settings,
        gpu: &str,
        tuning: &mut Tuning,
    ) {
        let mut sources = known_names(
            settings,
            self.queues.detected().unwrap_or_default(),
            &self.live.mismatches,
        );
        sources.remove(gpu);
        if self
            .pacing_source
            .as_deref()
            .is_some_and(|s| !sources.contains(s))
        {
            self.pacing_source = None;
        }
        ui.horizontal_wrapped(|ui| {
            ui.add_enabled_ui(!sources.is_empty(), |ui| {
                theme::dropdown("pacing_source")
                    .width((ui.available_width() - 72.).clamp(170., 320.))
                    .truncate()
                    .selected_text(
                        self.pacing_source
                            .clone()
                            .unwrap_or_else(|| "Copy settings from…".into()),
                    )
                    .show_ui(ui, |ui| {
                        for name in sources {
                            ui.selectable_value(
                                &mut self.pacing_source,
                                Some(name.to_owned()),
                                name,
                            );
                        }
                    });
            })
            .response
            .on_disabled_hover_text("No other GPU settings available.");
            if let Some(source) = &self.pacing_source {
                let other = settings
                    .gpus
                    .get(source)
                    .unwrap_or(&settings.advanced)
                    .tuning;
                if ui
                    .add_enabled(other != *tuning, egui::Button::new("Copy"))
                    .on_disabled_hover_text("Both GPUs already have the same pacing settings.")
                    .clicked()
                {
                    *tuning = other;
                    self.pacing_source = None;
                }
            }
        });
        if let Some(source) = &self.pacing_source {
            hint(ui, &format!("Copy only the pacing settings from {source} to {gpu}. Frame output and profiles stay unchanged."));
        }
    }

    /// Only show retirement actions after a successful scan. A running game
    /// may be using a driver that the launcher's Vulkan loader cannot see.
    pub(super) fn manage_gpu(&mut self, ui: &mut Ui, settings: &Settings, name: &str) -> bool {
        let cards = self.queues.detected();
        if cards.is_none_or(|cards| cards.iter().any(|c| c.name == name))
            || self.live.routes.is_some_and(|r| r.gpu == name_id(name))
            || self.live.mismatches.iter().any(|m| m.actual == name)
            || (!settings.gpus.contains_key(name) && settings.assigned_to(name).next().is_none())
        {
            self.gpu_change = None;
            return false;
        }
        let targets: BTreeSet<_> = cards
            .unwrap_or_default()
            .iter()
            .map(|c| c.name.as_str())
            .chain(self.live.mismatches.iter().map(|m| m.actual.as_str()))
            .collect();
        let Some(change) = &mut self.gpu_change else {
            ui.horizontal_wrapped(|ui| {
                if let Some(first) = targets.first() {
                    if ui.button("Migrate to…").clicked() {
                        self.gpu_change = Some(GpuChange::Migrate {
                            to: (*first).to_owned(),
                            replace: false,
                        });
                    }
                }
                if ui.button("Forget GPU…").clicked() {
                    self.gpu_change = Some(GpuChange::Forget);
                }
            });
            return self.gpu_change.is_some();
        };
        let (confirm, cancel) = ui.group(|ui| {
            let (action, enabled) = match change {
                GpuChange::Forget => {
                    ui.strong(format!("Forget {name}?"));
                    hint(ui, "This removes its saved settings and switches its assigned profiles to Auto.");
                    ("Forget GPU", true)
                }
                GpuChange::Migrate { to, replace } => {
                    ui.strong(format!("Migrate from {name} to"));
                    let old = to.clone();
                    theme::dropdown("migration_target")
                        .width(ui.available_width().min(330.))
                        .truncate()
                        .selected_text(old.clone())
                        .show_ui(ui, |ui| {
                            for &target in &targets {
                                ui.selectable_value(to, target.to_owned(), target);
                            }
                        });
                    if old != *to {
                        *replace = false;
                    }
                    let saved = settings.gpus.contains_key(name);
                    let conflict = saved && settings.gpus.contains_key(to);
                    if saved {
                        hint(ui, "Moves this GPU’s output settings, pacing and assigned profiles to the selected GPU.");
                    } else {
                        hint(ui, "Moves the assigned profiles. The destination GPU keeps its settings.");
                    }
                    if conflict {
                        ui.checkbox(replace, format!("Replace the existing settings for {to}"));
                    }
                    ("Migrate", targets.contains(to.as_str()) && (!conflict || *replace))
                }
            };
            for profile in settings.assigned_to(name) {
                ui.label(format!("• {}", profile.key.name));
            }
            ui.horizontal_wrapped(|ui| {
                let confirm = ui.add_enabled(enabled, egui::Button::new(action)).clicked();
                (confirm, ui.button("Cancel").clicked())
            }).inner
        }).inner;
        if confirm {
            let result = self.config.change_gpu(settings, name, change);
            if result.is_ok() {
                self.queues.editing = match change {
                    GpuChange::Forget => None,
                    GpuChange::Migrate { to, .. } => Some(to.clone()),
                };
            }
            self.report(result);
        }
        if confirm || cancel {
            self.gpu_change = None;
            self.pacing_source = None;
        }
        true
    }
}

#[test]
fn copying_between_two_installed_gpus_changes_only_the_destination_timing() {
    use crate::{config::ConfigView, queues::Probe, themes::Catalog};
    let path = std::env::temp_dir().join(format!(
        "fgvk-copy-settings-{}-{}.toml",
        std::process::id(),
        std::time::UNIX_EPOCH.elapsed().unwrap().as_nanos()
    ));
    std::fs::write(
        &path,
        r#"version=2
[gpu_settings.First]
output_route="compute"
copy_queue="encode"
buffer_copy=false
midpoint_history=0
pacing_gpu_prediction=1
[gpu_settings.Second]
compatibility=true
output_route="graphics"
buffer_copy=true
cadence_history=31
target_wake_history=5
target_late_grace=false
pacing_gpu_prediction=0
[[profile]]
name="Game"
gpu="Second"
"#,
    )
    .unwrap();
    let ctx = egui::Context::default();
    let themes = Catalog::open(Err(String::new()), Err(String::new()));
    theme::apply(&ctx, &themes.palette());
    ctx.all_styles_mut(|s| s.animation_time = 0.);
    let mut app = App::new(Ok(path), None, Err(String::new()), themes);
    app.queues = Probe::with_report("queues-v1 1 1 1 1 1 First\nqueues-v1 0 1 0 1 1 Second");
    let read = |app: &App| match app.config.view() {
        ConfigView::Ready(settings) => settings,
        _ => panic!("missing test config"),
    };
    let mut expected = read(&app);
    let draw = |app: &mut App, events| {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(340., 1550.),
            )),
            events,
            ..Default::default()
        };
        let settings = read(app);
        let mut output = ctx.run_ui(input, |ui| app.advanced(ui, &settings));
        output.textures_delta.clear();
        output
            .shapes
            .into_iter()
            .filter_map(|s| {
                let egui::Shape::Text(t) = s.shape else {
                    return None;
                };
                let rect = t.galley.rect.translate(t.pos.to_vec2());
                assert!(rect.right() <= 341., "{} {rect:?}", t.galley.text());
                Some((t.galley.text().to_owned(), rect.center()))
            })
            .collect::<Vec<_>>()
    };
    let mut labels = draw(&mut app, vec![]);
    for label in ["Copy settings from…", "Second", "Copy"] {
        assert_eq!(read(&app), expected);
        assert!(!labels
            .iter()
            .any(|(s, _)| matches!(s.as_str(), "Migrate to…" | "Forget GPU…")));
        let pos = labels
            .iter()
            .rev()
            .find(|(s, _)| s == label)
            .unwrap_or_else(|| panic!("missing {label} in {labels:?}"))
            .1;
        let click = |pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        };
        draw(&mut app, vec![egui::Event::PointerMoved(pos), click(true)]);
        draw(&mut app, vec![click(false)]);
        labels = draw(&mut app, vec![]);
    }
    expected.gpus.get_mut("First").unwrap().tuning = expected.gpus["Second"].tuning;
    assert_eq!(read(&app), expected);
}
