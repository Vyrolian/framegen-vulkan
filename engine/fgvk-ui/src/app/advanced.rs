//! Per-profile settings applied at the next launch.
mod rules;
use super::{hint, section, App};
use crate::{
    config::{CopyQueue, Mode, Output, Profile},
    queues::{Active, Card},
    theme,
    tuning::{name_id, Tuning},
};
use egui::{ComboBox, RichText, Ui};

fn output_label(route: Output) -> &'static str {
    match route {
        Output::Auto => "Auto",
        Output::Compute => "Compute",
        Output::Graphics => "Graphics",
        Output::Dmabuf => "DMA-BUF",
    }
}

fn copy_label(queue: CopyQueue) -> &'static str {
    match queue {
        CopyQueue::Auto => "Auto",
        CopyQueue::Compute => "Compute",
        CopyQueue::Transfer => "Transfer",
        CopyQueue::Encode => "Encode",
        CopyQueue::Graphics => "Graphics",
    }
}

fn enabled(on: bool) -> &'static str {
    if on {
        "On"
    } else {
        "Off"
    }
}

fn heading(ui: &mut Ui, label: &str, auto: Option<&str>, live: bool) {
    ui.add_space(4.);
    ui.horizontal_wrapped(|ui| {
        ui.strong(label);
        let color = theme::current(ui.ctx()).subtext0;
        let suffix = if live { " · live" } else { "" };
        ui.label(
            RichText::new(format!(
                "Current auto: {}{suffix}",
                auto.unwrap_or("Unknown")
            ))
            .small()
            .color(color),
        );
    });
}

fn output_options(ui: &mut Ui, output: &mut Output) {
    ui.horizontal_wrapped(|ui| {
        for route in [
            Output::Auto,
            Output::Compute,
            Output::Graphics,
            Output::Dmabuf,
        ] {
            ui.selectable_value(output, route, output_label(route));
        }
    });
}

fn copy_options(ui: &mut Ui, queue: &mut CopyQueue, encode: bool) {
    ui.horizontal_wrapped(|ui| {
        for q in [
            CopyQueue::Auto,
            CopyQueue::Encode,
            CopyQueue::Transfer,
            CopyQueue::Compute,
            CopyQueue::Graphics,
        ] {
            if q != CopyQueue::Encode || encode {
                ui.selectable_value(queue, q, copy_label(q));
            }
        }
    });
}

impl App {
    fn preview_card(
        &mut self,
        ui: &mut Ui,
        profile: &Profile,
        live: Option<Active>,
    ) -> Option<Card> {
        let selection = self.queues.index;
        let Some(cards) = self.queues.poll(ui.ctx()) else {
            hint(ui, "Checking GPU queues…");
            return None;
        };
        let pinned = profile.gpu.as_deref();
        let default = live
            .and_then(|r| cards.iter().position(|c| c.matches(r.gpu)))
            .unwrap_or(0);
        let mut index = selection.filter(|&i| i < cards.len()).unwrap_or(default);
        if pinned.is_none() && cards.len() > 1 {
            ui.horizontal_wrapped(|ui| {
                ui.label("Preview GPU");
                ComboBox::from_id_salt("queue_gpu")
                    .selected_text(&cards[index].name)
                    .width(240.)
                    .show_ui(ui, |ui| {
                        for (i, c) in cards.iter().enumerate() {
                            ui.selectable_value(&mut index, i, &c.name);
                        }
                    });
            })
            .response
            .on_hover_text("This preview does not change the GPU used by your game.");
        }
        let card = if let Some(name) = pinned {
            cards.iter().find(|c| c.name == name)
        } else {
            cards.get(index)
        }
        .cloned();
        if pinned.is_some() || cards.len() <= 1 {
            if let Some(card) = &card {
                hint(ui, &card.name);
            }
        }
        self.queues.index = (index != default).then_some(index);
        if card.is_none() {
            ui.horizontal_wrapped(|ui| {
                hint(ui, "No matching GPU report.");
                if ui.small_button("Retry").clicked() {
                    self.queues.refresh(ui.ctx());
                }
            });
        }
        card
    }

    pub(super) fn advanced(&mut self, ui: &mut Ui, profile: &Profile) {
        hint(
            ui,
            "Restart the game to apply changes. Auto previews can change at launch.",
        );
        let live = self
            .live
            .routes
            .filter(|v| v.profile == name_id(&profile.key.name));
        let card = self.preview_card(ui, profile, live);
        let card = card.as_ref();
        if let Some(r) = live {
            hint(
                ui,
                &format!(
                    "Running · {} output · {} copies · Buffer {}",
                    output_label(r.output),
                    copy_label(r.copies),
                    enabled(r.buffered)
                ),
            );
        }

        let mut copies = profile.compatibility;
        generated_options(ui, &mut copies);
        if copies != profile.compatibility {
            let result = self.config.set_compatibility(&profile.key, copies);
            self.report(result);
        }
        if !copies {
            hint(
                ui,
                if profile.optical_flow {
                    "Direct can use extra display images. Falls back to Copy when needed."
                } else {
                    "Direct needs the built-in model. Lossless Scaling uses Copy."
                },
            );
        }

        // The user can preview another card without changing the running GPU.
        let live = live.filter(|r| card.is_none_or(|c| c.matches(r.gpu)));
        let active = |bit: u8| live.filter(|r| r.automatic & bit != 0);
        let auto_output = active(1)
            .map(|r| r.output)
            .or_else(|| card.map(Card::auto_output));
        let mut output = profile.output;
        heading(
            ui,
            "Output",
            auto_output.map(output_label),
            active(1).is_some(),
        );
        output_options(ui, &mut output);
        if output != profile.output {
            let result = self.config.set_output(&profile.key, output);
            self.report(result);
        }
        if output == Output::Dmabuf {
            hint(
                ui,
                if card.is_some_and(|c| !c.dmabuf) {
                    "This GPU lacks DMA-BUF support. The renderer will fall back."
                } else {
                    "SDR on Wayland or Xwayland, outside Gamescope. Uses the compute queue for copies."
                },
            );
        } else if output == Output::Compute {
            hint(
                ui,
                "Prefer compute presentation and skip the DMA-BUF fallback.",
            );
        }
        let route = if output == Output::Auto {
            auto_output
        } else {
            Some(output)
        };
        let live_copy = active(2).filter(|r| route == Some(r.output));
        let auto_copy = live_copy.map(|r| r.copies).or_else(|| match route {
            Some(Output::Graphics) => Some(CopyQueue::Graphics),
            Some(Output::Dmabuf) => Some(CopyQueue::Compute),
            _ => card.map(|c| c.copies(Output::Compute, CopyQueue::Auto)),
        });
        let encode =
            card.is_some_and(|c| c.encode) || live.is_some_and(|r| r.copies == CopyQueue::Encode);
        let mut queue = profile.copy_queue;
        heading(
            ui,
            "Frame copy queue",
            auto_copy.map(copy_label),
            live_copy.is_some(),
        );
        let independent = !matches!(route, Some(Output::Graphics | Output::Dmabuf));
        ui.add_enabled_ui(independent, |ui| copy_options(ui, &mut queue, encode));
        if queue != profile.copy_queue {
            let result = self.config.set_copy_queue(&profile.key, queue);
            self.report(result);
        }
        if !independent {
            hint(ui, "The selected output handles its own copies.");
        } else if queue == CopyQueue::Encode && !encode {
            hint(
                ui,
                "Saved Encode preference unavailable on this GPU. Compute is the fallback.",
            );
        } else if queue == CopyQueue::Encode
            || (queue == CopyQueue::Auto && auto_copy == Some(CopyQueue::Encode))
        {
            hint(ui, "Encode only copies pixels. It does not record video.");
        } else if queue == CopyQueue::Graphics {
            hint(
                ui,
                "Real frames use the game’s queue when possible. Worker copies stay on compute.",
            );
        } else if queue == CopyQueue::Transfer && card.is_some_and(|c| !c.transfer) {
            hint(
                ui,
                "No dedicated transfer queue detected. Compute is the fallback.",
            );
        }
        self.buffer_options(ui, profile, card, route, queue, active(4));
    }

    fn buffer_options(
        &mut self,
        ui: &mut Ui,
        profile: &Profile,
        card: Option<&Card>,
        route: Option<Output>,
        queue: CopyQueue,
        live: Option<Active>,
    ) {
        let live = live.filter(|r| {
            Some(r.output) == route
                && (r.copies == queue || (queue == CopyQueue::Auto && r.automatic & 2 != 0))
        });
        let auto = live.map(|r| r.buffered).or_else(|| {
            let output = route?;
            if output == Output::Graphics {
                return Some(false);
            }
            let c = card?;
            Some(c.buffer_auto(output, c.copies(output, queue)))
        });
        heading(ui, "Buffer copies", auto.map(enabled), live.is_some());
        let mut mode = profile.buffer_copy;
        ui.add_enabled_ui(route != Some(Output::Graphics), |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.selectable_value(&mut mode, None, "Auto");
                ui.selectable_value(&mut mode, Some(true), "On");
                ui.selectable_value(&mut mode, Some(false), "Off");
            });
        });
        if mode != profile.buffer_copy {
            let result = self.config.set_buffer_copy(&profile.key, mode);
            self.report(result);
        }
        hint(
            ui,
            if route == Some(Output::Graphics) {
                "Graphics output copies between images."
            } else {
                "On uses a temporary GPU buffer for worker copies. Off copies between images."
            },
        );
    }
}

fn generated_options(ui: &mut Ui, copies: &mut bool) {
    ui.horizontal_wrapped(|ui| {
        ui.strong("Generated frames");
        ui.selectable_value(copies, false, "Direct").on_hover_text(
            "Draw the first generated frame into an available display image. Later frames and unsupported paths still use copies.",
        );
        ui.selectable_value(copies, true, "Copy")
            .on_hover_text("Copy each generated frame into a display image.");
    });
}

fn history_control(ui: &mut Ui, label: &str, selected: &mut u8, min: u8, max: u8) {
    let choice = |n| match n {
        0 => "Off".to_owned(),
        1 => "1 frame".to_owned(),
        _ => format!("{n} frames"),
    };
    ui.horizontal_wrapped(|ui| {
        ui.label(label);
        ComboBox::from_id_salt(label)
            .width(92.)
            .selected_text(choice(*selected))
            .show_ui(ui, |ui| {
                for n in min..=max {
                    ui.selectable_value(selected, n, choice(n));
                }
            });
    });
}

pub(super) fn profile_pacing(ui: &mut Ui, mode: Mode, target: i64, t: &mut Tuning) {
    // Off keeps the last target so it can be restored on the next switch.
    if mode == Mode::Off {
        return;
    }
    if target != 0 {
        return target_pacing(ui, t);
    }
    section(ui, "General pacing");
    hint(
        ui,
        "Restart the game to apply. One frame uses the latest measurement. Off disables that adjustment.",
    );
    history_control(
        ui,
        "Frame interval history",
        &mut t.cadence_history,
        0,
        Tuning::MAX_SAMPLES,
    );
    if t.cadence_history == 0 {
        hint(ui, "Off uses only the game or display cap for spacing. Without a cap, frames can arrive together.");
    }
    history_control(
        ui,
        "Midpoint correction",
        &mut t.midpoint_history,
        0,
        Tuning::MAX_SAMPLES,
    );
    hint(ui, "Frame intervals set the spacing. Midpoint correction uses recent present times to center generated frames.");
}

fn target_pacing(ui: &mut Ui, t: &mut Tuning) {
    section(ui, "Target FPS pacing");
    hint(
        ui,
        "Restart the game to apply. Wake adjustments need Reflex timing, no game FPS cap and VSync off.",
    );
    ui.checkbox(&mut t.early_wake, "Compensate for simulation start delay")
        .on_hover_text("After a missed slot, shorten a long wait by part of the measured delay between releasing the game and starting simulation.");
    ui.checkbox(&mut t.late_grace, "Allow extra time for late wakes")
        .on_hover_text("If the game wakes just past the cutoff and can still start simulation in time, let it start now instead of waiting a whole slot.");
    ui.add_enabled_ui(t.early_wake || t.late_grace, |ui| {
        history_control(ui, "Wake history", &mut t.history, 1, Tuning::MAX_HISTORY);
    });
    ui.horizontal_wrapped(|ui| {
        ui.label("Reflex headroom").on_hover_text(
            "Relaxes the NVIDIA driver cap while Reflex is active. The display target stays the same. Zero keeps the cap at the requested rate.",
        );
        ComboBox::from_id_salt("headroom")
            .width(62.)
            .selected_text(format!("{}%", t.headroom))
            .show_ui(ui, |ui| {
                for n in 0..=Tuning::MAX_HEADROOM {
                    ui.selectable_value(&mut t.headroom, n, format!("{n}%"));
                }
            });
    });
}

pub(super) fn manual_pacing(ui: &mut Ui, t: &mut Tuning) {
    ui.add_space(6.);
    ui.separator();
    rules::controls(ui, &mut t.rules);
    if ui
        .add_enabled(
            *t != Tuning::DEFAULT,
            egui::Button::new("Reset pacing to defaults"),
        )
        .on_hover_text("Restore fixed, Target FPS and manual pacing for this profile. Queue and copy settings stay the same.")
        .clicked()
    {
        *t = Tuning::DEFAULT;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn supported_options_fit_the_default_and_narrow_widths() {
        for width in [340., 500.] {
            for (mode, target, encode) in [
                (Mode::Fixed(2), 0, true),
                (Mode::Fixed(5), 0, false),
                (Mode::Fixed(2), 160, false),
                (Mode::Off, 160, true),
            ] {
                let ctx = egui::Context::default();
                theme::apply(&ctx, &theme::current(&ctx));
                let input = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(width, 1080.),
                    )),
                    ..Default::default()
                };
                let mut result = ctx.run_ui(input, |ui| {
                    let mut queue = CopyQueue::Auto;
                    let mut output = Output::Auto;
                    let mut t = Tuning::DEFAULT;
                    let mut copies = false;
                    profile_pacing(ui, mode, target, &mut t);
                    generated_options(ui, &mut copies);
                    assert!(!copies);
                    heading(ui, "Frame copy queue", Some("Encode"), true);
                    copy_options(ui, &mut queue, encode);
                    output_options(ui, &mut output);
                    manual_pacing(ui, &mut t);
                    assert_eq!(t, Tuning::DEFAULT);
                });
                // The headless test has no GPU to receive the font atlas.
                result.textures_delta.clear();
                let labels: Vec<_> = result
                    .shapes
                    .iter()
                    .filter_map(|s| match &s.shape {
                        egui::Shape::Text(t) => {
                            let rect = t.galley.rect.translate(t.pos.to_vec2());
                            assert!(rect.right() <= width + 1., "{} {rect:?}", t.galley.text());
                            Some(t.galley.text())
                        }
                        _ => None,
                    })
                    .collect();
                let position = |name| labels.iter().position(|&s| s == name).unwrap();
                assert!(position("Direct") < position("Copy"));
                let fixed = mode != Mode::Off && target == 0;
                let targeted = mode != Mode::Off && target != 0;
                for label in [
                    "General pacing",
                    "Frame interval history",
                    "Midpoint correction",
                ] {
                    assert_eq!(labels.contains(&label), fixed, "{label}");
                }
                for label in ["Target FPS pacing", "Wake history", "Reflex headroom"] {
                    assert_eq!(labels.contains(&label), targeted, "{label}");
                }
                assert!(position("Generated frames") < position("Manual pacing"));
                assert_eq!(labels.contains(&"Encode"), encode);
                assert!(
                    labels.contains(&"DMA-BUF") && labels.contains(&"Reset pacing to defaults")
                );
            }
        }
    }
}
