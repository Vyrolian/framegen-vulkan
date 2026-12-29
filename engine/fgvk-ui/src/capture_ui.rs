use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, SystemTime};

use egui::{Button, Context, Ui};

use crate::log_view::LogView;
use crate::{analysis, live, pacing};

/// What a file turned out to be. Logs from before 2.0.0 keep their own report.
enum Content {
    Log(Box<LogView>),
    Old(analysis::Report),
}

#[derive(Default)]
pub struct Captures {
    logs: Vec<(PathBuf, String)>,
    path: String,
    start: String,
    end: String,
    report: Option<Result<Content, String>>,
    progress: Option<Receiver<Result<Content, String>>>,
    loaded: bool,
}

impl Captures {
    fn discover(&mut self) {
        self.logs.clear();
        let Some(uid) = live::own_uid() else {
            return;
        };
        let mut directories = vec![live::log_directory(|key| std::env::var_os(key))];
        if let Some(saved) = live::saved_log_directory(|key| std::env::var_os(key)) {
            if !directories.contains(&saved) {
                directories.push(saved);
            }
        }
        let mut files: Vec<_> = directories
            .iter()
            .flat_map(|path| live::log_files(path, uid))
            .collect();
        // Wine helper processes can finish just after the main game. Prefer the largest capture
        // within the most recent group while preserving access to each individual file.
        let latest = files
            .iter()
            .filter_map(|(_, meta)| meta.modified().ok())
            .max();
        let recent = |meta: &std::fs::Metadata| {
            meta.modified()
                .ok()
                .zip(latest)
                .is_some_and(|(time, latest)| {
                    latest.duration_since(time).unwrap_or_default() < Duration::from_secs(10)
                })
        };
        files.sort_by_key(|(_, meta)| {
            std::cmp::Reverse((
                recent(meta),
                if recent(meta) { meta.len() } else { 0 },
                meta.modified().ok(),
            ))
        });
        let now = SystemTime::now();
        self.logs = files
            .into_iter()
            .map(|(path, meta)| {
                let name = path.file_name().unwrap_or_default().to_string_lossy();
                let mib = meta.len() as f64 / (1024.0 * 1024.0);
                let age = meta
                    .modified()
                    .ok()
                    .and_then(|time| now.duration_since(time).ok())
                    .unwrap_or_default()
                    .as_secs();
                let when = match age {
                    0..=59 => "just now".to_owned(),
                    60..=3599 => format!("{} min ago", age / 60),
                    3600..=86399 => format!("{} h ago", age / 3600),
                    _ => format!("{} d ago", age / 86400),
                };
                let label = format!("{when} · {mib:.1} MiB · {name}");
                (path, label)
            })
            .collect();
    }

    fn range(&self) -> Result<Option<(f64, f64)>, &'static str> {
        if self.start.trim().is_empty() && self.end.trim().is_empty() {
            return Ok(None);
        }
        let parse = |s: &str| {
            s.trim()
                .parse::<f64>()
                .ok()
                .filter(|v| v.is_finite() && *v >= 0.0)
        };
        let start = if self.start.trim().is_empty() {
            Some(0.0)
        } else {
            parse(&self.start)
        };
        match (start, parse(&self.end)) {
            (Some(start), Some(end)) if end > start => Ok(Some((start, end))),
            _ => Err("Enter a nonnegative start and a later end, in seconds."),
        }
    }

    fn start(&mut self, ctx: &Context) {
        let Some(uid) = live::own_uid() else {
            return;
        };
        let range = match self.range() {
            Ok(range) => range,
            Err(error) => {
                self.report = Some(Err(error.to_owned()));
                return;
            }
        };
        let path = PathBuf::from(self.path.trim());
        if !path.is_absolute() {
            self.report = Some(Err("Enter an absolute path.".to_owned()));
            return;
        }
        let (send, receive) = mpsc::channel();
        let ctx = ctx.clone();
        let worker = std::thread::Builder::new()
            .name("fgvk-capture-analysis".to_owned())
            .spawn(move || {
                let report = match pacing::read(&path, uid) {
                    Ok(Some(log)) => Ok(Content::Log(Box::new(LogView::new(log)))),
                    Ok(None) => match analysis::analyze(&path, uid, range) {
                        Ok(Some(report)) => Ok(Content::Old(report)),
                        Ok(None) => Err("There are no frames in this log.".to_owned()),
                        Err(error) => Err(format!("Could not read the log. {error}")),
                    },
                    Err(error) => Err(format!("Could not read the log. {error}")),
                };
                let _ = send.send(report);
                ctx.request_repaint();
            });
        if worker.is_ok() {
            self.progress = Some(receive);
            self.report = None;
        } else {
            self.report = Some(Err("Could not start reading the log.".to_owned()));
        }
    }

    pub fn show(&mut self, ui: &mut Ui) {
        egui::CollapsingHeader::new("Log analyzer").show(ui, |ui| {
            if !self.loaded {
                self.loaded = true;
                self.discover();
                if let Some((path, _)) = self.logs.first() {
                    self.path = path.display().to_string();
                    self.start(ui.ctx());
                }
            }

            if let Some(progress) = &self.progress {
                let result = match progress.try_recv() {
                    Ok(report) => Some(report),
                    Err(TryRecvError::Disconnected) => {
                        Some(Err("Reading the log was interrupted.".to_owned()))
                    }
                    Err(TryRecvError::Empty) => None,
                };
                if let Some(report) = result {
                    self.report = Some(report);
                    self.progress = None;
                }
            }

            ui.add_enabled_ui(self.progress.is_none(), |ui| {
                let mut changed_capture = false;
                ui.horizontal(|ui| {
                    egui::ComboBox::from_id_salt("saved-captures")
                        .selected_text(if self.logs.is_empty() {
                            "No logs found"
                        } else {
                            "Choose a log"
                        })
                        .show_ui(ui, |ui| {
                            for (path, label) in &self.logs {
                                let path = path.display().to_string();
                                if ui.selectable_label(self.path == path, label).clicked() {
                                    self.path = path;
                                    self.start.clear();
                                    self.end.clear();
                                    changed_capture = true;
                                }
                            }
                        });
                    if ui.button("Refresh list").clicked() {
                        self.discover();
                    }
                });
                let mut analyze = changed_capture;
                ui.horizontal(|ui| {
                    let open = ui.add_enabled(!self.path.trim().is_empty(), Button::new("Open"));
                    let path = egui::TextEdit::singleline(&mut self.path)
                        .hint_text("Absolute path of a log")
                        .desired_width(f32::INFINITY);
                    let path = ui.add(path);
                    let entered =
                        path.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    if open.clicked() || entered {
                        self.start.clear();
                        self.end.clear();
                        analyze = true;
                    }
                });
                // The report of an old log is made for one period at a time.
                if matches!(self.report, Some(Ok(Content::Old(_)))) {
                    ui.horizontal_wrapped(|ui| {
                        for (text, hint) in
                            [(&mut self.start, "Start (s)"), (&mut self.end, "End (s)")]
                        {
                            ui.add(
                                egui::TextEdit::singleline(text)
                                    .hint_text(hint)
                                    .desired_width(65.0),
                            );
                        }
                        analyze |= ui.button("Analyze").clicked();
                    });
                }
                if analyze {
                    self.start(ui.ctx());
                }
            });

            if self.progress.is_some() {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("Reading the log…");
                });
            } else if let Some(report) = &mut self.report {
                match report {
                    Ok(Content::Log(log)) => log.show(ui),
                    Ok(Content::Old(report)) => show_report(ui, report),
                    Err(message) => {
                        ui.label(message.as_str());
                    }
                }
            }
        });
    }
}

fn show_report(ui: &mut Ui, report: &analysis::Report) {
    ui.horizontal_wrapped(|ui| {
        ui.heading(&report.title);
        if ui
            .button("Copy report")
            .on_hover_text("Copy as Markdown")
            .clicked()
        {
            ui.ctx().copy_text(report.markdown());
        }
    });
    ui.label(report.overview.trim_end());
    for (index, section) in report.sections.iter().enumerate() {
        ui.separator();
        ui.label(egui::RichText::new(&section.heading).strong());
        ui.label(section.details.trim_end());
        egui::ScrollArea::horizontal()
            .id_salt(("timing-scroll", index))
            .show(ui, |ui| {
                egui::Grid::new(("capture-timings", index))
                    .striped(true)
                    .show(ui, |ui| {
                        for header in analysis::TIMING_COLUMNS {
                            ui.label(egui::RichText::new(header).strong());
                        }
                        ui.end_row();
                        for row in &section.timings {
                            ui.label(&row.label);
                            for value in &row.values {
                                ui.label(egui::RichText::new(value).monospace());
                            }
                            ui.end_row();
                        }
                    });
            });
    }
    ui.label(egui::RichText::new("Presentation timing comes from Wayland. Simulation timing uses matched Reflex markers.").small());
}
