//! Per-profile settings applied at the next launch.
mod rules;
use super::{hint, section, App};
use crate::{
    config::{CopyQueue, Output, Profile},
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
        let mut tuning = profile.tuning;
        manual_pacing(ui, &mut tuning, profile.base_fps_cap > 0);
        if tuning != profile.tuning {
            let result = self.config.set_tuning(&profile.key, tuning);
            self.report(result);
        }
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

fn manual_pacing(ui: &mut Ui, t: &mut Tuning, capped: bool) {
    ui.add_space(6.);
    ui.separator();
    rules::controls(ui, t, capped);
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
            for encode in [true, false] {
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
                    generated_options(ui, &mut copies);
                    assert!(!copies);
                    heading(ui, "Frame copy queue", Some("Encode"), true);
                    copy_options(ui, &mut queue, encode);
                    output_options(ui, &mut output);
                    manual_pacing(ui, &mut t, false);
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
                assert!(labels.contains(&"Fixed spacing"));
                for title in [
                    "Target FPS · simulation",
                    "Target FPS · rate selection",
                    "Target FPS · source timing",
                    "Target FPS · output timing",
                ] {
                    assert!(labels.contains(&title), "{title}");
                }
                for label in [
                    "Expert tuning",
                    "Game rate divisor",
                    "Confirm rate change",
                    "General pacing",
                    "Target FPS pacing",
                    "Frame interval history",
                    "Midpoint correction",
                    "Wake history",
                    "Reflex headroom",
                ] {
                    assert!(!labels.contains(&label), "{label}");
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
