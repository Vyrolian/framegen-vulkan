use super::{hint, parse_in_range, section, slider_commit, text_commit, App, Status};
use crate::config::{self, CopyQueue, Mode, Output, Profile, ProfileKey};
use crate::theme;
use crate::{dll_check, dll_locate};
use egui::{Button, RichText, Stroke, StrokeKind, Ui};
use std::ops::RangeInclusive;
use std::path::Path;
use std::sync::mpsc::{self, TryRecvError};
use std::thread;

const FPS_SLIDER_RANGE: RangeInclusive<i64> = 10..=360;
const MODES: [Mode; 5] = [
    Mode::Off,
    Mode::Fixed(2),
    Mode::Fixed(3),
    Mode::Fixed(4),
    Mode::Fixed(5),
];

impl App {
    pub(super) fn frame_generation(&mut self, ui: &mut Ui, profile: &Profile) {
        let on_target = profile.target != 0 && profile.mode != Mode::Off;
        let mut mode = profile.mode;
        let mut target = on_target;
        ui.horizontal(|ui| {
            for option in MODES {
                let selected = !on_target && profile.mode == option;
                if option_button(ui, mode_label(option), selected) {
                    (mode, target) = (option, false);
                }
            }
            if option_button(ui, "Target FPS".to_owned(), on_target) {
                target = true;
            }
        });
        if target != on_target || (!target && mode != profile.mode) {
            let fps = match (target, profile.target) {
                // Off keeps the rate for the next time.
                (false, fps) if mode == Mode::Off => fps,
                (false, _) => 0,
                (true, 0) => profile.last_target,
                (true, fps) => fps,
            };
            if target && mode == Mode::Off {
                mode = Mode::Fixed(2);
            }
            let result = self.config.set_output_mode(&profile.key, mode, fps);
            self.report(result);
        }
        self.target_rate(ui, profile, on_target);
    }

    /// The rate under a selected Target FPS button.
    fn target_rate(&mut self, ui: &mut Ui, profile: &Profile, shown: bool) {
        if !shown {
            self.target_text = None;
            return;
        }
        let current = profile.target.to_string();
        let typed = ui
            .horizontal(|ui| {
                let typed = text_commit(ui, &mut self.target_text, &current, 56.0, "");
                ui.label("FPS on screen");
                typed
            })
            .inner;
        if let Some(text) = typed.filter(|text| text.trim() != current) {
            let result = parse_in_range(&text, "Target FPS", &config::TARGET_RANGE)
                .and_then(|value| self.config.set_target(&profile.key, value));
            self.report(result);
        }
        hint(
            ui,
            "Generates only as many frames as this needs, up to 5x. Needs in-game VSync off. Applies while the game is running.",
        );
    }

    fn quality(&mut self, ui: &mut Ui, profile: &Profile) {
        let committed = ui
            .horizontal(|ui| {
                ui.spacing_mut().slider_width = 260.0;
                let mut value = self.quality.unwrap_or(profile.flow_scale);
                let response = ui.add(
                    egui::Slider::new(&mut value, config::FLOW_SCALE_RANGE)
                        .step_by(0.05)
                        .custom_formatter(|fraction, _| format!("{:.0}%", fraction * 100.0)),
                );
                slider_commit(&mut self.quality, value, &response)
            })
            .inner;
        if let Some(value) = committed {
            let rounded = (value * 100.0).round() / 100.0;
            if (rounded - profile.flow_scale).abs() > 1e-9 {
                let result = self.config.set_flow_scale(&profile.key, rounded);
                self.report(result);
            }
        }
    }

    fn performance_mode(&mut self, ui: &mut Ui, profile: &Profile) {
        let mut on = profile.performance_mode;
        if ui.checkbox(&mut on, "Performance mode").changed() {
            let result = self.config.set_performance_mode(&profile.key, on);
            self.report(result);
        }
    }

    pub(super) fn fps_limit(&mut self, ui: &mut Ui, profile: &Profile) {
        let shown_on = profile.base_fps_cap > 0;
        let mut on = shown_on;
        if ui.checkbox(&mut on, "FPS limit").changed() {
            let value = if on {
                self.fps_memory.enable_value(&profile.key.name)
            } else {
                0
            };
            let result = self.config.set_base_fps_cap(&profile.key, value);
            self.report(result);
        }
        if !shown_on {
            self.fps_text = None;
            self.fps_slider = None;
            return;
        }

        let (typed, dragged) = ui
            .horizontal(|ui| {
                ui.spacing_mut().slider_width = 180.0;
                let current = self.fps_slider.unwrap_or(profile.base_fps_cap);
                let typed = text_commit(ui, &mut self.fps_text, &current.to_string(), 56.0, "");

                let mut value = current.clamp(*FPS_SLIDER_RANGE.start(), *FPS_SLIDER_RANGE.end());
                let response =
                    ui.add(egui::Slider::new(&mut value, FPS_SLIDER_RANGE).show_value(false));
                let dragged = slider_commit(&mut self.fps_slider, value, &response);
                (typed, dragged)
            })
            .inner;

        let current = profile.base_fps_cap.to_string();
        if let Some(text) = typed.filter(|text| text.trim() != current) {
            let result = parse_in_range(&text, "FPS limit", &config::FPS_LIMIT_RANGE)
                .and_then(|value| self.config.set_base_fps_cap(&profile.key, value));
            self.report(result);
        }
        if let Some(value) = dragged.filter(|value| *value != profile.base_fps_cap) {
            let result = self.config.set_base_fps_cap(&profile.key, value);
            self.report(result);
        }
    }

    pub(super) fn lossless(&mut self, ui: &mut Ui, profile: &Profile) {
        section(ui, "Lossless Scaling");
        let lossless = !profile.optical_flow;
        let mut on = lossless;
        if ui.checkbox(&mut on, "Use Lossless Scaling").changed() {
            let result = if on {
                self.enable_lossless(profile)
            } else {
                self.config.set_optical_flow(&profile.key, true)
            };
            self.report(result);
        }
        hint(
            ui,
            "Uses Lossless Scaling for this profile. A running game changes over after a moment. Needs its lsfg-vk branch, selected in Steam under Properties > Betas.",
        );
        if let Some((key, receiver)) = self.dll_pick.take() {
            match receiver.try_recv() {
                Ok(Some(path)) => self.use_dll(&key, &path),
                Ok(None) | Err(TryRecvError::Disconnected) => {}
                Err(TryRecvError::Empty) => self.dll_pick = Some((key, receiver)),
            }
        }
        if !lossless {
            self.quality = None;
            self.dll_text = None;
            return;
        }
        ui.label("Flow scale");
        self.quality(ui, profile);
        hint(ui, "Higher = better motion quality, more GPU");
        self.performance_mode(ui, profile);
        hint(ui, "Lighter model: more FPS, lower quality. Applies live.");

        ui.label("Lossless.dll");
        let dll = profile.dll.as_deref().unwrap_or_default();
        let typed = text_commit(ui, &mut self.dll_text, dll, 360.0, "Path to Lossless.dll");
        if let Some(text) = typed.filter(|text| text.trim() != dll.trim()) {
            self.use_dll(&profile.key, Path::new(text.trim()));
        }
        if let Some(problem) = self.dll_check.check(Path::new(dll)).problem() {
            let palette = theme::current(ui.ctx());
            let shown = ui.label(RichText::new(problem).color(palette.error));
            if std::mem::take(&mut self.show_lossless) {
                shown.scroll_to_me(Some(egui::Align::Center));
            }
        }
        let (browse, locate) = ui
            .horizontal(|ui| {
                let browse = ui
                    .add_enabled(self.dll_pick.is_none(), Button::new("Browse…"))
                    .on_hover_text("Choose Lossless.dll with the desktop file picker.")
                    .clicked();
                let locate = ui
                    .button("Auto-locate")
                    .on_hover_text("Search the Steam libraries for Lossless.dll once.")
                    .clicked();
                (browse, locate)
            })
            .inner;
        if browse {
            let (sender, receiver) = mpsc::channel();
            thread::spawn(move || {
                let file = rfd::FileDialog::new()
                    .set_title("Choose Lossless.dll")
                    .add_filter("Lossless.dll", &["dll", "DLL"])
                    .pick_file();
                let _ = sender.send(file);
            });
            self.dll_pick = Some((profile.key.clone(), receiver));
        }
        if locate {
            match dll_locate::locate_from_env() {
                Some(path) => self.use_dll(&profile.key, &path),
                None => {
                    self.status = Status::Error(
                        "Lossless.dll was not found in any Steam library. Use Browse to choose it."
                            .to_owned(),
                    );
                }
            }
        }
        hint(
            ui,
            "Only a DLL with the Vulkan models is accepted. A running game changes over after a moment.",
        );
    }

    pub(super) fn precision(&mut self, ui: &mut Ui, profile: &Profile) {
        let mut fp16 = profile.allow_fp16;
        if ui.checkbox(&mut fp16, "FP16").changed() {
            let result = self.config.set_allow_fp16(&profile.key, fp16);
            self.report(result);
        }
        hint(
            ui,
            "Requests half precision on supported GPUs. Speed depends on the model and GPU. Off uses FP32. Restart the game to apply.",
        );
    }

    pub(super) fn advanced_options(&mut self, ui: &mut Ui, profile: &Profile) {
        let active = profile.target > 0 && profile.mode != Mode::Off;
        let mut steady = profile.steady_real_frames;
        if ui
            .add_enabled(
                active,
                egui::Checkbox::new(&mut steady, "Even real-frame spacing"),
            )
            .changed()
        {
            let result = self.config.set_steady_real_frames(&profile.key, steady);
            self.report(result);
        }
        hint(
            ui,
            if active {
                "Favors a whole multiplier at the selected target. Turn off to favor higher game FPS and lower latency. Applies live."
            } else {
                "Select Target FPS to adjust real-frame spacing."
            },
        );
    }

    pub(super) fn compatibility_options(&mut self, ui: &mut Ui, profile: &Profile) {
        hint(ui, "Most games can use the defaults.");

        let mut copies = profile.compatibility;
        if ui
            .checkbox(&mut copies, "Always copy generated frames")
            .changed()
        {
            let result = self.config.set_compatibility(&profile.key, copies);
            self.report(result);
        }
        hint(
            ui,
            "Disables direct rendering of generated frames into screen images. Uses fewer screen images but can add latency on a busy GPU. Try it for crashes or visual glitches. Restart the game to apply.",
        );

        let mut queue = profile.copy_queue;
        ui.horizontal_wrapped(|ui| {
            ui.label("Frame copy queue");
            ui.selectable_value(&mut queue, CopyQueue::Auto, "Auto");
            ui.selectable_value(&mut queue, CopyQueue::Transfer, "Transfer");
            ui.selectable_value(&mut queue, CopyQueue::Compute, "Compute");
            ui.selectable_value(&mut queue, CopyQueue::Graphics, "Graphics");
        });
        if queue != profile.copy_queue {
            let result = self.config.set_copy_queue(&profile.key, queue);
            self.report(result);
        }
        hint(ui, match queue {
            CopyQueue::Auto => "Prefers transfer on Mesa and a spare encode queue on proprietary NVIDIA. RADV transfer support is experimental. Restart the game to apply.",
            CopyQueue::Transfer => "Uses a dedicated transfer queue if available. Falls back to compute. Restart the game to apply.",
            CopyQueue::Compute => "Copies on the compute presentation queue. Try this if transfer copies cause problems. Restart the game to apply.",
            CopyQueue::Graphics => "Copies real frames on the game's graphics queue, right behind each frame. The game's own rendering cannot delay them there, but they can cost some FPS. Uses up to 8 screen images. Falls back to compute. Restart the game to apply.",
        });

        for (route, label, text) in OUTPUT_ROUTES {
            let mut chosen = profile.output == route;
            if ui.checkbox(&mut chosen, label).changed() {
                let output = if chosen { route } else { Output::Auto };
                let result = self.config.set_output(&profile.key, output);
                self.report(result);
            }
            hint(ui, text);
        }
    }

    /// Lossless Scaling turns on only with a DLL it can run with.
    fn enable_lossless(&mut self, profile: &Profile) -> Result<(), String> {
        let configured = profile.dll.as_deref().map(Path::new);
        let path = dll_check::choose(configured, dll_locate::locate_from_env, |path| {
            self.dll_check.check(path)
        })?;
        if configured != Some(&path) {
            let text = path.to_str().ok_or(NOT_UTF8)?;
            self.config.set_dll(&profile.key, text)?;
        }
        self.config.set_optical_flow(&profile.key, false)
    }

    pub(super) fn use_dll(&mut self, key: &ProfileKey, path: &Path) {
        if let Some(problem) = self.dll_check.check(path).problem() {
            self.status = Status::Error(problem.to_owned());
            return;
        }
        match path.to_str() {
            Some(text) => {
                let result = self.config.set_dll(key, text);
                self.report(result);
            }
            None => self.status = Status::Error(NOT_UTF8.to_owned()),
        }
    }
}

const NOT_UTF8: &str = "The Lossless.dll path is not valid UTF-8.";

/// Turning one on turns the other off. With both off, the renderer picks the output.
const OUTPUT_ROUTES: [(Output, &str, &str); 2] = [
    (
        Output::Dmabuf,
        "DMA-BUF output",
        "Sends frames straight to the desktop, for Wayland and X11 games in SDR, on the NVIDIA, AMD or Intel GPU that runs the desktop. Anything else uses another output. Restart the game to apply.",
    ),
    (
        Output::Graphics,
        "Graphics queue output",
        "Copies and presents frames on the graphics queue, where they are also generated. Try it if a game has problems with the default output. Restart the game to apply.",
    ),
];

fn mode_label(mode: Mode) -> String {
    match mode {
        Mode::Off => "Off".to_owned(),
        Mode::Fixed(multiplier) => format!("{multiplier}x"),
    }
}

/// Framed option button that returns true when clicked. The selected option gets a 1.5 px accent
/// border painted over its frame. A stroke override on the button would change its layout size.
fn option_button(ui: &mut Ui, label: String, selected: bool) -> bool {
    let palette = theme::current(ui.ctx());
    let response = ui.add(Button::new(label).selected(selected));
    if selected {
        ui.painter().rect_stroke(
            response.rect,
            ui.visuals().widgets.inactive.corner_radius,
            Stroke::new(1.5, palette.accent),
            StrokeKind::Inside,
        );
    }
    response.clicked()
}
