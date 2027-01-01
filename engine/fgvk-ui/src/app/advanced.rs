//! Per-GPU output and pacing settings applied at the next launch.
mod rules;
use super::{hint, section, App};
use crate::{
    config::{CopyQueue, Output, Settings},
    queues::{Active, Card},
    theme,
    tuning::{name_id, Tuning},
};
use egui::{RichText, Ui};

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
            if q == CopyQueue::Encode && !encode {
                ui.add_enabled_ui(false, |ui| ui.selectable_value(queue, q, copy_label(q)))
                    .inner
                    .on_disabled_hover_text("Requires a supported NVIDIA encode queue.");
            } else {
                ui.selectable_value(queue, q, copy_label(q));
            }
        }
    });
}

fn switch_options(ui: &mut Ui, mode: &mut Option<bool>, available: bool) {
    ui.add_enabled_ui(available, |ui| {
        ui.horizontal_wrapped(|ui| {
            ui.selectable_value(mode, None, "Auto");
            ui.selectable_value(mode, Some(true), "On");
            ui.selectable_value(mode, Some(false), "Off");
        });
    });
}

fn isolation_unavailable(
    gpu: &str,
    route: Option<Output>,
    queue: CopyQueue,
) -> Option<&'static str> {
    if !gpu.contains("RADV") {
        Some("Requires AMD RADV on Wayland, XWayland or Gamescope.")
    } else if matches!(route, Some(Output::Graphics | Output::Dmabuf)) {
        Some("Requires Compute output.")
    } else if matches!(queue, CopyQueue::Graphics | CopyQueue::Encode) {
        Some("Select Auto, Transfer or Compute for the frame copy queue.")
    } else {
        None
    }
}

impl App {
    pub(super) fn advanced(&mut self, ui: &mut Ui, settings: &Settings) {
        hint(
            ui,
            "Applies to all profiles on the selected GPU. Restart running games to use changes.",
        );
        ui.colored_label(
            theme::current(ui.ctx()).error,
            "Changing these settings is not recommended unless you experience issues.",
        );
        let live = self.live.routes.filter(|v| {
            settings
                .profiles
                .iter()
                .any(|p| v.profile == name_id(&p.key.name))
        });
        let Some((name, card)) = self.global_gpu(ui, settings, live) else {
            return;
        };
        let gpu = name.as_str();
        let card = card.as_ref();
        let options = settings.gpus.get(gpu).unwrap_or(&settings.advanced);
        let live = live.filter(|r| name_id(gpu) == r.gpu);
        section(ui, "Frame output");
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
            if let Some(device) = r.device {
                hint(ui, &device.label());
            }
        }

        let mut copies = options.compatibility;
        generated_options(ui, &mut copies);
        if copies != options.compatibility {
            let result = self.config.set_compatibility(gpu, copies);
            self.report(result);
        }
        if !copies {
            hint(
                ui,
                "Direct uses extra display images when available. Lossless Scaling supports Direct on compatible HDR10 displays. Other paths fall back to Copy.",
            );
        }

        let active = |bit: u8| live.filter(|r| r.automatic & bit != 0);
        let auto_output = active(1)
            .map(|r| r.output)
            .or_else(|| card.map(Card::auto_output));
        let mut output = options.output;
        heading(
            ui,
            "Output",
            auto_output.map(output_label),
            active(1).is_some(),
        );
        output_options(ui, &mut output);
        if output != options.output {
            let result = self.config.set_output(gpu, output);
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
        let mut queue = options.copy_queue;
        heading(
            ui,
            "Frame copy queue",
            auto_copy.map(copy_label),
            live_copy.is_some(),
        );
        let independent = !matches!(route, Some(Output::Graphics | Output::Dmabuf));
        ui.add_enabled_ui(independent, |ui| copy_options(ui, &mut queue, encode));
        if queue != options.copy_queue {
            let result = self.config.set_copy_queue(gpu, queue);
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
        let mode = Self::buffer_options(ui, options.buffer_copy, card, route, queue, active(4));
        if mode != options.buffer_copy {
            let result = self.config.set_buffer_copy(gpu, mode);
            self.report(result);
        }
        if gpu.contains("RADV") {
            let mut mailbox = options.prefer_mailbox;
            if ui.add_enabled(route != Some(Output::Dmabuf),
                egui::Checkbox::new(&mut mailbox, "Use MAILBOX instead of IMMEDIATE"))
                .on_hover_text("On Wayland, try this if KWin drops frames with VSync off. VSync still uses FIFO. A Mesa present mode override takes priority.")
                .changed() {
                let result = self.config.set_prefer_mailbox(gpu, mailbox);
                self.report(result);
            }
            hint(
                ui,
                "Disables tearing on Wayland, including during direct scanout.",
            );
        }
        let unavailable = isolation_unavailable(gpu, route, queue);
        let mut isolate = options.isolate_output;
        let auto = if unavailable.is_some() {
            Some(false)
        } else {
            route.map(|output| output == Output::Compute)
        };
        heading(ui, "Separate presentation device", auto.map(enabled), false);
        switch_options(ui, &mut isolate, unavailable.is_none());
        hint(
            ui,
            unavailable.unwrap_or(
                "Uses a second Vulkan device on the same GPU for Wayland, XWayland or Gamescope.",
            ),
        );
        if isolate != options.isolate_output {
            let result = self.config.set_isolate_output(gpu, isolate);
            self.report(result);
        }
        let mut overlap = options.isolated_overlap;
        if ui.add_enabled(unavailable.is_none() && isolate != Some(false),
            egui::Checkbox::new(&mut overlap, "Overlap frame generation"))
            .on_hover_text("Allow the separate device to start the next batch between two presentations. This can improve throughput or increase latency.")
            .changed() {
            let result = self.config.set_isolated_overlap(gpu, overlap);
            self.report(result);
        }
        let mut tuning = options.tuning;
        if gpu.contains("AMD") || gpu.contains("RADV") || gpu.contains("Radeon") {
            section(ui, "AMD Anti-Lag");
            let mut input = options.anti_lag_target;
            if ui
                .add_enabled(
                    tuning.rules.optimize_waits(),
                    egui::Checkbox::new(&mut input, "Align game input with Target FPS"),
                )
                .changed()
            {
                let result = self.config.set_anti_lag_target(gpu, input);
                self.report(result);
            }
            hint(
                ui,
                if tuning.rules.optimize_waits() {
                    "Requires Anti-Lag input calls. Without frame IDs, FGVK uses game present times to space frames. The game’s FPS cap still applies."
                } else {
                    "Turn on Optimize game waits to use Anti-Lag input timing."
                },
            );
        }
        ui.push_id(gpu, |ui| {
            manual_pacing(ui, &mut tuning, encode, !copies, |ui, tuning| {
                self.copy_settings(ui, settings, gpu, tuning);
            });
        });
        if tuning != options.tuning {
            let result = self.config.set_tuning(gpu, tuning);
            self.report(result);
        }
    }

    fn buffer_options(
        ui: &mut Ui,
        mut mode: Option<bool>,
        card: Option<&Card>,
        route: Option<Output>,
        queue: CopyQueue,
        live: Option<Active>,
    ) -> Option<bool> {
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
        switch_options(ui, &mut mode, route != Some(Output::Graphics));
        hint(
            ui,
            if route == Some(Output::Graphics) {
                "Graphics output copies between images."
            } else {
                "On uses a temporary GPU buffer for worker copies. Off copies between images."
            },
        );
        mode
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

fn manual_pacing(
    ui: &mut Ui,
    t: &mut Tuning,
    encode: bool,
    direct: bool,
    copy: impl FnOnce(&mut Ui, &mut Tuning),
) {
    ui.add_space(6.);
    ui.separator();
    section(ui, "Manual pacing");
    let mut defaults = Tuning::DEFAULT;
    let saved = *t;
    copy(ui, t);
    if !direct {
        rules::keep_images(t, &saved);
        rules::keep_images(&mut defaults, &saved);
    }
    rules::controls(ui, t, encode, direct);
    if ui
        .add_enabled(
            *t != defaults,
            egui::Button::new("Reset pacing to defaults"),
        )
        .on_hover_text("Reset pacing for this GPU. Queue and copy settings stay the same.")
        .clicked()
    {
        *t = defaults;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn copy_mode_keeps_direct_counts_when_importing_pacing() {
        use crate::tuning::Rule::*;
        let ctx = egui::Context::default();
        let mut tuning = Tuning::DEFAULT;
        tuning.rules.set(TotalTransfer, 9);
        tuning.rules.set(ReservedEncode, 5);
        let mut out = ctx.run_ui(Default::default(), |ui| {
            manual_pacing(ui, &mut tuning, true, false, |_, t| {
                *t = Tuning::DEFAULT;
                t.cadence_history = 12;
            });
        });
        out.textures_delta.clear();
        assert_eq!(tuning.rules[TotalTransfer], 9);
        assert_eq!(tuning.rules[ReservedEncode], 5);
        assert_eq!(tuning.cadence_history, 12);
        assert!(!out.shapes.iter().any(|s| {
            matches!(&s.shape, egui::Shape::Text(t) if t.galley.text().starts_with("Display images"))
        }));
    }

    #[test]
    fn separate_device_requires_radv_compute_output_and_compatible_copies() {
        let gpu = "AMD Radeon 780M Graphics (RADV PHOENIX)";
        for queue in [CopyQueue::Auto, CopyQueue::Transfer, CopyQueue::Compute] {
            assert!(isolation_unavailable(gpu, Some(Output::Compute), queue).is_none());
            assert!(isolation_unavailable(gpu, None, queue).is_none());
            assert!(isolation_unavailable(gpu, Some(Output::Graphics), queue).is_some());
            assert!(isolation_unavailable(gpu, Some(Output::Dmabuf), queue).is_some());
            assert!(isolation_unavailable("NVIDIA", Some(Output::Compute), queue).is_some());
        }
        for queue in [CopyQueue::Graphics, CopyQueue::Encode] {
            assert!(isolation_unavailable(gpu, Some(Output::Compute), queue).is_some());
        }
    }

    #[test]
    fn disabled_queue_and_device_controls_preserve_selection() {
        for available in [false, true] {
            let ctx = egui::Context::default();
            let mut queue = CopyQueue::Auto;
            let mut isolate = None;
            let mut draw = |events| {
                let input = egui::RawInput {
                    events,
                    ..Default::default()
                };
                let mut out = ctx.run_ui(input, |ui| {
                    copy_options(ui, &mut queue, available);
                    switch_options(ui, &mut isolate, available);
                });
                out.textures_delta.clear();
                out.shapes
            };
            for label in ["Encode", "Off"] {
                let pos = draw(vec![])
                    .iter()
                    .find_map(|s| match &s.shape {
                        egui::Shape::Text(t) if t.galley.text() == label => {
                            Some(t.galley.rect.center() + t.pos.to_vec2())
                        }
                        _ => None,
                    })
                    .unwrap();
                let click = |pressed| egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: Default::default(),
                };
                draw(vec![egui::Event::PointerMoved(pos), click(true)]);
                draw(vec![click(false)]);
            }
            assert_eq!(
                queue,
                if available {
                    CopyQueue::Encode
                } else {
                    CopyQueue::Auto
                }
            );
            assert_eq!(isolate, available.then_some(false));
        }
    }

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
                    heading(ui, "Separate presentation device", Some("Off"), false);
                    switch_options(ui, &mut None, false);
                    manual_pacing(ui, &mut t, encode, !copies, |_, _| {});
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
                assert!(labels.contains(&"Display images"));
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
                assert!(labels.contains(&"Encode"));
                assert!(
                    labels.contains(&"DMA-BUF") && labels.contains(&"Reset pacing to defaults")
                );
            }
        }
    }
}
