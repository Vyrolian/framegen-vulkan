use super::*;
use std::process;
use std::time::UNIX_EPOCH;

/// The layer's own fixture lines, which the golden record test also reads.
const GOLDEN: &str = include_str!("../../tests/fixtures/pacing-record-golden.txt");

/// The first golden line for `operation`, with the placeholder pid replaced by a number.
fn golden(operation: &str) -> String {
    let needle = format!("operation={operation} ");
    GOLDEN
        .lines()
        .find(|line| line.contains(&needle))
        .expect("golden line")
        .replace("pid=N", "pid=10")
}

/// A scratch directory under the test temporary directory, removed on drop.
struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!("fgvk-live-{tag}-{}-{nanos}", process::id()));
        fs::create_dir_all(&path).expect("create scratch directory");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

fn own() -> u32 {
    own_uid().expect("own uid")
}

#[test]
fn mismatch_requires_a_live_owner_but_no_timing_snapshot() {
    let dir = Scratch::new("gpu");
    let uid = own();
    let path = dir
        .path()
        .join(format!("{SNAPSHOT_PREFIX}{uid}-4242-1.gpu"));
    let mut follower = Follower::new(vec![dir.0.clone()], Some(uid));
    fs::write(
        &path,
        "fgvk-gpu-mismatch-v1 42\nIntegrated GPU\nDiscrete GPU\n",
    )
    .unwrap();
    let file = File::open(&path).unwrap();
    file.try_lock().unwrap();
    follower.poll(SystemTime::now() + Duration::from_secs(3600));
    assert_eq!(follower.view(), &View::NoGame);
    assert_eq!(follower.mismatches.len(), 1);
    let marker = &follower.mismatches[0];
    assert_eq!(marker.profile, 42);
    assert_eq!(marker.actual, "Integrated GPU");
    assert_eq!(marker.required, "Discrete GPU");
    drop(file);
    follower.poll(SystemTime::now());
    assert!(follower.mismatches.is_empty());
}

fn snapshot_name(uid: u32) -> String {
    format!("{SNAPSHOT_PREFIX}{uid}-4242-1{SNAPSHOT_SUFFIX}")
}

fn write_lines(path: &Path, lines: &[String]) {
    let mut text = lines.join("\n");
    text.push('\n');
    fs::write(path, text).expect("write log");
}

/// A time one second after the file's modification, so the file is fresh.
fn fresh_time(path: &Path) -> SystemTime {
    fs::metadata(path)
        .expect("metadata")
        .modified()
        .expect("mtime")
        + Duration::from_secs(1)
}

fn texts(view: &View) -> Vec<String> {
    match view {
        View::NoGame => vec!["NoGame".to_owned()],
        View::Readings(rows) => rows.iter().map(ToString::to_string).collect(),
    }
}

fn summary_line(context: u64, sources: u64, multiplier: u64, modes: &str) -> String {
    format!(
        "framegen-vulkan: present diagnostics: operation=pacing-profile version=2 context={context} pid=10 sample_end_monotonic_ms=1000 window_ms=1000 present_mode=1 sources={sources} output_attempts={} wsi=wayland generated_skip_readiness=0 generated_skip_expedite=0 generated_skip_give_up=0 generated_skip_acquire=0 generated_skip_other=0 internal_images=1 configured_multiplier={multiplier} application_present_modes={modes} real_present_modes=immediate:2 generated_present_modes=immediate:2 swapchain_present_mode=1",
        sources * 2
    )
}

fn request(feedback: u64, source: u64, generated: u8, requested_ns: u64) -> String {
    format!(
        "framegen-vulkan: present diagnostics: operation=pacing-profile-wayland version=2 pid=10 surface_token=12288 event=request feedback={feedback} context=17 source={source} image_index=0 generated={generated} requested_ns={requested_ns} clock_id=1 presentation_now_ns={requested_ns} calibration_span_ns=10"
    )
}

fn presented(feedback: u64, presented_ns: u64, flags: u64) -> String {
    format!(
        "framegen-vulkan: present diagnostics: operation=pacing-profile-wayland version=2 pid=10 surface_token=12288 event=presented feedback={feedback} received_ns={presented_ns} clock_id=1 presented_ns={presented_ns} sequence=0 refresh_ns=5000000 flags={flags} output_id=26"
    )
}

fn discarded(feedback: u64) -> String {
    format!(
        "framegen-vulkan: present diagnostics: operation=pacing-profile-wayland version=2 pid=10 surface_token=12288 event=discarded feedback={feedback} received_ns=1"
    )
}

fn marker(source: u64, generated: u8, start_ns: u64) -> String {
    format!(
        "framegen-vulkan: present diagnostics: operation=pacing-profile-present-marker-gpu version=1 pid=10 context=17 source={source} feedback=2 generated={generated} available=1 marker_start_ns={start_ns} marker_end_ns={start_ns}"
    )
}

fn split(source: u64, fg_start_ns: u64, prepass_end_ns: u64, generated_end_ns: u64) -> String {
    format!(
        "framegen-vulkan: present diagnostics: operation=pacing-profile-gpu-split version=1 pid=10 context=17 source={source} backend_frame=0 game_done_ns=1 source_copy_end_ns=2 fg_start_ns={fg_start_ns} prepass_end_ns={prepass_end_ns} generated_end_ns={generated_end_ns} batch_end_ns=9"
    )
}

/// Two summaries around one window: the shown window is the records between them.
fn window(records: &[String], multiplier: u64) -> Vec<String> {
    let mut lines = vec![summary_line(17, 2, multiplier, "immediate:2")];
    lines.extend(records.iter().cloned());
    lines.push(summary_line(17, 2, multiplier, "immediate:2"));
    lines
}

fn follow(directory: &Path, uid: u32) -> Follower {
    Follower::new(vec![directory.to_path_buf()], Some(uid))
}

fn poll_path(follower: &mut Follower, path: &Path) {
    follower.poll(fresh_time(path));
}

fn assert_row(texts: &[String], expected: &str) {
    assert!(
        texts.iter().any(|text| text == expected),
        "missing {expected:?} in {texts:#?}"
    );
}

#[test]
fn parses_the_golden_summary_and_counts_its_skips() {
    let Some(Record::Summary(summary)) = parse_line(&golden("pacing-profile")) else {
        panic!("golden summary parses");
    };
    assert_eq!(summary.context, 17);
    assert_eq!(summary.window_ms, 1000.0);
    assert_eq!(summary.sources, 2);
    assert_eq!(summary.output_attempts, 2);
    assert_eq!(summary.skipped, 2, "readiness and acquire skips");
    assert_eq!(summary.internal_images, Some(true));
    assert_eq!(summary.configured_multiplier, Some(2));
    assert_eq!(summary.game_modes, "none");
    assert_eq!(summary.generated_modes, "none");
}

#[test]
fn parses_the_golden_marker_and_gpu_split() {
    let Some(Record::Marker(marker)) = parse_line(&golden("pacing-profile-present-marker-gpu"))
    else {
        panic!("golden marker parses");
    };
    assert_eq!(
        marker.key,
        SourceKey {
            pid: 10,
            context: 17,
            source: 4
        }
    );
    assert!(marker.generated);
    assert_eq!(marker.start_ns, 10_008_000);

    let Some(Record::Split(split)) = parse_line(&golden("pacing-profile-gpu-split")) else {
        panic!("golden split parses");
    };
    assert_eq!(split.key.source, 1);
    assert_eq!(split.fg_start_ns, 3000);
    assert_eq!(split.prepass_end_ns, 4000);
    assert_eq!(split.generated_end_ns, 5000);
}

#[test]
fn parses_wayland_request_presented_and_discarded_lines() {
    let Some(Record::Request { key, request }) = parse_line(&request(7, 3, 1, 500)) else {
        panic!("request parses");
    };
    assert_eq!(
        key,
        WaylandKey {
            pid: 10,
            surface: 12288,
            feedback: 7
        }
    );
    assert_eq!(request.context, 17);
    assert_eq!(request.source, 3);
    assert!(request.generated);

    let Some(Record::Presented { presented, .. }) = parse_line(&presented(7, 900, 15)) else {
        panic!("presented parses");
    };
    assert_eq!(presented.presented_ns, 900);
    assert_eq!(presented.refresh_ns, 5_000_000);
    assert_eq!(presented.flags, 15);

    assert_eq!(
        parse_line(&discarded(8)),
        Some(Record::Ended {
            key: WaylandKey {
                pid: 10,
                surface: 12288,
                feedback: 8
            },
            discarded: true,
        })
    );
}

#[test]
fn skips_other_operations_and_unusable_records() {
    assert!(parse_line(&golden("pacing-profile-output")).is_none());
    assert!(parse_line(&golden("pacing-profile-skip")).is_none());
    assert!(parse_line("framegen-vulkan: present diagnostics: operation=pacing-profile-wayland version=2 pid=10 surface_token=1 event=unavailable feedback=1 context=2 source=1 image_index=0 generated=1 requested_ns=3 clock_id=1 reason=3").is_none());
    assert!(
        parse_line(&presented(9, 0, 1)).is_none(),
        "zero on-screen time is not a result"
    );
    assert!(parse_line("no diagnostics here").is_none());
}

#[test]
fn midpoint_error_has_a_known_answer_at_multiplier_two() {
    let dir = Scratch::new("midpoint");
    let name = snapshot_name(own());
    let path = dir.path().join(&name);
    // Reals on screen at 10 and 20 ms; the generated frame at 16 ms is 1 ms after the midpoint 15.
    let records = [
        request(1, 1, 0, 9_000_000),
        presented(1, 10_000_000, 15),
        request(2, 2, 1, 15_500_000),
        presented(2, 16_000_000, 15),
        request(3, 2, 0, 19_000_000),
        presented(3, 20_000_000, 14),
    ];
    write_lines(&path, &window(&records, 2));
    let mut follower = follow(dir.path(), own());
    poll_path(&mut follower, &path);
    let texts = texts(follower.view());
    assert_row(
        &texts,
        "Generated frame: +1.00 ms late (worst 1.00), on screen",
    );
    assert_row(&texts, "Real frames: 2.0 refreshes apart");
}

#[test]
fn multiplier_three_uses_evenly_spaced_targets() {
    let dir = Scratch::new("multiplier-three");
    let name = snapshot_name(own());
    let path = dir.path().join(&name);
    // Reals at 100 and 130 ms; two generated frames between them with targets 110 and 120 ms.
    let records = [
        request(1, 1, 0, 99_000_000),
        presented(1, 100_000_000, 15),
        request(10, 2, 1, 110_000_000),
        presented(10, 111_000_000, 15),
        request(11, 2, 1, 116_000_000),
        presented(11, 117_000_000, 15),
        request(12, 2, 0, 129_000_000),
        presented(12, 130_000_000, 15),
    ];
    write_lines(&path, &window(&records, 3));
    let mut follower = follow(dir.path(), own());
    poll_path(&mut follower, &path);
    assert_row(
        &texts(follower.view()),
        "Generated frame: 1.00 ms early (worst 3.00), on screen",
    );
}

#[test]
fn latest_flags_and_discards_come_from_presented_records() {
    let dir = Scratch::new("flags");
    let name = snapshot_name(own());
    let path = dir.path().join(&name);
    // Flags 15 and 14 both carry ZERO_COPY (0x8); only 15 carries VSYNC (0x1).
    let records = [
        request(1, 1, 0, 9_000_000),
        presented(1, 10_000_000, 15),
        request(2, 2, 0, 19_000_000),
        presented(2, 20_000_000, 14),
        request(3, 3, 0, 29_000_000),
        discarded(3),
    ];
    write_lines(&path, &window(&records, 2));
    let mut follower = follow(dir.path(), own());
    poll_path(&mut follower, &path);
    let texts = texts(follower.view());
    assert_row(&texts, "Direct scanout  true  ·  Tearing  true");
    assert_row(&texts, "Discarded: 1");
    assert!(!texts.iter().any(|text| text.contains('%')));
}

#[test]
fn discards_alone_are_counted_without_a_scanout_reading() {
    let dir = Scratch::new("discards-only");
    let name = snapshot_name(own());
    let path = dir.path().join(&name);
    let records = [request(4, 4, 0, 1_000_000), discarded(4)];
    write_lines(&path, &window(&records, 2));
    let mut follower = follow(dir.path(), own());
    poll_path(&mut follower, &path);
    let texts = texts(follower.view());
    assert_row(&texts, "Discarded: 1");
    assert!(texts.iter().all(|text| !text.starts_with("Scanout")));
}

#[test]
fn marker_placement_is_labelled_as_gpu_clock() {
    let dir = Scratch::new("markers");
    let name = snapshot_name(own());
    let path = dir.path().join(&name);
    let records = [
        marker(1, 0, 10_000_000),
        marker(2, 1, 16_000_000),
        marker(2, 0, 20_000_000),
    ];
    write_lines(&path, &window(&records, 2));
    let mut follower = follow(dir.path(), own());
    poll_path(&mut follower, &path);
    assert_row(
        &texts(follower.view()),
        "Generated frame: +1.00 ms late (worst 1.00), GPU clock",
    );
}

#[test]
fn gpu_cost_is_generated_end_minus_fg_start() {
    let dir = Scratch::new("gpu");
    let name = snapshot_name(own());
    let path = dir.path().join(&name);
    write_lines(
        &path,
        &window(&[split(2, 10_000_000, 11_500_000, 12_500_000)], 2),
    );
    let mut follower = follow(dir.path(), own());
    poll_path(&mut follower, &path);
    assert_row(
        &texts(follower.view()),
        "Generated frame GPU: 2.5 ms (worst 2.5), prepass 1.5",
    );
}

#[test]
fn missing_records_show_the_checkbox_that_writes_them() {
    let dir = Scratch::new("needs");
    let name = snapshot_name(own());
    let path = dir.path().join(&name);
    write_lines(&path, &window(&[], 2));
    let mut follower = follow(dir.path(), own());
    poll_path(&mut follower, &path);
    let texts = texts(follower.view());
    assert_row(&texts, "Generated frame GPU: needs \"GPU cost\"");
    assert!(texts.iter().all(|text| !text.contains("Real frames")));
}

#[test]
fn summary_rates_and_modes_come_from_the_newest_summary() {
    let dir = Scratch::new("rates");
    let name = snapshot_name(own());
    let path = dir.path().join(&name);
    write_lines(
        &path,
        &[
            summary_line(17, 75, 2, "immediate:75"),
            summary_line(17, 75, 2, "immediate:75,fifo:1"),
        ],
    );
    let mut follower = follow(dir.path(), own());
    poll_path(&mut follower, &path);
    let texts = texts(follower.view());
    assert_row(
        &texts,
        "Game: immediate+fifo · Real: immediate · Generated: immediate",
    );
    assert_row(&texts, "Internal images: on");
    assert_row(&texts, "Real 75 fps · Output 150 fps · Skipped 0");
}

#[test]
fn complete_snapshot_replaces_readings_and_carries_session_latency() {
    let dir = Scratch::new("latency");
    let path = dir.path().join(snapshot_name(own()));
    let mut follower = follow(dir.path(), own());
    write_lines(
        &path,
        &[
            "fgvk-live-latency version=2 simulation real 7.2 6.1 generated 4.8 5.3".into(),
            summary_line(17, 60, 2, "immediate:60"),
        ],
    );
    poll_path(&mut follower, &path);
    let rows = texts(follower.view());
    assert_row(
        &rows,
        "Simulation-to-screen latency, real · Session 7.2 ms · Last 5 s 6.1 ms",
    );
    assert!(rows.iter().all(|row| !row.contains("latency, generated")));
    write_lines(
        &path,
        &[
            "fgvk-live-latency version=2 application real 3.0 - generated - -".into(),
            summary_line(17, 60, 4, "immediate:60"),
        ],
    );
    poll_path(&mut follower, &path);
    let rows = texts(follower.view());
    assert_row(
        &rows,
        "Application present-to-screen latency, real · Session 3.0 ms · Last 5 s —",
    );
    assert!(rows
        .iter()
        .all(|row| !row.starts_with("Simulation-to-screen latency, generated")));
}

#[test]
fn live_latency_falls_back_without_mixing_the_two_measurements() {
    let sim = parse_latency("real 33 - generated - -").unwrap();
    let app = parse_latency("real 6 7 generated 9 10").unwrap();
    let rows: Vec<_> = latency_rows(sim, app)
        .iter()
        .map(ToString::to_string)
        .collect();
    assert_row(
        &rows,
        "Simulation-to-screen latency, real · Session 33.0 ms · Last 5 s —",
    );
    assert_row(
        &rows,
        "Application present-to-screen latency, real · Session 6.0 ms · Last 5 s 7.0 ms",
    );
    assert!(rows.iter().all(|row| !row.contains("latency, generated")));
}

#[test]
fn follows_a_snapshot_outside_the_login_runtime_directory() {
    let runtime = Scratch::new("private-runtime");
    let shared = Scratch::new("shared-runtime");
    let path = shared.path().join(snapshot_name(own()));
    write_lines(&path, &window(&[], 2));
    let mut follower = Follower::new(
        vec![runtime.path().into(), shared.path().into()],
        Some(own()),
    );
    poll_path(&mut follower, &path);
    assert_row(
        &texts(follower.view()),
        "Real 2 fps · Output 4 fps · Skipped 0",
    );
}

#[test]
fn idle_snapshot_keeps_the_session_average() {
    let dir = Scratch::new("idle");
    let path = dir.path().join(snapshot_name(own()));
    write_lines(
        &path,
        &[
            "fgvk-live-latency version=2 simulation real 7.2 - generated - -".into(),
            "fgvk-live-idle".into(),
        ],
    );
    let mut follower = follow(dir.path(), own());
    poll_path(&mut follower, &path);
    let rows = texts(follower.view());
    assert_row(&rows, "Waiting for frames");
    assert_row(
        &rows,
        "Simulation-to-screen latency, real · Session 7.2 ms · Last 5 s —",
    );
    assert!(rows.iter().all(|row| !row.contains("fps")));
}

#[test]
fn saved_log_does_not_feed_live_readings() {
    let dir = Scratch::new("saved-log");
    let path = dir
        .path()
        .join(format!("{FILE_PREFIX}{}-4242-1.log", own()));
    write_lines(&path, &window(&[], 2));
    let mut follower = follow(dir.path(), own());
    poll_path(&mut follower, &path);
    assert_eq!(follower.view(), &View::NoGame);
}

#[test]
fn a_stale_snapshot_gives_no_game() {
    let dir = Scratch::new("stale");
    let name = snapshot_name(own());
    let path = dir.path().join(&name);
    write_lines(&path, &window(&[], 2));
    let modified = fs::metadata(&path)
        .expect("metadata")
        .modified()
        .expect("mtime");
    let mut follower = follow(dir.path(), own());
    follower.poll(modified + Duration::from_secs(10));
    assert_eq!(follower.view(), &View::NoGame);
    follower.poll(modified + Duration::from_secs(2));
    assert_ne!(follower.view(), &View::NoGame, "two seconds old is fresh");
}

#[test]
fn nothing_is_shown_before_the_first_poll() {
    let dir = Scratch::new("first");
    let follower = follow(dir.path(), own());
    assert_eq!(follower.view(), &View::NoGame);
}

#[test]
fn a_symlink_is_ignored_even_when_its_target_is_fresh() {
    let dir = Scratch::new("symlink");
    let target = dir.path().join("target.txt");
    write_lines(&target, &window(&[], 2));
    let link = dir.path().join(snapshot_name(own()));
    std::os::unix::fs::symlink(&target, &link).expect("symlink");
    let mut follower = follow(dir.path(), own());
    follower.poll(fresh_time(&target));
    assert_eq!(follower.view(), &View::NoGame);
}

#[test]
fn a_snapshot_named_for_another_uid_is_ignored() {
    let dir = Scratch::new("other-uid");
    let path = dir.path().join(snapshot_name(own().wrapping_add(1)));
    write_lines(&path, &window(&[], 2));
    let mut follower = follow(dir.path(), own());
    follower.poll(fresh_time(&path));
    assert_eq!(follower.view(), &View::NoGame);
}

#[test]
fn a_snapshot_owned_by_another_uid_is_ignored() {
    // Only the file owner can be checked without root: follow a uid this user does not own.
    let dir = Scratch::new("owner");
    let other = own().wrapping_add(1);
    let path = dir.path().join(snapshot_name(other));
    write_lines(&path, &window(&[], 2));
    let mut follower = Follower::new(vec![dir.path().to_path_buf()], Some(other));
    follower.poll(fresh_time(&path));
    assert_eq!(follower.view(), &View::NoGame);
}

#[test]
fn a_missing_uid_follows_nothing() {
    let dir = Scratch::new("no-uid");
    let path = dir.path().join(snapshot_name(own()));
    write_lines(&path, &window(&[], 2));
    let mut follower = Follower::new(vec![dir.path().to_path_buf()], None);
    follower.poll(fresh_time(&path));
    assert_eq!(follower.view(), &View::NoGame);
}

#[test]
fn own_uid_is_the_owner_of_files_this_process_creates() {
    let dir = Scratch::new("uid");
    let path = dir.path().join("probe");
    fs::write(&path, "x").expect("probe");
    let owner = fs::metadata(&path).expect("metadata").uid();
    assert_eq!(own_uid(), Some(owner));
}

#[test]
fn log_directory_follows_the_layer_rules() {
    let with =
        |value: &'static str| move |key: &str| (key == "TMPDIR").then(|| OsString::from(value));
    assert_eq!(
        log_directory(with("/run/user/1000")),
        PathBuf::from("/run/user/1000")
    );
    assert_eq!(log_directory(with("relative")), PathBuf::from("/tmp"));
    assert_eq!(log_directory(with("")), PathBuf::from("/tmp"));
    assert_eq!(log_directory(|_| None), PathBuf::from("/tmp"));
}

const STATS: &str = "fgvk-live-stats version=1 context=17 session game=85.41 shown=171.00 output=171.02 lost=0 skipped=3 scanout=98.0 vsync=2.0 midpoint=50,223,387 gap=90,500,1030 simulation=29600,35900,37800 application=24000,30000,33300 copy=197,249,351 multi=-";
const RECENT: &str = "fgvk-live-stats version=1 context=17 recent game=81.99 shown=164.00 output=164.01 lost=0 skipped=1 scanout=100.0 vsync=0.0 midpoint=55,288,410 gap=80,488,1111 simulation=19700,29000,37000 application=14000,20000,21000 copy=109,200,333 multi=-";

fn panel(session: &str, recent: &str) -> Vec<Row> {
    let s = format!(
        "{session}\n{recent}\n{}\n",
        summary_line(17, 85, 2, "mailbox:85")
    );
    let (false, View::Readings(rows)) = Follower::decode(&s).unwrap() else {
        panic!()
    };
    rows
}

fn metric<'a>(rows: &'a [Reading], section: &str, label: &str) -> &'a Reading {
    rows.iter()
        .find(|r| {
            r.label == label
                && r.distribution
                    .as_ref()
                    .is_some_and(|d| d.section == section)
        })
        .unwrap_or_else(|| panic!("{section} {label}"))
}

#[test]
fn pooled_timings_require_matching_context_and_legacy_mixed_groups_are_unknown() {
    let extra="fgvk-live-pacing version=1 context=17 session submitted=5,10,20 displayed=6,11,21 real_error=7,12,22 generated_error=8,13,23";
    let rows = panel(
        &format!("{STATS}\n{extra}"),
        &format!(
            "{}\n{}",
            RECENT.replace("multi=-", "multi=4,10,12"),
            extra
                .replace("session", "recent")
                .replace("context=17", "context=18")
        ),
    );
    let Row::Table(rows) = rows.last().unwrap() else {
        panic!()
    };
    for (section, label, expected) in [
        ("Schedule accuracy", "Real gap vs plan", "7 µs"),
        ("Schedule accuracy", "Real vs plan", "—"),
        ("Schedule accuracy", "Generated vs plan", "8 µs"),
        ("Sent to driver", "Generated vs even spacing", "5 µs"),
        ("Shown on screen", "Generated vs even spacing", "6 µs"),
    ] {
        let row = metric(rows, section, label);
        assert_eq!((&*row.session, &*row.recent), (expected, "—"));
    }
}

#[test]
fn the_two_present_errors_are_comparable_and_the_interval_stays_separate() {
    let extra="fgvk-live-pacing version=2 context=17 session submitted=- displayed=- real_time=60,65,66 generated_time=60,70,72 real_gap=0,3,7";
    let rows = panel(&format!("{STATS}\n{extra}"), RECENT);
    let Row::Table(rows) = rows.last().unwrap() else {
        panic!()
    };
    let schedule: Vec<_> = rows
        .iter()
        .filter(|row| {
            row.distribution
                .as_ref()
                .is_some_and(|d| d.section == "Schedule accuracy")
        })
        .map(|row| (row.label.as_str(), row.session.as_str()))
        .collect();
    assert_eq!(
        schedule,
        [
            ("Real vs plan", "60 µs"),
            ("Generated vs plan", "60 µs"),
            ("Real gap vs plan", "0 µs")
        ]
    );
}

#[test]
fn display_outages_leave_the_same_rows_in_the_same_order() {
    let missing = || Period {
        submission: Submission {
            unreliable: true,
            midpoint: Some([8, 39, 986]),
            multi: None,
        },
        copy: Some([367, 411, 443]),
        ..Default::default()
    };
    let rows = table([missing(), missing()]);
    assert_eq!(
        metric(&rows, "Sent to driver", "Generated vs even spacing").recent,
        "8 µs"
    );
    assert!(rows.iter().any(|r| r.label == "Real GPU copy"));
    for label in ["Generated vs even spacing", "Real gap vs previous gap"] {
        let r = metric(&rows, "Shown on screen", label);
        assert!(r.session == "—" && r.recent == "—");
    }
    let mut recovered = missing();
    recovered.submission.unreliable = false;
    recovered.midpoint = Some([70, 120, 190]);
    recovered.gap = Some([100, 300, 600]);
    recovered.simulation = Some([16000, 17000, 20000]);
    let before = rows;
    let rows = table([missing(), recovered]);
    assert!(before
        .iter()
        .map(|r| (&r.label, r.group))
        .eq(rows.iter().map(|r| (&r.label, r.group))));
    assert!(rows
        .iter()
        .all(|r| !r.label.contains("samples") && !r.label.contains("Display timing")));
    assert_eq!(rows.iter().filter(|r| r.distribution.is_some()).count(), 8);
    assert!(!rows
        .iter()
        .any(|r| r.label.ends_with("p95") || r.label.ends_with("p99")));
    for label in [
        "Generated vs even spacing",
        "Real gap vs previous gap",
        "Simulation to screen",
    ] {
        assert!(rows
            .iter()
            .any(|r| r.label.starts_with(label) && r.session == "—" && r.recent != "—"));
    }
}

#[test]
fn anti_lag_estimates_keep_their_own_context_and_endpoint() {
    let session = format!("{STATS}\nfgvk-live-antilag version=1 context=17 session submit=24100,25200,26300 screen=32400,33100,35900");
    let recent = format!(
        "{RECENT}\nfgvk-live-antilag version=1 context=17 recent submit=31100,32200,33300 screen=-"
    );
    let rows = panel(&session, &recent);
    let [_, Row::Display(None), Row::Table(readings)] = rows.as_slice() else {
        panic!()
    };
    let row = |label| readings.iter().find(|r| r.label == label).unwrap();
    assert_eq!(row("Anti-Lag to driver (est.) — median").session, "24.1 ms");
    assert!(row("Anti-Lag to driver (est.) — median").extra[1].contains("p99 33.3 ms"));
    assert!(row("Anti-Lag to screen (est.) — median").extra[0].contains("p95 33.1 ms"));
    assert_eq!(row("Anti-Lag to screen (est.) — median").recent, "—");
    let rows = panel(
        &session.replace("context=17 session submit=", "context=19 session submit="),
        RECENT,
    );
    let [_, Row::Display(None), Row::Table(readings)] = rows.as_slice() else {
        panic!()
    };
    assert!(readings
        .iter()
        .filter(|r| r.label.contains("Anti-Lag"))
        .all(|r| r.session == "—" && r.recent == "—"));
}

#[test]
fn anti_lag_sample_counts_limit_each_tail_independently() {
    let session = format!("{STATS}\nfgvk-live-antilag version=2 context=17 session submit_count=100 screen_count=2 submit=24100,25200,26300 screen=32400,33100,35900");
    let recent = format!("{RECENT}\nfgvk-live-antilag version=2 context=17 recent submit_count=20 screen_count=0 submit=31100,32200,33300 screen=-");
    let rows = panel(&session, &recent);
    let [_, Row::Display(None), Row::Table(readings)] = rows.as_slice() else {
        panic!()
    };
    let row = |label| readings.iter().find(|r| r.label == label).unwrap();
    let screen = row("Anti-Lag to screen (est.) — median");
    let submit = row("Anti-Lag to driver (est.) — median");
    assert_eq!(screen.extra, ["2 samples", "0 samples"]);
    assert!(submit.extra[0].contains("p99 26.3 ms"));
    assert!(submit.extra[1].contains("p95 32.2 ms"));
    assert!(!submit.extra[1].contains("p99"));
    assert_eq!(screen.session, "32.4 ms");
}

#[test]
fn host_timing_and_display_counts_have_distinct_sources() {
    let session=format!("{STATS}\nfgvk-live-submit version=1 context=17 session unreliable=1 midpoint=9,22,55 multi=-\nfgvk-live-host version=1 context=17 session mid=2 multi=0 gap_count=1 latency=3 gap=60,201,800 delay=17890,23000,25400");
    let recent=format!("{RECENT}\nfgvk-live-host version=1 context=18 recent mid=1 multi=0 gap_count=0 latency=2 gap=1,2,3 delay=4,5,6");
    let rows = panel(&session, &recent);
    let [_, Row::Display(None), Row::Table(table)] = rows.as_slice() else {
        panic!()
    };
    for (label, count) in [
        ("Generated vs even spacing", 2),
        ("Real gap vs previous gap", 1),
        ("Game present to screen", 3),
    ] {
        let row = table
            .iter()
            .find(|r| {
                r.label.starts_with(label)
                    && r.distribution
                        .as_ref()
                        .is_none_or(|d| d.section == "Shown on screen")
            })
            .unwrap();
        assert!(row.extra[0].starts_with(&format!("{count} sample")));
        assert!(!row.extra[1].contains("sample"));
    }
    for (name, value) in [
        ("Game present to driver — median", "17.89 ms"),
        ("Real gap vs previous gap", "0.06 ms"),
    ] {
        let r = table.iter().find(|r| r.label == name).unwrap();
        assert_eq!(r.session, value);
        assert_eq!(r.recent, "—");
    }
}

#[test]
fn submission_stats_are_optional_and_match_the_context() {
    let rows = panel(
        &format!("{STATS}\nfgvk-live-submit version=1 context=17 session unreliable=1 midpoint=12,123,456 multi=-"),
        &format!("{RECENT}\nfgvk-live-submit version=1 context=18 recent unreliable=0 midpoint=22,222,333 multi=-"),
    );
    let [_, Row::Display(None), Row::Table(table)] = rows.as_slice() else {
        panic!()
    };
    assert!(
        metric(table, "Shown on screen", "Generated vs even spacing").extra[0]
            .contains("Invalid display times excluded")
    );
    let row = metric(table, "Sent to driver", "Generated vs even spacing");
    assert_eq!(row.session, "12 µs");
    assert_eq!(row.recent, "—");
}

#[test]
fn current_flags_use_the_latest_matching_feedback_even_in_the_first_window() {
    let events = [
        request(1, 1, 0, 10),
        presented(1, 12, 15),
        request(2, 2, 1, 13),
        presented(2, 14, 6),
        request(3, 3, 0, 16).replace("context=17", "context=18"),
        presented(3, 18, 15),
    ]
    .join("\n");
    let rows = panel(STATS, &format!("{RECENT}\n{events}"));
    assert_eq!(rows[1], Row::Display(Some(6)));
    assert_eq!(
        rows[1].to_string(),
        "Direct scanout  false  ·  Tearing  true"
    );
    assert_eq!(
        Row::Display(Some(15)).to_string(),
        "Direct scanout  true  ·  Tearing  false"
    );
    assert_eq!(panel(STATS, RECENT)[1], Row::Display(None));
}

#[test]
fn stats_match_the_session_and_recent_readings() {
    let rows = panel(STATS, RECENT);
    let [Row::Text(mode), Row::Display(None), Row::Table(table)] = rows.as_slice() else {
        panic!("{rows:?}")
    };
    assert_eq!(
        mode,
        "Game: mailbox · Real: immediate · Generated: immediate"
    );
    for (label, a, b) in [
        ("Game FPS", "85.41", "81.99"),
        ("Displayed FPS", "171.00", "164.00"),
        (
            "Shown on screen · Generated vs even spacing — median",
            "50 µs",
            "55 µs",
        ),
        (
            "Shown on screen · Generated vs even spacing — p95",
            "223 µs",
            "288 µs",
        ),
        (
            "Shown on screen · Generated vs even spacing — p99",
            "387 µs",
            "410 µs",
        ),
        (
            "Shown on screen · Real gap vs previous gap — p99",
            "1.03 ms",
            "1.11 ms",
        ),
        ("Simulation to screen — median", "29.6 ms", "19.7 ms"),
        ("GPU cost · Real GPU copy — median", "0.197 ms", "0.109 ms"),
        ("GPU cost · Real GPU copy — p95", "0.249 ms", "0.200 ms"),
        ("GPU cost · Real GPU copy — p99", "0.351 ms", "0.333 ms"),
        ("Game present to screen — median", "24.0 ms", "14.0 ms"),
        ("Lost frames", "0", "0"),
        ("Skipped generation", "3", "1"),
    ] {
        let (_, x, y) = table
            .iter()
            .flat_map(Reading::export_rows)
            .find(|(name, _, _)| name == label)
            .unwrap_or_else(|| panic!("{label}"));
        assert_eq!((x, y), (a, b), "{label}");
    }
    let copy = table.iter().find(|r| r.label == "Real GPU copy").unwrap();
    assert!(copy.extra[0].contains("p95 0.249 ms"));
    assert!(copy.extra[1].contains("p99 0.333 ms"));
    assert!(table
        .iter()
        .all(|r| !r.label.contains("scanout") && !r.label.contains("sync flag")));
}

#[test]
fn live_table_keeps_only_real_latency_even_with_legacy_means() {
    let rows = panel(
        &format!("fgvk-live-latency version=2 simulation real 7.2 6.1 generated 4.8 5.3\n{STATS}"),
        RECENT,
    );
    let [Row::Text(_), Row::Display(None), Row::Table(table)] = rows.as_slice() else {
        panic!("{rows:?}")
    };
    assert_eq!(
        table
            .iter()
            .filter(|r| r.label == "Simulation to screen — median"
                || r.label == "Game present to screen — median")
            .count(),
        2
    );
    assert!(table.iter().all(|r| !r.label.contains("generated mean")));
}

#[test]
fn stats_require_both_periods_from_one_context() {
    for broken in [
        RECENT.replace("context=17", "context=1"),
        RECENT.replace("81.99", "NaN"),
        RECENT.replace("100.0", "101.0"),
        RECENT.replace("55,288,410", "400,2,1"),
        RECENT.replace("recent", "session"),
        RECENT.replace("version=1", "version=2"),
        format!("{RECENT}\n{RECENT}"),
        String::new(),
    ] {
        let rows = panel(STATS, &broken);
        assert!(rows.iter().all(|r| !matches!(r, Row::Table(_))), "{broken}");
        assert!(rows.iter().any(|r| r.to_string().contains("mailbox")));
    }
}

#[test]
fn stats_keep_latency_origins_separate_and_show_missing_as_unknown() {
    let recent = RECENT
        .replace("simulation=19700,29000,37000", "simulation=-")
        .replace("copy=109,200,333", "copy=-")
        .replace("shown=164.00", "shown=-")
        .replace("lost=0", "lost=-");
    let rows = panel(STATS, &recent);
    let text = rows.last().unwrap().to_string();
    for row in [
        "Simulation to screen — median | 29.6 ms | —",
        "Game present to screen — median | 24.0 ms | 14.0 ms",
        "Real GPU copy — median | 0.197 ms | —",
        "Displayed FPS | 171.00 | —",
        "Submitted FPS | 171.02 | 164.01",
        "Lost frames | 0 | —",
    ] {
        assert!(text.contains(row), "{text}");
    }
}
