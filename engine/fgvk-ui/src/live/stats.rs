//! The optional versioned statistics in a renderer snapshot. Legacy snapshots
//! still work, including those from a game left running during a UI upgrade.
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
    pub scanout: Option<f64>,
    pub vsync: Option<f64>,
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
    let unreliable = periods.iter().any(|p| p.submission.unreliable);
    if unreliable {
        let quality = |p: &Period| {
            if !p.submission.unreliable {
                "—"
            } else if [p.midpoint, p.multi, p.gap, p.simulation, p.application]
                .iter()
                .any(Option::is_some)
            {
                "Partial"
            } else {
                "Unreliable"
            }
            .to_owned()
        };
        add("Display timing", periods.map(quality),
            "The compositor gave early, repeated or reversed display times. Partial means only reliable stretches contribute to display timing. FPS and loss counts still use compositor feedback.", true, true);
        for (index, label) in [
            "Display midpoint samples",
            "Display spacing samples",
            "Real gap samples",
            "Present latency samples",
        ]
        .into_iter()
        .enumerate()
        {
            let counts = periods.map(|p| p.host.display_counts.map(|n| n[index]));
            if counts.iter().any(|n| n.is_some_and(|n| n > 0)) {
                add(label,counts.map(|n|value(n,|n|n.to_string())),
                    "Number of usable display measurements behind the percentiles. A few samples may represent only a brief stretch of the run.",false,false);
            }
        }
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
    if periods.iter().any(|p| p.submission.midpoint.is_some()) {
        series("Submission midpoint error", periods.map(|p|p.submission.midpoint), micros,
            "How far the generated present call was from halfway between the two real present calls. This measures FGVK scheduling before display.");
    }
    if periods.iter().any(|p| p.submission.multi.is_some()) {
        series(
            "Submission spacing error",
            periods.map(|p| p.submission.multi),
            micros,
            "Distance from evenly spaced present calls between real frames, before display.",
        );
    }
    if unreliable
        || periods
            .iter()
            .any(|p| p.output.is_some() && p.shown.is_none())
    {
        if periods.iter().any(|p| p.host.gap.is_some()) {
            series("Real submit gap change",periods.map(|p|p.host.gap),millis,
                "Absolute change between consecutive intervals at FGVK’s real-frame present calls, before display.");
        }
        if periods.iter().any(|p| p.host.delay.is_some()) {
            series("Game present to submit",periods.map(|p|p.host.delay),millis,
                "From the game entering present to FGVK calling the driver for that real frame. Excludes later driver, compositor and screen time.");
        }
    }
    if session.midpoint.is_some()
        || recent.midpoint.is_some()
        || !unreliable && session.multi.is_none() && session.submission.multi.is_none()
    {
        series("Midpoint error",periods.map(|p|p.midpoint),micros,"Absolute distance of a generated frame from halfway between its two displayed real neighbours.");
    }
    if session.multi.is_some() || recent.multi.is_some() {
        series("Generated spacing error",periods.map(|p|p.multi),micros,"With multiple generated frames between displayed real frames, distance from each evenly spaced position.");
    }
    if !unreliable || periods.iter().any(|p| p.gap.is_some()) {
        series(
            "Real frame gap change",
            periods.map(|p| p.gap),
            millis,
            "Absolute change between consecutive gaps in displayed real frames.",
        );
    }
    if periods.iter().any(|p| p.simulation.is_some()) {
        series(
            "Simulation latency",
            periods.map(|p| p.simulation),
            latency,
            "Reflex simulation start to the display time of the real frame.",
        );
    }
    if !unreliable && session.simulation.is_none()
        || periods
            .iter()
            .any(|p| p.simulation.is_none() && p.application.is_some())
    {
        series("Present latency",periods.map(|p|p.application),latency,"Application vkQueuePresentKHR entry to the display time of the real frame. No simulation marker is needed.");
    }
    series("Real GPU copy",periods.map(|p|p.copy),copy,"GPU timestamps from the transfer stage to the end of the real frame copy. Excludes CPU time and generated frames.");
    for (index, endpoint, data, detail) in [
        (0, "submit", periods.map(|p| p.anti_lag.submit),
         "End of the Anti-Lag input wait to the real frame’s present call. Includes game rendering. Without frame IDs, one input between game presents gives an estimate."),
        (1, "screen", periods.map(|p| p.anti_lag.screen),
         "End of the Anti-Lag input wait to the real frame’s reported display time. Requires reliable display timestamps. Excludes mouse and panel latency."),
    ] {
        if data.iter().all(Option::is_none) {
            continue;
        }
        let counts = periods.map(|p| p.anti_lag.counts.map(|n| n[index]));
        if counts.iter().any(Option::is_some) {
            add(&format!("Anti-Lag {endpoint} samples"), counts.map(|n|value(n,|n|n.to_string())),
                "Usable estimates in this period. A few samples may cover only a brief stretch. The p95 and p99 readings require at least 20 and 100 samples respectively.", false,true);
        }
        for (i,(label,minimum)) in [("median",1),("p95",20),("p99",100)].into_iter().enumerate() {
            add(&format!("Anti-Lag to {endpoint} (est.) — {label}"),
                [0,1].map(|j| value(data[j].filter(|_| counts[j].is_none_or(|n| n>=minimum)).map(|d| d[i]),latency)),
                detail, i==0, i==0 && counts.iter().all(Option::is_none));
        }
    }
    add(
        "Lost frames",
        periods.map(|p| value(p.lost, |n| n.to_string())),
        "Outputs explicitly discarded by the compositor. Missing callbacks do not count as losses.",
        true,
        true,
    );
    if session.skipped.is_some() {
        add(
            "Skipped generation",
            periods.map(|p| value(p.skipped, |n| n.to_string())),
            "Planned generated frames skipped by the renderer before presentation.",
            false,
            false,
        );
    }
    let percent = |v| value(v, |n: f64| format!("{n:.0}%"));
    add("Direct scanout",periods.map(|p|percent(p.scanout)),"Share of displayed frames with the compositor’s zero-copy flag. This is a scanout indication.",false,true);
    add(
        "Compositor sync flag",
        periods.map(|p| percent(p.vsync)),
        "Share of displayed frames with the compositor's VSync flag.",
        false,
        false,
    );
    rows
}
