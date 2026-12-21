//! Decode the records used by the live readings panel.

use super::{
    Presented, Record, Request, SourceKey, SourceSample, SplitSample, Summary, WaylandKey,
};
use crate::records::{field, number, OPERATION, SKIP_KEYS};

fn flag(fields: &str, key: &str) -> Option<bool> {
    match field(fields, key)? {
        "0" => Some(false),
        "1" => Some(true),
        _ => None,
    }
}

/// Returns the record on one line, or `None` for any other line or a malformed record.
pub(super) fn parse_line(line: &str) -> Option<Record> {
    let start = line.find(OPERATION)? + OPERATION.len();
    let body = &line[start..];
    let (operation, fields) = body.split_once(' ').unwrap_or((body, ""));
    match operation {
        "pacing-profile" => summary(fields).map(Record::Summary),
        "pacing-profile-wayland" => wayland(fields),
        "pacing-profile-present-marker-gpu" => marker(fields),
        "pacing-profile-gpu-split" => split(fields),
        _ => None,
    }
}

fn summary(fields: &str) -> Option<Summary> {
    let window_ms: f64 = number(fields, "window_ms")?;
    if !(window_ms.is_finite() && window_ms > 0.0) {
        return None;
    }
    let mut skipped = 0u64;
    for key in SKIP_KEYS {
        skipped = skipped.checked_add(number(fields, key)?)?;
    }
    // MB1: vsync-off mailbox drops; older logs do not carry the field.
    skipped = skipped.checked_add(number(fields, "generated_skip_mailbox").unwrap_or(0))?;
    Some(Summary {
        context: number(fields, "context")?,
        window_ms,
        sources: number(fields, "sources")?,
        output_attempts: number(fields, "output_attempts")?,
        skipped,
        internal_images: field(fields, "internal_images").and_then(|value| match value {
            "1" => Some(true),
            "0" => Some(false),
            _ => None,
        }),
        configured_multiplier: number(fields, "configured_multiplier"),
        game_modes: modes(fields, "application_present_modes"),
        real_modes: modes(fields, "real_present_modes"),
        generated_modes: modes(fields, "generated_present_modes"),
    })
}

/// The mode names in a `name:count,name:count` list, joined with `+`. `-` means none.
fn modes(fields: &str, key: &str) -> String {
    let Some(text) = field(fields, key) else {
        return "unknown".to_owned();
    };
    let names: Vec<&str> = text
        .split(',')
        .filter_map(|item| item.split(':').next())
        .filter(|name| !name.is_empty() && *name != "-")
        .collect();
    if names.is_empty() {
        "none".to_owned()
    } else {
        names.join("+")
    }
}

fn wayland(fields: &str) -> Option<Record> {
    if field(fields, "version")? != "2" {
        return None;
    }
    let key = WaylandKey {
        pid: number(fields, "pid")?,
        surface: number(fields, "surface_token")?,
        feedback: number(fields, "feedback")?,
    };
    match field(fields, "event")? {
        "request" => Some(Record::Request {
            key,
            request: Request {
                context: number(fields, "context")?,
                source: number(fields, "source")?,
                generated: flag(fields, "generated")?,
            },
        }),
        "presented" => {
            let presented_ns: u64 = number(fields, "presented_ns")?;
            if presented_ns == 0 {
                return None;
            }
            Some(Record::Presented {
                key,
                presented: Presented {
                    presented_ns,
                    refresh_ns: number(fields, "refresh_ns")?,
                    flags: number(fields, "flags")?,
                },
            })
        }
        "discarded" => Some(Record::Ended {
            key,
            discarded: true,
        }),
        "abandoned" => Some(Record::Ended {
            key,
            discarded: false,
        }),
        _ => None,
    }
}

fn source_key(fields: &str) -> Option<SourceKey> {
    Some(SourceKey {
        pid: number(fields, "pid")?,
        context: number(fields, "context")?,
        source: number(fields, "source")?,
    })
}

fn marker(fields: &str) -> Option<Record> {
    if field(fields, "version")? != "1" || !flag(fields, "available")? {
        return None;
    }
    let start_ns: u64 = number(fields, "marker_start_ns")?;
    if start_ns == 0 {
        return None;
    }
    Some(Record::Marker(SourceSample {
        key: source_key(fields)?,
        generated: flag(fields, "generated")?,
        start_ns,
    }))
}

fn split(fields: &str) -> Option<Record> {
    if field(fields, "version")? != "1" {
        return None;
    }
    Some(Record::Split(SplitSample {
        key: source_key(fields)?,
        fg_start_ns: number(fields, "fg_start_ns")?,
        prepass_end_ns: number(fields, "prepass_end_ns")?,
        generated_end_ns: number(fields, "generated_end_ns")?,
    }))
}
