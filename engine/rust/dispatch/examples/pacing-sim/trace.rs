// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! Join asynchronous Rust pacing records by swapchain and output ordinal.
use std::{collections::BTreeMap, io::BufRead};

#[derive(Debug)]
pub(super) struct Trace {
    pub context: u64,
    pub origin: u64,
    pub outputs: Vec<Output>,
}

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Output {
    pub ordinal: u64,
    pub source: u64,
    pub generated: bool,
    pub arrival: u64,
    pub scheduled: u64,
    pub begin: u64,
    pub acquire: u64,
    pub submit: u64,
    pub present: u64,
    pub returned: u64,
    pub shown: Option<u64>,
    pub lost: bool,
    pub ready: Option<u64>,
    pub gpu: Option<u64>,
}

#[derive(Default)]
struct Context {
    outputs: BTreeMap<u64, Output>,
    // A missing entry is pending. An explicit None is a discard.
    feedback: BTreeMap<u64, Option<u64>>,
    gpu: BTreeMap<u64, u64>,
    ready: BTreeMap<u64, u64>,
}

pub(super) fn read(input: impl BufRead, context: Option<u64>) -> Result<Trace, String> {
    let mut contexts = BTreeMap::<u64, Context>::new();
    let mut origin = u64::MAX;
    for (index, line) in input.lines().enumerate() {
        let line = line.map_err(|e| e.to_string())?;
        let fields: BTreeMap<_, _> = line
            .split_ascii_whitespace()
            .filter_map(|s| s.split_once('='))
            .collect();
        let event = match fields.get("event").copied() {
            Some(e @ ("output" | "presented" | "discarded" | "copy-gpu" | "wait")) => e,
            _ => continue,
        };
        let invalid = |field: &str| format!("line {} has missing or invalid {field}", index + 1);
        let number = |name| {
            fields
                .get(name)
                .and_then(|v| v.parse::<u64>().ok())
                .ok_or_else(|| invalid(name))
        };
        let id = number("context")?;
        if event == "output" {
            origin = origin.min(number("arrival_ns")?);
        }
        if context.is_some_and(|wanted| wanted != id) {
            continue;
        }
        let stream = contexts.entry(id).or_default();
        if event == "wait" {
            // A wait reports the latest completed source, which can be several frames older.
            let source = number("source")?
                .checked_sub(number("behind")?)
                .ok_or_else(|| invalid("behind"))?;
            let end = number("end_ns")?;
            if end != 0 {
                stream.ready.insert(source, end);
            }
            continue;
        }
        let ordinal = number("ordinal")?;
        match event {
            "output" => {
                let output = Output {
                    ordinal,
                    source: number("source")?,
                    generated: number("generated")? != 0,
                    arrival: number("arrival_ns")?,
                    scheduled: number("scheduled_ns")?,
                    begin: number("copy_begin_ns")?,
                    acquire: number("copy_acquire_return_ns")?,
                    submit: number("copy_submit_return_ns")?,
                    present: number("started_ns")?,
                    returned: number("finished_ns")?,
                    ..Output::default()
                };
                if stream.outputs.insert(ordinal, output).is_some() {
                    return Err(invalid("duplicate output"));
                }
            }
            "copy-gpu" => {
                let ticks = number("end_ticks")?
                    .checked_sub(number("begin_ticks")?)
                    .ok_or_else(|| invalid("end_ticks"))?;
                let period = fields
                    .get("period_ns")
                    .and_then(|v| v.parse::<f64>().ok())
                    .filter(|v| v.is_finite() && *v > 0.0)
                    .ok_or_else(|| invalid("period_ns"))?;
                let ns = (ticks as f64 * period).round();
                if ns >= u64::MAX as f64 {
                    return Err(invalid("GPU duration"));
                }
                stream.gpu.insert(ordinal, ns as u64);
            }
            _ => {
                let shown = if event == "presented" {
                    if number("clock_id")? != 1 {
                        return Err(invalid("clock_id (expected CLOCK_MONOTONIC)"));
                    }
                    Some(number("presented_ns")?)
                } else {
                    None
                };
                if stream.feedback.insert(ordinal, shown).is_some() {
                    return Err(invalid("duplicate feedback"));
                }
            }
        }
    }

    let (context, stream) = contexts
        .into_iter()
        .filter(|(_, s)| !s.outputs.is_empty())
        .max_by_key(|(_, s)| s.outputs.len())
        .ok_or_else(|| "no outputs in the selected trace or context".to_string())?;
    let mut outputs = Vec::with_capacity(stream.outputs.len());
    for (ordinal, mut output) in stream.outputs {
        if let Some(&shown) = stream.feedback.get(&ordinal) {
            output.shown = shown;
            output.lost = shown.is_none();
        }
        output.ready = stream.ready.get(&output.source).copied();
        output.gpu = stream.gpu.get(&ordinal).copied();
        outputs.push(output);
    }
    Ok(Trace {
        context,
        origin,
        outputs,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROW: &str = "event=output scheduled_ns=0 copy_begin_ns=20 \
        copy_acquire_return_ns=21 copy_submit_return_ns=22 started_ns=23 finished_ns=24";

    #[test]
    fn joins_shuffled_events_and_keeps_contexts_separate() {
        let text = format!(
            "event=presented context=2 ordinal=1 clock_id=1 presented_ns=35\n\
             event=copy-gpu context=2 ordinal=1 begin_ticks=9007199254740992 end_ticks=9007199254740995 period_ns=2.5\n\
             event=wait context=2 source=8 behind=2 end_ns=19\n\
             context=2 ordinal=3 source=7 generated=0 arrival_ns=12 {ROW}\n\
             context=1 ordinal=1 source=6 generated=0 arrival_ns=2 {ROW}\n\
             context=2 ordinal=2 source=6 generated=0 arrival_ns=10 {ROW}\n\
             context=2 ordinal=1 source=6 generated=1 arrival_ns=10 {ROW} application_mode=1 output_mode=2\n\
             event=discarded context=2 ordinal=2\n\
             event=unknown future_field=unused"
        );
        let trace = read(text.as_bytes(), None).unwrap();
        assert_eq!((trace.context, trace.origin), (2, 2));
        let out = &trace.outputs;
        assert_eq!(out.len(), 3);
        assert_eq!(out[0].ordinal, 1);
        assert!(out[0].generated && !out[1].generated);
        assert_eq!((out[0].shown, out[0].gpu), (Some(35), Some(8)));
        assert_eq!((out[0].ready, out[1].ready), (Some(19), Some(19)));
        assert_eq!(out[2].ready, None);
        assert!(out[1].lost && out[1].shown.is_none());
        assert!(!out[2].lost && out[2].shown.is_none());
        let other = read(text.as_bytes(), Some(1)).unwrap().outputs[0];
        assert_eq!((other.shown, other.ready, other.gpu), (None, None, None));
        assert_eq!(read(text.as_bytes(), Some(2)).unwrap().origin, 2);
        assert!(read(text.as_bytes(), Some(3)).is_err());
    }

    #[test]
    fn rejects_incomplete_records_and_incompatible_clocks() {
        let output = format!("context=1 ordinal=1 arrival_ns=3 source=1 generated=0 {ROW}");
        for bad in [
            "event=output context=1 ordinal=2 arrival_ns=5",
            "event=wait context=1 source=1 behind=3 end_ns=22",
            "event=presented context=1 ordinal=1 clock_id=0 presented_ns=35",
            "event=copy-gpu context=1 ordinal=1 begin_ticks=5 end_ticks=9 period_ns=NaN",
        ] {
            assert!(read(format!("{output}\n{bad}").as_bytes(), None).is_err());
        }
    }
}
