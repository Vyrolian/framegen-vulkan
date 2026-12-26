use super::{hint, section, App};
use crate::launcher_conf::{Logging, Switch};
use crate::live::{Row, View};
use crate::theme;
use egui::{RichText, Ui};

/// The Logging section, in launcher order: the switch, its checkbox label and the hint under it.
const LOGGING: [(Switch, &str, &str); 4] = [
    (
        Switch::Pacing,
        "Pacing log",
        "Records presentation timing, source IDs and waits when available.",
    ),
    (
        Switch::Trace,
        "Detailed trace",
        "Also enables the pacing log. The Rust renderer records the same events with either switch.",
    ),
    (
        Switch::Wayland,
        "On-screen times",
        "Compositor presentation feedback.",
    ),
    (
        Switch::GpuCost,
        "GPU cost",
        "Records GPU timestamps for output copies.",
    ),
];

impl App {
    pub(super) fn live_readings(&mut self, ui: &mut Ui) {
        let palette = theme::current(ui.ctx());
        section(ui, "Live");
        let mut enabled = self.launcher.view().unwrap_or_default().get(Switch::Live);
        if ui.checkbox(&mut enabled, "Live readings").changed() {
            let result = self.launcher.set(Switch::Live, enabled);
            self.report(result);
        }
        match self.live.view() {
            View::NoGame if enabled => hint(ui, "Start a game with fgvk to see live readings."),
            View::NoGame => hint(ui, "Applies when the game starts."),
            View::Readings(rows) => {
                for row in rows {
                    match row {
                        Row::Text(text) => {
                            ui.label(text);
                        }
                        Row::Needs { reading, checkbox } => {
                            ui.horizontal(|ui| {
                                ui.label(format!("{reading}:"));
                                ui.label(
                                    RichText::new(format!("needs \"{checkbox}\""))
                                        .small()
                                        .color(palette.subtext0),
                                );
                            });
                        }
                    }
                }
            }
        }
    }

    /// Logging switches in `launcher.conf`. The launcher exports them as renderer variables when it
    /// starts a game. A file that fails the strict rules is shown as an error and left unchanged.
    pub(super) fn logging(&mut self, ui: &mut Ui) {
        let palette = theme::current(ui.ctx());
        section(ui, "Logging");
        let logging = match self.launcher.view() {
            Ok(logging) => logging,
            Err(message) => {
                ui.label(RichText::new(message).color(palette.error));
                Logging::default()
            }
        };
        let mut checkbox = |ui: &mut Ui, (switch, label, text): (Switch, &str, &str)| {
            let mut on = logging.get(switch);
            if ui.checkbox(&mut on, label).changed() {
                let result = self.launcher.set(switch, on);
                self.report(result);
            }
            hint(ui, text);
        };
        checkbox(ui, LOGGING[0]);
        hint(
            ui,
            "Applies when the game starts. Captures are saved in ~/fgvk-logs.",
        );
        egui::CollapsingHeader::new("Extra logging options").show(ui, |ui| {
            for option in &LOGGING[1..] {
                checkbox(ui, *option);
            }
        });
        self.captures.show(ui);
    }
}
