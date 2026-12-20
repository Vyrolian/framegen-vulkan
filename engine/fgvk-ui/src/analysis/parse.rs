//! Decode saved captures, including partial logs and legacy record versions.

use super::*;
use crate::records::{field, number, OPERATION, SKIP_KEYS};

impl Capture {
    pub(super) fn read_record(&mut self, line: &str) -> Option<()> {
        let (_, body) = line.split_once(OPERATION)?;
        let (operation, fields) = body.split_once(' ')?;
        if matches!(
            operation,
            "pacing-profile-log-wrap"
                | "pacing-profile-capture-gap"
                | "pacing-profile-capture-limit"
                | "pacing-profile-wayland-gap"
        ) {
            self.incomplete = true;
            return Some(());
        }
        let pid = number(fields, "pid")?;
        let version = field(fields, "version");
        let stream = || Some((pid, number::<u64>(fields, "context")?));
        let source = || Some((pid, number(fields, "context")?, number(fields, "source")?));
        match (operation, version) {
            ("process-identity", _) => {
                if let Some(game) = field(fields, "wine_executable")
                    .filter(|value| !matches!(*value, "-" | "none" | "unknown" | ""))
                    .or_else(|| field(fields, "executable"))
                {
                    self.game = game.to_owned();
                }
            }
            ("pacing-profile", Some("2")) => {
                let duration_ms: f64 = number(fields, "window_ms")?;
                if !duration_ms.is_finite() || duration_ms <= 0.0 {
                    return None;
                }
                let multiplier = if field(fields, "frame_generation_enabled") == Some("0") {
                    1
                } else {
                    number(fields, "configured_multiplier")?
                };
                self.windows.push(Window {
                    stream: stream()?,
                    end: number::<u64>(fields, "sample_end_monotonic_ms")?.checked_mul(MS)?,
                    duration_ms,
                    sources: number(fields, "sources")?,
                    skips: SKIP_KEYS
                        .iter()
                        .chain(["generated_skip_mailbox"].iter())
                        .filter_map(|key| number::<u64>(fields, key))
                        .fold(0, u64::saturating_add),
                    errors: number(fields, "output_errors").unwrap_or(0),
                    multiplier,
                    cap: (number::<f64>(fields, "effective_base_cap_fps").unwrap_or(0.0) * 1000.0)
                        .round() as u64,
                    configured_cap: number(fields, "configured_base_cap_fps").unwrap_or(0),
                    mode: number(fields, "present_mode").unwrap_or(u8::MAX),
                    hold: field(fields, "batch_hold") == Some("1"),
                    correction: field(fields, "real_lead")
                        .or_else(|| field(fields, "real_offset_auto"))
                        == Some("1"),
                });
            }
            ("pacing-profile-app-frame", Some("1")) => {
                let source_id = number(fields, "source")?;
                let at = number::<u64>(fields, "enter_ns")?;
                if source_id == 0 || at == 0 {
                    return None;
                }
                if let Some(context) = number(fields, "context").filter(|&context| context != 0) {
                    self.app
                        .entry((pid, context, source_id))
                        .or_default()
                        .add(at);
                } else {
                    self.legacy_app
                        .entry((pid, source_id))
                        .or_default()
                        .push(at);
                }
            }
            ("pacing-profile-reflex-marker", Some("1")) => {
                let kind = field(fields, "marker")?;
                if !matches!(kind, "0" | "4") {
                    return None;
                }
                let id = number(fields, "present_id")?;
                let at = number::<u64>(fields, "ns")?;
                if id == 0 || at == 0 {
                    return None;
                }
                let marker = self.markers.entry((pid, id)).or_default();
                if kind == "0" {
                    marker.simulation.add(at);
                } else {
                    marker.present.add(at);
                }
            }
            ("pacing-profile-output", Some("1")) => {
                let key = source()?;
                let feedback = number(fields, "feedback")?;
                if feedback == 0 {
                    return None;
                }
                let phase = if field(fields, "generated") == Some("1") {
                    // The renderer reports fractions of a source interval for 2× through 5×.
                    (number::<f64>(fields, "phase")? * 60.0).round() as u8
                } else {
                    0
                };
                if field(fields, "generated") == Some("1") && !(1..60).contains(&phase) {
                    return None;
                }
                let at = number(fields, "started_ns")?;
                if at == 0 {
                    return None;
                }
                self.outputs
                    .entry((pid, key.1, feedback))
                    .or_default()
                    .add(Output {
                        key,
                        ordinal: number(fields, "ordinal")?,
                        at,
                        phase,
                        finished: number(fields, "finished_ns")?,
                        success: matches!(number(fields, "result")?, 0i32 | 1000001003),
                    });
            }
            ("pacing-profile-wayland", Some("2")) => {
                let event = field(fields, "event")?;
                let key = (
                    pid,
                    number(fields, "surface_token")?,
                    number(fields, "feedback")?,
                );
                match event {
                    "request" if number::<u64>(fields, "clock_id")? == MONOTONIC => {
                        self.requests.entry(key).or_default().add(Request {
                            key: source()?,
                            at: number(fields, "requested_ns")?,
                            generated: number::<u8>(fields, "generated")? == 1,
                        });
                    }
                    "presented" if number::<u64>(fields, "clock_id")? == MONOTONIC => {
                        self.outcomes.entry(key).or_default().add(Outcome::Shown {
                            at: number(fields, "presented_ns")?,
                            output: number(fields, "output_id")?,
                            sequence: number(fields, "sequence")?,
                            flags: number(fields, "flags")?,
                        });
                    }
                    "discarded" => self
                        .outcomes
                        .entry(key)
                        .or_default()
                        .add(Outcome::Discarded),
                    _ => {}
                }
            }
            ("pacing-profile-gpu-split", Some("1")) => {
                self.gpu.entry(source()?).or_default().add((
                    number(fields, "fg_start_ns")?,
                    number(fields, "generated_end_ns")?,
                ));
            }
            _ => {}
        }
        Some(())
    }
}
