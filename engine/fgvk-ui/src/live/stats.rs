//! The optional versioned statistics in a renderer snapshot. Legacy snapshots
//! still work, including those from a game left running during a UI upgrade.
#[derive(Debug, PartialEq)]
pub struct Reading {
    pub label: String,
    pub session: String,
    pub recent: String,
    pub detail: &'static str,
    pub extra: [String; 2],
    pub emphasis: bool,
    pub group: bool,
}

type Percentiles = Option<[u64; 3]>;

#[derive(Default)]
pub(crate) struct Submission {
    pub unreliable: bool,
    pub midpoint: Percentiles,
    pub multi: Percentiles,
}

#[derive(Default)]
pub(crate) struct Host {
    pub gap: Percentiles,
    pub delay: Percentiles,
    pub display_counts: Option<[u64; 4]>,
}

#[derive(Default)]
pub(crate) struct AntiLag {
    pub counts: Option<[u64; 2]>,
    pub submit: Percentiles,
    pub screen: Percentiles,
}

/// What the table shows for one period.
#[derive(Default)]
pub(crate) struct Period {
    pub submission: Submission,
    pub host: Host,
    pub anti_lag: AntiLag,
    pub context: u64,
    pub game: Option<f64>,
    pub shown: Option<f64>,
    pub output: Option<f64>,
    pub lost: Option<u64>,
    pub skipped: Option<u64>,
    pub midpoint: Percentiles,
    pub gap: Percentiles,
    pub simulation: Percentiles,
    pub application: Percentiles,
    pub copy: Percentiles,
    pub multi: Percentiles,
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
        submission: Submission::default(),
        host: Host::default(),
        anti_lag: AntiLag::default(),
        context,
        game: number(field("game=")?, 1e9)?,
        shown: number(field("shown=")?, 1e9)?,
        output: number(field("output=")?, 1e9)?,
        lost: match field("lost=")? {
            "-" => None,
            n => Some(n.parse().ok()?),
        },
        skipped: Some(field("skipped=")?.parse().ok()?),
        midpoint: {
            // Validate legacy percentages, but never infer current flags from them.
            number(field("scanout=")?, 100.0)?;
            number(field("vsync=")?, 100.0)?;
            triple(field("midpoint=")?)?
        },
        gap: triple(field("gap=")?)?,
        simulation: triple(field("simulation=")?)?,
        application: triple(field("application=")?)?,
        copy: triple(field("copy=")?)?,
        multi: triple(field("multi=")?)?,
    };
    it.next().is_none().then_some((index, period))
}

pub(super) fn anti_lag(line: &str) -> Option<(usize, u64, AntiLag)> {
    let mut fields = line
        .strip_prefix("fgvk-live-antilag ")?
        .split_ascii_whitespace();
    let counted = match fields.next()? {
        "version=1" => false,
        "version=2" => true,
        _ => return None,
    };
    let context = fields.next()?.strip_prefix("context=")?.parse().ok()?;
    let index = match fields.next()? {
        "session" => 0,
        "recent" => 1,
        _ => return None,
    };
    let counts = if counted {
        Some([
            fields
                .next()?
                .strip_prefix("submit_count=")?
                .parse::<u64>()
                .ok()?,
            fields
                .next()?
                .strip_prefix("screen_count=")?
                .parse::<u64>()
                .ok()?,
        ])
    } else {
        None
    };
    let submit = triple(fields.next()?.strip_prefix("submit=")?)?;
    let screen = triple(fields.next()?.strip_prefix("screen=")?)?;
    if counts.is_some_and(|[a, b]| (a > 0) != submit.is_some() || (b > 0) != screen.is_some()) {
        return None;
    }
    fields.next().is_none().then_some((
        index,
        context,
        AntiLag {
            submit,
            screen,
            counts,
        },
    ))
}

pub(super) fn host(line: &str) -> Option<(usize, u64, Host)> {
    let mut fields = line
        .strip_prefix("fgvk-live-host version=1 ")?
        .split_ascii_whitespace();
    let context = fields.next()?.strip_prefix("context=")?.parse().ok()?;
    let index = match fields.next()? {
        "session" => 0,
        "recent" => 1,
        _ => return None,
    };
    let mut count = |name: &str| fields.next()?.strip_prefix(name)?.parse::<u64>().ok();
    let display_counts = Some([
        count("mid=")?,
        count("multi=")?,
        count("gap_count=")?,
        count("latency=")?,
    ]);
    let gap = triple(fields.next()?.strip_prefix("gap=")?)?;
    let delay = triple(fields.next()?.strip_prefix("delay=")?)?;
    fields.next().is_none().then_some((
        index,
        context,
        Host {
            gap,
            delay,
            display_counts,
        },
    ))
}

pub(super) fn submission(line: &str) -> Option<(usize, u64, Submission)> {
    let mut fields = line
        .strip_prefix("fgvk-live-submit version=1 ")?
        .split_ascii_whitespace();
    let context = fields.next()?.strip_prefix("context=")?.parse().ok()?;
    let index = match fields.next()? {
        "session" => 0,
        "recent" => 1,
        _ => return None,
    };
    let unreliable = match fields.next()? {
        "unreliable=1" => true,
        "unreliable=0" => false,
        _ => return None,
    };
    let midpoint = triple(fields.next()?.strip_prefix("midpoint=")?)?;
    let multi = triple(fields.next()?.strip_prefix("multi=")?)?;
    fields.next().is_none().then_some((
        index,
        context,
        Submission {
            unreliable,
            midpoint,
            multi,
        },
    ))
}

fn value<T>(x: Option<T>, fmt: impl FnOnce(T) -> String) -> String {
    x.map_or_else(|| "—".to_owned(), fmt)
}

enum Coverage {
    Submit,
    Screen,
    Display(usize),
    Input(usize),
}

enum Layout {
    First,
    Next,
    Distribution,
}

// The order and height are independent of coverage. A missing sample
// changes one cell, including while dragging a saved log selection.
pub(crate) fn table([session, recent]: [Period; 2]) -> Vec<Reading> {
    let periods = [&session, &recent];
    let mut rows = Vec::new();
    let mut add =
        |name: &str, [session, recent]: [String; 2], detail: &'static str, emphasis, group| {
            rows.push(Reading {
                label: name.to_owned(),
                session,
                recent,
                detail,
                extra: Default::default(),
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
        "Submitted FPS",
        periods.map(|p| fps(p.output)),
        "Real and generated present calls per second.",
        false,
        false,
    );
    add(
        "Displayed FPS",
        periods.map(|p| fps(p.shown)),
        "Outputs the compositor reported as displayed, including generated frames.",
        true,
        false,
    );
    let micros = |x: u64| format!("{x} µs");
    let millis = |x: u64| format!("{:.2} ms", x as f64 / 1000.);
    let latency = |x: u64| format!("{:.1} ms", x as f64 / 1000.);
    let copy = |x: u64| format!("{:.3} ms", x as f64 / 1000.);
    use Coverage::{Display, Input, Screen, Submit};
    use Layout::{Distribution, First, Next};
    let mut series = |label: &str,
                      data: [Percentiles; 2],
                      format: fn(u64) -> String,
                      detail: &'static str,
                      coverage: Coverage,
                      layout: Layout| {
        let counts = periods.map(|p| match coverage {
            Display(i) => p.host.display_counts.map(|n| n[i]),
            Input(i) => p.anti_lag.counts.map(|n| n[i]),
            Screen | Submit => None,
        });
        let screen = matches!(coverage, Display(_) | Screen | Input(1));
        let sample = |j: usize, i: usize| {
            let minimum = if matches!(coverage, Input(_)) {
                [1, 20, 100][i]
            } else {
                1
            };
            data[j]
                .filter(|_| counts[j].is_none_or(|n| n >= minimum))
                .map(|t| t[i])
        };
        let extra = [0, 1].map(|j| {
            let mut fields = Vec::new();
            if let Some(n) = counts[j] {
                fields.push(if n == 1 {
                    "1 sample".into()
                } else {
                    format!("{n} samples")
                });
            }
            if screen && periods[j].submission.unreliable {
                fields.push("Invalid display times excluded".to_owned());
            }
            for (i, name) in [(1, "p95"), (2, "p99")] {
                if let Some(t) = sample(j, i) {
                    fields.push(format!("{name} {}", format(t)));
                }
            }
            fields.join(" · ")
        });
        let length = if matches!(layout, Distribution) { 3 } else { 1 };
        for (i, name) in ["median", "p95", "p99"].iter().take(length).enumerate() {
            let [session, recent] = [0, 1].map(|j| value(sample(j, i), format));
            rows.push(Reading {
                label: format!("{label} — {name}"),
                session,
                recent,
                detail,
                extra: extra.clone(),
                emphasis: i == 0,
                group: !matches!(layout, Next) && i == 0,
            });
        }
    };
    series(
        "Submission midpoint error",
        periods.map(|p| p.submission.midpoint),
        micros,
        "How far the generated present call was from halfway between the two real present calls.",
        Submit,
        First,
    );
    series(
        "Submission spacing error",
        periods.map(|p| p.submission.multi),
        micros,
        "Distance from evenly spaced present calls when there are multiple generated frames between real frames.",
        Submit,
        Next,
    );
    series(
        "Real submit gap change",
        periods.map(|p| p.host.gap),
        millis,
        "Absolute change between consecutive intervals at FGVK’s real-frame present calls, before display.",
        Submit,
        Next,
    );
    series(
        "Midpoint error",
        periods.map(|p| p.midpoint),
        micros,
        "Absolute distance of a generated frame from halfway between its two displayed real neighbours.",
        Display(0),
        Distribution,
    );
    series(
        "Generated spacing error",
        periods.map(|p| p.multi),
        micros,
        "With multiple generated frames between displayed real frames, distance from each evenly spaced position.",
        Display(1),
        Next,
    );
    series(
        "Real frame gap change",
        periods.map(|p| p.gap),
        millis,
        "Absolute change between consecutive gaps in displayed real frames.",
        Display(2),
        Distribution,
    );
    series(
        "Game present to submit",
        periods.map(|p| p.host.delay),
        millis,
        "Time from the game entering present to FGVK calling the driver for that real frame. Excludes later driver, compositor and screen time.",
        Submit,
        First,
    );
    series(
        "Present latency",
        periods.map(|p| p.application),
        latency,
        "Application vkQueuePresentKHR entry to the display time of the real frame.",
        Display(3),
        Next,
    );
    series(
        "Simulation latency",
        periods.map(|p| p.simulation),
        latency,
        "Reflex simulation start to the display time of the real frame.",
        Screen,
        Next,
    );
    series(
        "Anti-Lag to submit (est.)",
        periods.map(|p| p.anti_lag.submit),
        latency,
        "End of the Anti-Lag input wait to the real frame’s present call. Includes game rendering. Without frame IDs, one input between game presents gives an estimate.",
        Input(0),
        Next,
    );
    series(
        "Anti-Lag to screen (est.)",
        periods.map(|p| p.anti_lag.screen),
        latency,
        "End of the Anti-Lag input wait to the real frame’s reported display time. Requires reliable display timestamps. Excludes mouse and panel latency.",
        Input(1),
        Next,
    );
    series(
        "Real GPU copy",
        periods.map(|p| p.copy),
        copy,
        "GPU timestamps from the transfer stage to the end of the real frame copy. Excludes CPU time and generated frames.",
        Submit,
        First,
    );
    for (name, counts, detail, first) in [
        ("Lost frames", periods.map(|p| p.lost), "Outputs explicitly discarded by the compositor. Missing callbacks do not count as losses.",true),
        ("Skipped generation",periods.map(|p|p.skipped),"Planned generated frames skipped by the renderer before presentation.",false)
    ] {
        let [session,recent]=counts.map(|n|value(n,|n|n.to_string()));
        rows.push(Reading {label:name.into(),session,recent,detail,extra:Default::default(),emphasis:first,group:first});
    }
    rows
}
