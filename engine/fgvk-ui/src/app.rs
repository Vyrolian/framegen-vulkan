//! The settings window. It renders typed snapshots from `config` and never touches TOML.

mod advanced;
mod appearance;
pub(crate) mod diagnostics;
mod games;
mod generation;
mod gpu;
mod navigation;

use navigation::{LogPage, Page};

use crate::capture_ui::Captures;
use crate::config::{
    Config, ConfigView, FpsMemory, Profile, ProfileKey, Settings, DEFAULT_PROFILE_DELETE,
};
use crate::dll_check;
use crate::launcher_conf::LauncherConf;
use crate::live;
use crate::picker::Picker;
use crate::state;
use crate::theme;
use crate::themes::Catalog;
use egui::{Button, Key, RichText, Ui};
use std::ops::RangeInclusive;
use std::path::PathBuf;
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant, SystemTime};

const POLL_INTERVAL: Duration = Duration::from_secs(1);
// egui sizes the glyph atlas to the reported texture limit, up to 16,384 pixels
// wide. Its portable 2,048-pixel default is enough for this text-only window.
const MAX_TEXTURE_SIDE: usize = 2048;

enum Status {
    Idle,
    Saved,
    Error(String),
}

enum NameTarget {
    New(Option<ProfileKey>),
    Rename(ProfileKey),
}

struct NameEdit {
    target: NameTarget,
    text: String,
    focus: bool,
}

pub struct App {
    page: Page,
    log_page: LogPage,
    config: Config,
    /// The standalone launcher's `launcher.conf`, which holds the Logging switches.
    launcher: LauncherConf,
    selected: usize,
    status: Status,
    name_edit: Option<NameEdit>,
    confirm_delete: Option<ProfileKey>,
    fps_memory: FpsMemory,
    /// Slider drafts exist only while a drag is in progress.
    fps_slider: Option<i64>,
    /// Number-box text exists only while the box has focus.
    fps_text: Option<String>,
    target_text: Option<String>,
    quality: Option<f64>,
    dll_text: Option<String>,
    dll_check: dll_check::Checker,
    queues: crate::queues::Probe,
    gpu_change: Option<crate::config::GpuChange>,
    pacing_source: Option<String>,
    /// Scroll to the Lossless Scaling section once.
    show_lossless: bool,
    /// The open file picker's answer: Some(path), or None when it was cancelled.
    dll_pick: Option<(ProfileKey, Receiver<Option<PathBuf>>)>,
    new_game: String,
    /// Exists only while the "Pick a running program" window is open for the selected profile.
    picker: Option<Picker>,
    last_poll: Instant,
    /// The Live section's renderer snapshot, refreshed with `last_poll`.
    live: live::Follower,
    captures: Captures,
    /// Where the selected profile's name is remembered. `None` when no state directory is known.
    state_path: Option<PathBuf>,
    /// The profile name last selected, or loaded from the state file at start.
    remembered: Option<String>,
    /// Set once the first configuration view with profiles has applied the remembered selection.
    restored: bool,
    /// Set once the first missing-file view has tried to create the file.
    auto_create_tried: bool,
    /// Set once the editor has tried to repair a missing default profile.
    default_repair_tried: bool,
    /// The theme list, the theme in use and the Catppuccin accent. Its palette is applied to egui.
    themes: Catalog,
}

impl App {
    pub fn new(
        path: Result<PathBuf, String>,
        state_path: Option<PathBuf>,
        launcher_path: Result<PathBuf, String>,
        themes: Catalog,
    ) -> Self {
        let remembered = state_path.as_deref().and_then(state::load);
        let uid = live::own_uid();
        Self {
            page: Page::default(),
            log_page: LogPage::default(),
            config: Config::open(path),
            launcher: LauncherConf::open(launcher_path),
            selected: 0,
            status: Status::Idle,
            name_edit: None,
            confirm_delete: None,
            fps_memory: FpsMemory::default(),
            fps_slider: None,
            fps_text: None,
            target_text: None,
            quality: None,
            dll_text: None,
            dll_check: dll_check::Checker::default(),
            queues: Default::default(),
            gpu_change: None,
            pacing_source: None,
            show_lossless: false,
            dll_pick: None,
            new_game: String::new(),
            picker: None,
            last_poll: Instant::now(),
            live: live::Follower::new(live::runtime_directories(uid.unwrap_or_default()), uid),
            captures: Captures::default(),
            state_path,
            remembered,
            restored: false,
            auto_create_tried: false,
            default_repair_tried: false,
            themes,
        }
    }

    /// Open on the profile whose DLL kept a game from starting.
    pub fn start_with(&mut self, profile: String) {
        self.page = Page::Profiles;
        self.remembered = Some(profile);
        self.show_lossless = true;
    }

    /// True while any edit is unsaved. External reloads wait until it clears.
    fn has_pending(&self) -> bool {
        self.name_edit.is_some()
            || self.fps_slider.is_some()
            || self.fps_text.is_some()
            || self.target_text.is_some()
            || self.quality.is_some()
            || self.dll_text.is_some()
    }

    fn select(&mut self, index: usize) {
        self.selected = index;
        self.confirm_delete = None;
        self.name_edit = None;
        self.clear_profile_drafts();
    }

    fn clear_profile_drafts(&mut self) {
        self.fps_slider = None;
        self.fps_text = None;
        self.target_text = None;
        self.quality = None;
        self.dll_text = None;
        // The picker adds to the selected profile, so it closes when that profile goes away.
        self.picker = None;
    }

    fn report(&mut self, result: Result<(), String>) {
        self.status = match result {
            Ok(()) => Status::Saved,
            Err(message) => Status::Error(message),
        };
    }

    fn open_name_editor(&mut self, target: NameTarget, text: String) {
        self.name_edit = Some(NameEdit {
            target,
            text,
            focus: true,
        });
        self.confirm_delete = None;
    }

    fn window(&mut self, ui: &mut Ui) {
        let current = self.page;
        let next = navigation::sidebar(ui, current);
        footer(ui, &self.status);
        let margin = if ui.available_width() < 470. { 10 } else { 18 };
        egui::CentralPanel::default()
            .frame(egui::Frame::central_panel(ui.style()).inner_margin(margin))
            .show(ui, |ui| self.content(ui));
        // Let edits observe focus loss before leaving. An in-page link
        // can also change the destination while we draw the content.
        if next != current {
            self.page = next;
        }
        if self.page != current {
            self.gpu_change = None;
            self.pacing_source = None;
            self.confirm_delete = None;
            self.picker = None;
            ui.ctx().request_repaint();
        }
    }

    fn content(&mut self, ui: &mut Ui) {
        ui.heading(self.page.title());
        if self.page == Page::Logs {
            self.log_page.tabs(ui);
        }
        ui.separator();
        egui::ScrollArea::vertical()
            .id_salt((
                self.page,
                (self.page == Page::Logs).then_some(self.log_page),
            ))
            .auto_shrink([false, false])
            .show(ui, |ui| {
                if self.page == Page::Themes {
                    return self.appearance(ui);
                }
                if self.page == Page::Logs {
                    return match self.log_page {
                        LogPage::Saved => self.captures.show(ui),
                        LogPage::Live => self.live_readings(ui),
                        LogPage::Logging => self.logging(ui),
                    };
                }
                match self.config.view() {
                    ConfigView::Missing(path) => {
                        if !self.auto_create_tried {
                            self.auto_create_tried = true;
                            let result = self.config.create_default();
                            self.report(result);
                        }
                        self.missing(ui, &path);
                    }
                    ConfigView::Invalid(message) => {
                        self.clear_profile_drafts();
                        invalid(ui, &message);
                    }
                    ConfigView::Ready(settings) if self.page == Page::Global => {
                        self.advanced(ui, &settings);
                    }
                    ConfigView::Ready(settings) => self.editor(ui, settings),
                }
            });
    }

    fn missing(&mut self, ui: &mut Ui, path: &str) {
        let palette = theme::current(ui.ctx());
        ui.add_space(8.0);
        ui.label("No configuration file yet.");
        ui.label(RichText::new(path).small().color(palette.subtext0));
        ui.add_space(8.0);
        if ui.button("Create").clicked() {
            let result = self.config.create_default();
            self.report(result);
        }
    }

    fn editor(&mut self, ui: &mut Ui, settings: Settings) {
        let profiles = &settings.profiles;
        let default_profile = &settings.default_profile;
        if !self.restored {
            self.select(initial_index(profiles, self.remembered.as_deref()));
            self.restored = true;
        }
        self.selected = self.selected.min(profiles.len().saturating_sub(1));
        let has_default = profiles
            .iter()
            .any(|profile| default_profile.as_deref() == Some(profile.key.name.as_str()));
        if !has_default && !profiles.is_empty() && !self.default_repair_tried {
            self.default_repair_tried = true;
            let result = self.config.ensure_default_profile();
            self.report(result);
        }

        section(ui, "Profile");
        self.profile_row(ui, profiles, default_profile.as_deref());
        self.name_editor(ui);
        self.delete_confirm(ui, profiles);

        match profiles.get(self.selected) {
            Some(profile) => {
                let is_default = default_profile.as_deref() == Some(profile.key.name.as_str());
                if ui
                    .add_enabled(!is_default, Button::new("Set as default"))
                    .clicked()
                {
                    let result = self.config.set_default_profile(&profile.key, true);
                    self.report(result);
                }
                self.profile_gpu(ui, &settings, profile);
                self.profile_fields(ui, profile);
                self.lossless(ui, profile);
                section(ui, "Precision");
                self.precision(ui, profile);
                self.live_switch(ui, profile);
            }
            None => {
                self.clear_profile_drafts();
                hint(ui, "No profiles. Use New to add one.");
            }
        }
    }

    fn profile_row(&mut self, ui: &mut Ui, profiles: &[Profile], default_profile: Option<&str>) {
        let shown = |profile: &Profile| {
            if default_profile == Some(profile.key.name.as_str()) {
                format!("{} (default)", profile.key.name)
            } else {
                profile.key.name.clone()
            }
        };
        let current = profiles
            .get(self.selected)
            .map_or_else(|| "No profiles".to_owned(), &shown);
        let rename_target = profiles
            .get(self.selected)
            .map(|profile| profile.key.clone());
        let selected_is_default = rename_target
            .as_ref()
            .is_some_and(|key| default_profile == Some(key.name.as_str()));
        let mut selected = self.selected;

        let (new_clicked, rename_clicked, delete_clicked) = ui
            .horizontal_wrapped(|ui| {
                theme::dropdown("profile")
                    .width(170.0)
                    .selected_text(current.as_str())
                    .show_ui(ui, |ui| {
                        for (index, profile) in profiles.iter().enumerate() {
                            ui.selectable_value(&mut selected, index, shown(profile));
                        }
                    });
                let new_clicked = ui.button("New").clicked();
                let rename_clicked = ui
                    .add_enabled(rename_target.is_some(), Button::new("Rename"))
                    .clicked();
                let delete_clicked = ui
                    .add_enabled(
                        profiles.len() > 1 && !selected_is_default,
                        Button::new("Delete"),
                    )
                    .on_disabled_hover_text(if selected_is_default {
                        DEFAULT_PROFILE_DELETE
                    } else {
                        "The last profile cannot be deleted."
                    })
                    .clicked();
                (new_clicked, rename_clicked, delete_clicked)
            })
            .inner;

        if selected != self.selected {
            self.select(selected);
        }
        if new_clicked {
            let name = default_name(profiles);
            let source = profiles
                .get(self.selected)
                .map(|profile| profile.key.clone());
            self.open_name_editor(NameTarget::New(source), name);
        }
        if let (true, Some(key)) = (rename_clicked, rename_target) {
            let name = key.name.clone();
            self.open_name_editor(NameTarget::Rename(key), name);
        }
        if delete_clicked {
            self.confirm_delete = profiles.get(self.selected).map(|p| p.key.clone());
        }
    }

    fn name_editor(&mut self, ui: &mut Ui) {
        let Some(mut edit) = self.name_edit.take() else {
            return;
        };
        let (confirm, cancel) = ui
            .horizontal(|ui| {
                let response = ui.add(
                    egui::TextEdit::singleline(&mut edit.text)
                        .desired_width(200.0)
                        .hint_text("Profile name"),
                );
                if edit.focus {
                    response.request_focus();
                    edit.focus = false;
                }
                let enter =
                    response.lost_focus() && ui.input(|input| input.key_pressed(Key::Enter));
                let confirm = enter || ui.button("OK").clicked();
                let cancel = ui.button("Cancel").clicked();
                (confirm, cancel)
            })
            .inner;
        if cancel {
            return;
        }
        if !confirm {
            self.name_edit = Some(edit);
            return;
        }
        match self.submit_name(&edit) {
            Ok(()) => self.report(Ok(())),
            Err(message) => {
                self.report(Err(message));
                self.name_edit = Some(edit);
            }
        }
    }

    fn submit_name(&mut self, edit: &NameEdit) -> Result<(), String> {
        match &edit.target {
            NameTarget::New(source) => {
                let key = self.config.add_profile(&edit.text, source.as_ref())?;
                self.select(key.index);
                Ok(())
            }
            NameTarget::Rename(key) => {
                let name = edit.text.trim();
                self.config.rename_profile(key, name)?;
                self.fps_memory.rename(&key.name, name);
                Ok(())
            }
        }
    }

    fn delete_confirm(&mut self, ui: &mut Ui, profiles: &[Profile]) {
        let Some(key) = self.confirm_delete.clone() else {
            return;
        };
        if profiles
            .get(self.selected)
            .is_none_or(|profile| profile.key != key)
        {
            self.confirm_delete = None;
            return;
        }
        let palette = theme::current(ui.ctx());
        let (delete, cancel) = ui
            .horizontal_wrapped(|ui| {
                ui.label(format!("Delete \"{}\"?", key.name));
                let delete = ui
                    .button(RichText::new("Delete").color(palette.error))
                    .clicked();
                let cancel = ui.button("Cancel").clicked();
                (delete, cancel)
            })
            .inner;
        if delete {
            let result = self.config.delete_profile(&key);
            if result.is_ok() {
                self.fps_memory.forget(&key.name);
                self.select(key.index.saturating_sub(1));
            }
            self.report(result);
        } else if cancel {
            self.confirm_delete = None;
        }
    }

    fn profile_fields(&mut self, ui: &mut Ui, profile: &Profile) {
        self.fps_memory
            .record(&profile.key.name, profile.base_fps_cap);

        section(ui, "Games");
        hint(
            ui,
            "Matches executable names, process names or path suffixes.",
        );
        self.games(ui, profile);

        section(ui, "Frame generation");
        self.frame_generation(ui, profile);
    }

    /// Saves the selected profile's name when it differs from the remembered one. This runs after
    /// the frame's edits, so a New or Rename is saved in the same frame. A failed save is logged,
    /// and the name counts as remembered anyway, so the write is not retried every frame.
    fn remember_selection(&mut self) {
        if !self.restored {
            return;
        }
        let ConfigView::Ready(settings) = self.config.view() else {
            return;
        };
        let Some(profile) = settings.profiles.get(self.selected) else {
            return;
        };
        let name = &profile.key.name;
        if self.remembered.as_ref() == Some(name) {
            return;
        }
        if let Some(path) = &self.state_path {
            if let Err(message) = state::save(path, name) {
                eprintln!("framegen-vulkan: {message}");
            }
        }
        self.remembered = Some(name.clone());
    }
}

impl eframe::App for App {
    fn raw_input_hook(&mut self, _ctx: &egui::Context, input: &mut egui::RawInput) {
        input.max_texture_side = input
            .max_texture_side
            .map(|side| side.min(MAX_TEXTURE_SIDE));
    }

    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        ctx.request_repaint_after(POLL_INTERVAL);
        if self.last_poll.elapsed() < POLL_INTERVAL {
            return;
        }
        self.last_poll = Instant::now();
        self.live.poll(SystemTime::now());
        if !self.has_pending() {
            if self.config.changed_on_disk() {
                self.config.reload();
                self.gpu_change = None;
                self.pacing_source = None;
                self.confirm_delete = None;
                self.picker = None;
                self.restored = false;
            }
            if self.launcher.changed_on_disk() {
                self.launcher.reload();
            }
        }
    }

    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        self.sync_theme(ui.ctx());
        self.window(ui);
        self.remember_selection();
    }
}

fn invalid(ui: &mut Ui, message: &str) {
    let palette = theme::current(ui.ctx());
    ui.add_space(8.0);
    ui.label(RichText::new("This configuration cannot be edited.").strong());
    ui.add_space(4.0);
    ui.label(RichText::new(message).color(palette.error));
    ui.add_space(8.0);
    ui.label(
        RichText::new("The file has not been changed. fgvk loads it again once it is valid.")
            .small()
            .color(palette.subtext0),
    );
}

/// Bottom panel with the separator and status line. Its height follows the message, so a wrapped
/// error stays visible. Idle keeps one text row, so "Saved" does not move the layout.
fn footer(ui: &mut Ui, status: &Status) {
    let mut frame = egui::Frame::side_top_panel(ui.style());
    frame.inner_margin.bottom = 10;
    let response = egui::Panel::bottom("footer")
        .frame(frame)
        .show(ui, |ui| status_line(ui, status))
        .response;

    // A panel is sized from the previous pass. When the footer height changes, request another
    // pass so the new height is used in this frame instead of one frame later.
    let id = ui.scope_id().with("footer_height");
    let height = response.rect.height();
    if ui.data(|data| data.get_temp::<f32>(id)) != Some(height) {
        ui.data_mut(|data| data.insert_temp(id, height));
        ui.ctx().request_discard("footer height changed");
    }
}

fn status_line(ui: &mut Ui, status: &Status) {
    let palette = theme::current(ui.ctx());
    match status {
        // An empty label lays out the same text row as a message, so the height matches exactly.
        Status::Idle => {
            ui.label("");
        }
        Status::Saved => {
            ui.label(RichText::new("Saved").color(palette.success));
        }
        Status::Error(message) => {
            ui.label(RichText::new(message.as_str()).color(palette.error));
        }
    }
}

fn section(ui: &mut Ui, title: &str) {
    let palette = theme::current(ui.ctx());
    ui.add_space(6.0);
    ui.label(RichText::new(title).strong().color(palette.accent));
}

fn hint(ui: &mut Ui, text: &str) {
    let palette = theme::current(ui.ctx());
    ui.label(RichText::new(text).small().color(palette.subtext0));
}

fn default_name(profiles: &[Profile]) -> String {
    let taken = |name: &str| profiles.iter().any(|profile| profile.key.name == name);
    if !taken("New profile") {
        return "New profile".to_owned();
    }
    (2..)
        .map(|number| format!("New profile {number}"))
        .find(|name| !taken(name.as_str()))
        .unwrap_or_default()
}

/// The profile to select first: the first one named like the remembered name, else the first one.
fn initial_index(profiles: &[Profile], remembered: Option<&str>) -> usize {
    remembered
        .and_then(|name| profiles.iter().position(|profile| profile.key.name == name))
        .unwrap_or(0)
}

fn parse_in_range(text: &str, label: &str, range: &RangeInclusive<i64>) -> Result<i64, String> {
    text.trim()
        .parse::<i64>()
        .ok()
        .filter(|value| range.contains(value))
        .ok_or_else(|| {
            format!(
                "{label} must be a whole number from {} to {}.",
                range.start(),
                range.end()
            )
        })
}

/// Text box that commits on Enter or focus loss. Returns the text at commit time.
fn text_commit(
    ui: &mut Ui,
    buffer: &mut Option<String>,
    shown: &str,
    width: f32,
    hint_text: &str,
) -> Option<String> {
    let mut text = buffer.take().unwrap_or_else(|| shown.to_owned());
    let response = ui.add(
        egui::TextEdit::singleline(&mut text)
            .desired_width(width)
            .hint_text(hint_text),
    );
    if response.lost_focus() {
        return Some(text);
    }
    if response.has_focus() {
        *buffer = Some(text);
    }
    None
}

/// Keeps a draft while a slider is dragged and returns the value once the interaction ends.
fn slider_commit<T>(draft: &mut Option<T>, value: T, response: &egui::Response) -> Option<T> {
    if response.dragged() {
        *draft = Some(value);
        None
    } else if response.drag_stopped() || response.changed() {
        *draft = None;
        Some(value)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Mode, ProfileKey};

    fn profile(name: &str) -> Profile {
        Profile {
            key: ProfileKey {
                index: 0,
                name: name.to_owned(),
            },
            active_in: Vec::new(),
            gpu: None,
            live_readings: None,
            mode: Mode::Fixed(2),
            flow_scale: 0.8,
            base_fps_cap: 0,
            target: 0,
            last_target: crate::config::DEFAULT_TARGET,
            performance_mode: false,
            dll: None,
            allow_fp16: false,
            optical_flow: true,
        }
    }

    #[test]
    fn wrong_gpu_warning_belongs_to_the_running_profile_only() {
        let ctx = egui::Context::default();
        let themes = Catalog::open(Err(String::new()), Err(String::new()));
        theme::apply(&ctx, &themes.palette());
        let mut app = App::new(Err(String::new()), None, Err(String::new()), themes);
        let mut pinned = profile("A");
        pinned.gpu = Some("Discrete GPU".into());
        let settings = Settings {
            profiles: vec![pinned, profile("B")],
            default_profile: Some("A".into()),
            advanced: Default::default(),
            gpus: Default::default(),
        };
        app.live.mismatches.push(live::Mismatch {
            profile: crate::tuning::name_id("A"),
            actual: "Integrated GPU".into(),
            required: "Discrete GPU".into(),
        });
        for game in &settings.profiles {
            let mut out = ctx.run_ui(Default::default(), |ui| {
                app.profile_gpu(ui, &settings, game)
            });
            out.textures_delta.clear();
            let words = out
                .shapes
                .iter()
                .filter_map(|s| match &s.shape {
                    egui::Shape::Text(t) => Some(t.galley.text()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join(" ");
            let warning = game.key.name == "A";
            assert_eq!(
                words.contains("Running on the wrong GPU"),
                warning,
                "{words}"
            );
            assert_eq!(words.contains("Integrated GPU"), warning);
            assert_eq!(words.contains("Discrete GPU"), warning);
            assert_eq!(words.contains("Auto (game GPU)"), !warning);
            assert_eq!(
                words.contains("This profile runs only on the selected GPU."),
                warning
            );
            assert_eq!(words.contains("The game chooses its own GPU."), warning);
            assert_eq!(
                words.contains("settings for the GPU chosen by the game"),
                !warning
            );
        }
    }

    #[test]
    fn target_fps_hides_the_fixed_limit_and_clears_its_drafts() {
        let ctx = egui::Context::default();
        let themes = Catalog::open(Err(String::new()), Err(String::new()));
        theme::apply(&ctx, &themes.palette());
        let mut app = App::new(Err(String::new()), None, Err(String::new()), themes);
        let mut game = profile("Game");
        game.base_fps_cap = 50;
        app.fps_text = Some("70".into());
        app.fps_slider = Some(70);
        for target in [160, 0] {
            game.target = target;
            let mut out = ctx.run_ui(Default::default(), |ui| app.frame_generation(ui, &game));
            out.textures_delta.clear();
            let shown = |name| {
                out.shapes
                    .iter()
                    .any(|s| matches!(&s.shape, egui::Shape::Text(t) if t.galley.text() == name))
            };
            assert_eq!(shown("FPS limit"), target == 0);
            assert_eq!(shown("FPS on screen"), target != 0);
            assert!(app.fps_text.is_none() && app.fps_slider.is_none());
            assert_eq!(game.base_fps_cap, 50);
        }
    }

    #[test]
    fn sidebar_switches_pages_at_both_window_widths() {
        let folder = std::env::temp_dir().join(format!(
            "fgvk-sidebar-{}",
            std::time::UNIX_EPOCH.elapsed().unwrap().as_nanos()
        ));
        std::fs::create_dir_all(&folder).unwrap();
        let conf = folder.join("conf.toml");
        // A cap on another profile must not unlock global Reflex driver settings.
        let text = "version=2\n[global]\ndefault_profile='A'\n[[profile]]\nname='A'\nbase_fps_cap=50\ngpu='Test GPU'\n[[profile]]\nname='B'\n";
        std::fs::write(&conf, text).unwrap();
        for width in [540., 744.] {
            let ctx = egui::Context::default();
            let themes = Catalog::open(Err(String::new()), Err(String::new()));
            theme::apply(&ctx, &themes.palette());
            ctx.all_styles_mut(|style| style.animation_time = 0.);
            let mut app = App::new(
                Ok(conf.clone()),
                None,
                Ok(folder.join("launcher.conf")),
                themes,
            );
            app.remembered = Some("B".into());
            app.queues = crate::queues::Probe::with_report("queues-v1 1 1 1 1 1 First GPU");
            let draw = |app: &mut App, events| {
                let input = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(
                            width,
                            if matches!(app.page, Page::Global | Page::Profiles) {
                                1500.
                            } else {
                                760.
                            },
                        ),
                    )),
                    events,
                    ..Default::default()
                };
                let mut output = ctx.run_ui(input, |ui| app.window(ui));
                output.textures_delta.clear();
                output
                    .shapes
                    .into_iter()
                    .filter_map(|s| {
                        let egui::Shape::Text(t) = s.shape else {
                            return None;
                        };
                        let rect = t.galley.rect.translate(t.pos.to_vec2());
                        Some((t.galley.text().to_owned(), rect))
                    })
                    .collect::<Vec<_>>()
            };
            let mut labels = draw(&mut app, vec![]);
            for (page, button, expected) in [
                (Page::Global, "Global settings", "Manual pacing"),
                (Page::Global, "First GPU", "Test GPU"),
                (Page::Global, "Test GPU", "Test GPU"),
                (Page::Global, "Target FPS · simulation", "Reflex headroom"),
                (Page::Global, "FGVK driver cap", "8%"),
                (
                    Page::Global,
                    "8%",
                    "Driver cap and headroom only apply when NVIDIA controls sleep.",
                ),
                (Page::Logs, "Log analyzer", "Refresh list"),
                (Page::Logs, "Logging", "Pacing log"),
                (Page::Profiles, "Game profiles", "Live readings"),
                (
                    Page::Logs,
                    "Open in Log analyzer",
                    "Enable Live readings in Game profiles, then start the game.",
                ),
                (Page::Logs, "Logging", "Pacing log"),
                (
                    Page::Logs,
                    "Live readings",
                    "Enable Live readings in Game profiles, then start the game.",
                ),
                (Page::Themes, "Themes", "Color scheme"),
                (Page::Profiles, "Game profiles", "Frame generation"),
                (Page::Profiles, "Auto (game GPU)", "Exact Vulkan GPU name"),
            ] {
                let (_, rect) = labels.iter().find(|(text, _)| text == button).unwrap();
                if button == page.title() {
                    assert!(rect.right() < 172., "{page:?} {rect:?}");
                }
                let pos = rect.center();
                let click = |pressed| egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: Default::default(),
                };
                draw(&mut app, vec![egui::Event::PointerMoved(pos), click(true)]);
                draw(&mut app, vec![click(false)]);
                labels = draw(&mut app, vec![]);
                assert_eq!(app.page, page);
                assert_eq!(app.selected, 1);
                assert!(!labels
                    .iter()
                    .any(|(s, _)| s.to_lowercase().contains("shared defaults")));
                if button == "Test GPU" {
                    assert_eq!(app.queues.editing.as_deref(), Some("Test GPU"));
                }
                if button == "8%" {
                    assert!(!egui::Popup::is_any_open(&ctx));
                }
                assert!(
                    labels.iter().any(|(s, _)| s == expected),
                    "{page:?} {labels:?}"
                );
                if button == "Logging" {
                    let has = |label| labels.iter().any(|(s, _)| s == label);
                    assert!(has("On-screen times") && has("GPU cost"));
                    assert!(!has("Extra logging options") && !has("Detailed trace"));
                }
                for (s, r) in &labels {
                    assert!(r.right() <= width + 1., "{page:?} {s} {r:?}");
                }
            }
        }
        assert_eq!(std::fs::read_to_string(conf).unwrap(), text);
    }

    #[test]
    fn a_dll_that_cannot_work_is_never_saved() {
        let folder = std::env::temp_dir().join(format!(
            "fgvk-app-dll-{}",
            std::time::UNIX_EPOCH.elapsed().unwrap().as_nanos()
        ));
        std::fs::create_dir_all(&folder).unwrap();
        let conf = folder.join("conf.toml");
        let text = "version = 2\n[[profile]]\nname = 'Alpha'\ndll = '/games/Lossless.dll'\n";
        std::fs::write(&conf, text).unwrap();
        let themes = Catalog::open(Err(String::new()), Err(String::new()));
        let mut app = App::new(Ok(conf.clone()), None, Err(String::new()), themes);
        let key = profile("Alpha").key;
        for path in ["", "Lossless.dll", "/nonexistent/Lossless.dll"] {
            app.use_dll(&key, std::path::Path::new(path));
            assert!(matches!(&app.status, Status::Error(_)), "{path}");
            assert_eq!(std::fs::read_to_string(&conf).unwrap(), text);
        }
    }

    #[test]
    fn initial_index_selects_the_remembered_profile() {
        let profiles = [profile("Alpha"), profile("Beta"), profile("Gamma")];
        assert_eq!(initial_index(&profiles, Some("Beta")), 1);
        assert_eq!(initial_index(&profiles, Some("Gamma")), 2);
    }

    #[test]
    fn initial_index_falls_back_to_the_first_profile() {
        let profiles = [profile("Alpha"), profile("Beta")];
        assert_eq!(initial_index(&profiles, Some("Missing")), 0, "no match");
        assert_eq!(initial_index(&profiles, Some("beta")), 0, "match is exact");
        assert_eq!(initial_index(&profiles, None), 0, "nothing remembered");
        assert_eq!(initial_index(&[], Some("Alpha")), 0, "empty list");
        assert_eq!(
            initial_index(&[], None),
            0,
            "empty list, nothing remembered"
        );
    }

    #[test]
    fn initial_index_takes_the_first_of_duplicate_names() {
        let profiles = [profile("Same"), profile("Other"), profile("Same")];
        assert_eq!(initial_index(&profiles, Some("Same")), 0);
    }
}
