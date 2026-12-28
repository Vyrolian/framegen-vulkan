//! The optional versioned statistics in a renderer snapshot. Legacy snapshots
//! still work, including those from a game left running during a UI upgrade.
use super::{Latency, Row};

#[derive(Debug, PartialEq)]
pub struct Reading {
    pub label: String,
    pub session: String,
    pub recent: String,
    pub detail: &'static str,
    pub emphasis: bool,
    pub group: bool,
}

type Percentiles = Option<[u64; 3]>;

pub(super) struct Period {
    pub context: u64,
    game: Option<f64>,
    shown: Option<f64>,
    output: Option<f64>,
    lost: Option<u64>,
    skipped: u64,
    scanout: Option<f64>,
    vsync: Option<f64>,
    midpoint: Percentiles,
    gap: Percentiles,
    simulation: Percentiles,
    application: Percentiles,
    copy: Percentiles,
    multi: Percentiles,
}

fn number(field: &str, limit: f64) -> Option<Option<f64>> {
    if field == "-" {
        return Some(None);
    }
    let n = field.parse().ok()?;
    (0.0..=limit).contains(&n).then_some(Some(n))
}

fn triple(field: &str) -> Option<Percentiles> {
    if field == "-" {
        return Some(None);
    }
    let mut fields = field.split(',');
    let mut read = || fields.next()?.parse::<u64>().ok();
    let values = [read()?, read()?, read()?];
    (fields.next().is_none() && values.is_sorted()).then_some(Some(values))
}

pub(super) fn parse(line: &str) -> Option<(usize, Period)> {
    let mut it = line
        .strip_prefix("fgvk-live-stats version=1 ")?
        .split_ascii_whitespace();
    let context = it.next()?.strip_prefix("context=")?.parse().ok()?;
    let index = match it.next()? {
        "session" => 0,
        "recent" => 1,
        _ => return None,
    };
    let mut field = |key: &str| it.next()?.strip_prefix(key);
    let period = Period {
        context,
        game: number(field("game=")?, 1e9)?,
        shown: number(field("shown=")?, 1e9)?,
        output: number(field("output=")?, 1e9)?,
        lost: match field("lost=")? {
            "-" => None,
            n => Some(n.parse().ok()?),
        },
        skipped: field("skipped=")?.parse().ok()?,
        scanout: number(field("scanout=")?, 100.0)?,
        vsync: number(field("vsync=")?, 100.0)?,
        midpoint: triple(field("midpoint=")?)?,
        gap: triple(field("gap=")?)?,
        simulation: triple(field("simulation=")?)?,
        application: triple(field("application=")?)?,
        copy: triple(field("copy=")?)?,
        multi: triple(field("multi=")?)?,
    };
    it.next().is_none().then_some((index, period))
}

fn value<T>(x: Option<T>, fmt: impl FnOnce(T) -> String) -> String {
    x.map_or_else(|| "—".to_owned(), fmt)
}

pub(super) fn rows(
    [session, recent]: [Period; 2],
    simulation: Latency,
    application: Latency,
) -> Row {
    let periods = [&session, &recent];
    let mut rows = Vec::new();
    let mut add =
        |name: &str, [session, recent]: [String; 2], detail: &'static str, emphasis, group| {
            rows.push(Reading {
                label: name.to_owned(),
                session,
                recent,
                detail,
                emphasis,
                group,
            });
        };
    let fps = |n| value(n, |n: f64| format!("{n:.2}"));
    add(
        "Game FPS",
        periods.map(|p| fps(p.game)),
        "Application presents per second.",
        true,
        false,
    );
    add(
        "Displayed FPS",
        periods.map(|p| fps(p.shown)),
        "Outputs the compositor reported as displayed, including generated frames.",
        true,
        false,
    );
    if session.shown.is_none() || recent.shown.is_none() && recent.output.is_some() {
        add("Submitted FPS",periods.map(|p|fps(p.output)),"Output present calls per second. Display feedback is unavailable for part of this period.",false,false);
    }
    let micros = |x: u64| format!("{x} µs");
    let millis = |x: u64| format!("{:.2} ms", x as f64 / 1000.);
    let latency = |x: u64| format!("{:.1} ms", x as f64 / 1000.);
    let copy = |x: u64| format!("{:.3} ms", x as f64 / 1000.);
    let mut series = |label: &str, data: [Percentiles; 2], format: fn(u64) -> String, detail| {
        for (i, p) in ["median", "p95", "p99"].iter().enumerate() {
            add(
                &format!("{label} — {p}"),
                data.map(|d| value(d.map(|t| t[i]), format)),
                detail,
                i == 0,
                i == 0,
            );
        }
    };
    if session.midpoint.is_some() || session.multi.is_none() {
        series("Midpoint error",periods.map(|p|p.midpoint),micros,"Absolute distance of a generated frame from halfway between its two displayed real neighbours.");
    }
    if session.multi.is_some() {
        series("Generated spacing error",periods.map(|p|p.multi),micros,"With multiple generated frames between displayed real frames, distance from each evenly spaced position.");
    }
    series(
        "Real frame gap change",
        periods.map(|p| p.gap),
        millis,
        "Absolute change between consecutive gaps in displayed real frames.",
    );
    if session.simulation.is_some() {
        series(
            "Simulation latency",
            periods.map(|p| p.simulation),
            latency,
            "Reflex simulation start to the display time of the real frame.",
        );
    }
    if session.simulation.is_none() || recent.simulation.is_none() && recent.application.is_some() {
        series("Present latency",periods.map(|p|p.application),latency,"Application vkQueuePresentKHR entry to the display time of the real frame. No simulation marker is needed.");
    }
    series("Real GPU copy",periods.map(|p|p.copy),copy,"GPU timestamps from the transfer stage to the end of the real frame copy. Excludes CPU time and generated frames.");
    add(
        "Lost frames",
        periods.map(|p| value(p.lost, |n| n.to_string())),
        "Outputs explicitly discarded by the compositor. Missing callbacks do not count as losses.",
        true,
        true,
    );
    add(
        "Skipped generation",
        periods.map(|p| p.skipped.to_string()),
        "Planned generated frames skipped by the renderer before presentation.",
        false,
        false,
    );
    let percent = |v| value(v, |n: f64| format!("{n:.0}%"));
    add("Direct scanout",periods.map(|p|percent(p.scanout)),"Share of displayed frames with the compositor’s zero-copy flag. This is a scanout indication.",false,true);
    add(
        "Compositor sync flag",
        periods.map(|p| percent(p.vsync)),
        "Share of displayed frames with the compositor's VSync flag.",
        false,
        false,
    );
    for (name, series) in [("Simulation", simulation), ("Present", application)] {
        let mean = series[1];
        if mean.session.is_some()
            && (name == "Simulation"
                || simulation[1].session.is_none()
                || simulation[1].recent.is_none() && mean.recent.is_some())
        {
            add(
                &format!("{name} latency · generated mean"),
                [mean.session, mean.recent].map(|n| value(n, |ms| format!("{ms:.1} ms"))),
                "Time from the source frame's indicated start to a displayed generated frame.",
                false,
                true,
            );
        }
    }
    Row::Table(rows)
}
