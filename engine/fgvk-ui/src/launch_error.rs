//! The window `fgvk` shows instead of a game that would start without a picture.

use crate::theme;
use egui::RichText;

/// Set by the launch helper: what is wrong, and the profile to fix.
pub const MESSAGE_ENV: &str = "FGVK_LAUNCH_ERROR";
pub const PROFILE_ENV: &str = "FGVK_LAUNCH_PROFILE";

struct Window {
    profile: String,
    message: String,
}

impl eframe::App for Window {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        egui::CentralPanel::default().show(ui, |ui| {
            if let Some(settings) = self.content(ui) {
                if settings {
                    open_settings();
                }
                ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
            }
        });
    }
}

impl Window {
    /// Some(true) opens the settings, Some(false) only closes.
    fn content(&self, ui: &mut egui::Ui) -> Option<bool> {
        let palette = theme::current(ui.ctx());
        ui.label(RichText::new("The game was not started").heading());
        ui.add_space(6.0);
        ui.label(RichText::new(&self.message).color(palette.error));
        ui.add_space(6.0);
        ui.label(format!(
            "Fix it in the settings of the profile \"{}\", or turn off Use Lossless Scaling there. Then start the game again.",
            self.profile
        ));
        ui.add_space(10.0);
        ui.horizontal(|ui| {
            if ui.button("Open settings").clicked() {
                Some(true)
            } else {
                ui.button("Close").clicked().then_some(false)
            }
        })
        .inner
    }
}

/// A second process, because a process can create only one event loop. The
/// profile stays in its environment, so the settings open on it.
fn open_settings() {
    let started = std::env::current_exe().and_then(|program| {
        std::process::Command::new(program)
            .env_remove(MESSAGE_ENV)
            .spawn()
    });
    if let Err(error) = started {
        eprintln!("framegen-vulkan: cannot open the settings: {error}");
    }
}

pub fn show(message: String, profile: String, palette: theme::Palette) -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("fgvk")
            // Its own name, so a compositor that remembers sizes keeps them apart.
            .with_app_id("fgvk-launch-error")
            .with_inner_size([480.0, 210.0]),
        ..Default::default()
    };
    eframe::run_native(
        "fgvk",
        options,
        Box::new(move |cc| {
            theme::apply(&cc.egui_ctx, &palette);
            Ok(Box::new(Window { profile, message }))
        }),
    )
}
