// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
use fgvk_config::{config_path, Config, Identity, Match, Watch};
use fgvk_policy::profile::{CopyMode, Multiplier, Output, Replacement, Runtime};
use std::{
    fs,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

const FIXTURE: &str = include_str!("profiles.toml");
fn env<'a>(items: &'a [(&str, &str)]) -> impl Fn(&str) -> Option<String> + 'a {
    move |key| {
        items
            .iter()
            .find(|(k, _)| *k == key)
            .map(|(_, v)| v.to_string())
    }
}

#[test]
fn empty_suffixes_do_not_match_every_program_and_bad_profiles_fail() {
    for profile in ["profile = [1,2]", "[profile]", "global = false"] {
        assert!(Config::parse(&format!("version=2\n{profile}")).is_err());
    }
    let config =
        Config::parse("version=2\nprofile=[{active_in=''}, {active_in=['','game']}]").unwrap();
    assert!(config.entries()[0].active_in.is_empty());
    assert_eq!(config.entries()[1].active_in, ["game"]);
}

#[test]
fn legacy_defaults_and_overrides_are_distinct() {
    let cfg = Config::parse(FIXTURE).unwrap();
    let entries = cfg.entries();
    assert_eq!(entries.len(), 5);
    let fallback = entries[0].profile();
    assert_eq!(entries[0].dll(), Some("/synthetic/example.dll"));
    assert!(fallback.startup.allow_fp16);
    assert!(!fallback.resources.optical_flow);
    assert_eq!(
        (
            fallback.reserved(),
            fallback.demand(),
            fallback.effective_cap()
        ),
        (4, 0, 0)
    );
    let game = entries[1].profile();
    assert_eq!(entries[1].dll(), None);
    assert!(game.resources.optical_flow);
    assert!(game.startup.image_compatibility);
    assert!(!game.startup.allow_fp16);
    assert!(game.resources.lighter);
    assert_eq!(game.resources.scale, 0.75);
    assert_eq!(game.device.gpu, Some("card"));
    assert_eq!((game.demand(), game.effective_cap()), (2, 60));
    assert_eq!(entries[2].profile().reserved(), 0);
    assert_eq!(entries[3].profile().device.gpu, None);
    assert_eq!(entries[3].profile().resources.scale, 0.8);
    assert!(!entries[3].profile().resources.lighter);
}

#[test]
fn compatibility_is_off_unless_the_profile_asks_for_it() {
    let read = |value: &str| {
        Config::parse(&format!("version = 2\n[[profile]]\n{value}\n"))
            .map(|c| c.entries()[0].profile().startup)
            .unwrap()
    };
    for value in ["", "compatibility = false", "compatibility = 'yes'"] {
        assert!(!read(value).compatibility, "{value}");
    }
    let startup = read("compatibility = true");
    assert!(startup.compatibility);
    // Not the native path, which has its own key.
    assert!(!startup.image_compatibility);
}

#[test]
fn copy_queue_preserves_legacy_profiles_and_is_independent_of_presentation() {
    let read = |option: &str| {
        Config::parse(&format!("version=2\n[[profile]]\n{option}"))
            .unwrap()
            .entries()[0]
            .profile()
            .startup
    };
    for option in ["", "compatibility=true", "nvidia_transfer_queue='yes'"] {
        assert_eq!(read(option).copy_queue, CopyMode::Auto);
    }
    let startup = read("nvidia_transfer_queue=true");
    assert_eq!(startup.copy_queue, CopyMode::Transfer);
    for (name, expected) in [
        ("encode", CopyMode::Encode),
        ("transfer", CopyMode::Transfer),
        ("compute", CopyMode::Compute),
        ("graphics", CopyMode::Graphics),
        ("auto", CopyMode::Auto),
        ("other", CopyMode::Auto),
    ] {
        assert_eq!(
            read(&format!("nvidia_transfer_queue=true\ncopy_queue='{name}'")).copy_queue,
            expected
        );
    }
    assert!(!startup.compatibility);
    assert_eq!(startup.output, Output::Auto);
}

#[test]
fn live_readings_follow_the_selected_game_even_with_shared_pacing() {
    let config = Config::parse(
        "version=2\n[global]\noutput_route='auto'\n[[profile]]\nname='A'\nlive_readings=true\n[[profile]]\nname='B'\nlive_readings=false\n[[profile]]\nname='C'\n",
    ).unwrap();
    for (name, expected) in [("A", Some(true)), ("B", Some(false)), ("C", None)] {
        let identity = Identity {
            requested: Some(name.to_string()),
            ..Identity::default()
        };
        assert_eq!(
            config.select(&identity).unwrap().entry.live_readings,
            expected
        );
    }
}

#[test]
fn renderer_settings_follow_the_physical_gpu_while_game_choices_stay_on_the_profile() {
    let config = Config::parse(
        r#"
        version=2
        [global]
        copy_queue='graphics'
        buffer_copy=true
        cadence_history=6
        [gpu_settings."a.b"]
        isolate_output=false
        output_route='compute'
        copy_queue='encode'
        compatibility=true
        cadence_history=1
        allow_fp16=false
        [gpu_settings.Other]
        isolated_overlap=false
        prefer_mailbox=true
        anti_lag_target=false
        output_route='graphics'
        buffer_copy=false
        [gpu_settings.Empty]
        unknown=1
        [[profile]]
        name='Anywhere'
        multiplier=4
        allow_fp16=true
        [[profile]]
        name='Pinned'
        gpu='a.b'
    "#,
    )
    .unwrap();
    let game = &config.entries()[0];
    let default = game.profile();
    assert_eq!(default.startup.copy_queue, CopyMode::Graphics);
    for name in [None, Some("Empty"), Some("absent")] {
        assert_eq!(game.profile_for_gpu(name), default);
    }
    let a = game.profile_for_gpu(Some("a.b"));
    let b = game.profile_for_gpu(Some("Other"));
    assert!(a.startup.allow_fp16 && a.startup.compatibility);
    assert_eq!(a.resources.multiplier, Multiplier::Four);
    assert_eq!(a.device.gpu, None);
    assert_eq!(a.startup.copy_queue, CopyMode::Encode);
    assert_eq!(a.startup.output, Output::Compute);
    assert_eq!(a.startup.tuning.cadence_history, 1);
    assert_eq!(a.startup.buffer_copy, None);
    assert!(!a.startup.isolate_output);
    assert!(b.startup.isolate_output && default.startup.isolate_output);
    assert!(!b.startup.isolated_overlap);
    assert!(b.startup.prefer_mailbox);
    assert!(!a.startup.prefer_mailbox && !default.startup.prefer_mailbox);
    assert!(!b.startup.anti_lag_target);
    assert!(a.startup.isolated_overlap && default.startup.isolated_overlap);
    assert!(a.startup.anti_lag_target && default.startup.anti_lag_target);
    assert_eq!(b.startup.buffer_copy, Some(false));
    assert_eq!(b.startup.output, Output::Graphics);
    assert_eq!(b.startup.copy_queue, CopyMode::Auto);
    let pinned = config.entries()[1].profile();
    assert_eq!(pinned.device.gpu, Some("a.b"));
    assert_eq!(pinned.startup.copy_queue, CopyMode::Encode);
    assert!(!pinned.startup.allow_fp16);
}

#[test]
fn global_settings_apply_to_every_profile_and_keep_their_own_limits() {
    use fgvk_policy::tuning::{Rule, Tuning};
    let config = Config::parse(
        "version=2
        [global]
        default_profile='A'
        compatibility=true
        buffer_copy=true
        copy_queue='encode'
        output_route='compute'
        cadence_history=2
        midpoint_history=0
        target_wake_history=1
        target_reflex_headroom=0
        target_early_wake=false
        target_late_grace=false
        pacing_optimize_waits=0
        pacing_release_margin=22
        [[profile]]
        name='A'
        compatibility=false
        base_fps_cap=75
        [[profile]]
        name='B'
        buffer_copy=false
        output_route='graphics'
        copy_queue='transfer'
        pacing_release_margin=10
        allow_fp16=true",
    )
    .unwrap();
    let mut expected = Tuning {
        rules: Default::default(),
        cadence_history: 2,
        midpoint_history: 0,
        history: 1,
        headroom: 0,
        early_wake: false,
        late_grace: false,
    };
    expected.rules.set(Rule::Margin, 22);
    expected.rules.set(Rule::OptimizeWaits, 0);
    for entry in config.entries() {
        let start = entry.profile().startup;
        assert!(start.compatibility);
        assert_eq!(start.buffer_copy, Some(true));
        assert_eq!(start.output, Output::Compute);
        assert_eq!(start.copy_queue, CopyMode::Encode);
        assert_eq!(start.tuning, expected);
    }
    assert_eq!(config.entries()[0].profile().base_fps_cap, 75);
    assert_eq!(config.entries()[1].profile().base_fps_cap, 0);
    assert!(config.entries()[1].profile().startup.allow_fp16);
    assert!(!config.entries()[0].profile().startup.allow_fp16);
}

#[test]
fn shared_settings_handle_bounds_and_legacy_inline_profiles() {
    use fgvk_policy::tuning::Tuning;
    let invalid = Config::parse("version=2\n[global]\ncadence_history=-1\nmidpoint_history=33\ntarget_wake_history=9\ntarget_reflex_headroom=-1\n[[profile]]\nbuffer_copy=true").unwrap();
    let start = invalid.entries()[0].profile().startup;
    assert_eq!(start.tuning, Tuning::DEFAULT);
    assert_eq!(start.buffer_copy, None);
    let config = Config::parse("version=2\nglobal={default_profile='B'}\nprofile=[{name='A'}, {name='B',cadence_history=0,midpoint_history=32,buffer_copy=false,copy_queue='transfer'}]").unwrap();
    for entry in config.entries() {
        let start = entry.profile().startup;
        assert_eq!(
            (start.tuning.cadence_history, start.tuning.midpoint_history),
            (0, 32)
        );
        assert_eq!(start.buffer_copy, Some(false));
        assert_eq!(start.copy_queue, CopyMode::Transfer);
    }
}

#[test]
fn output_route_sets_the_defaults_that_the_environment_overrides() {
    let read = |value: &str| {
        Config::parse(&format!("version = 2\n[[profile]]\n{value}\n"))
            .map(|c| c.entries()[0].profile().startup.output)
    };
    assert_eq!(read("").unwrap(), Output::Auto);
    assert_eq!(read("output_route = 'auto'").unwrap(), Output::Auto);
    assert_eq!(read("output_route = 'compute'").unwrap(), Output::Compute);
    assert_eq!(read("output_route = 'dmabuf'").unwrap(), Output::Dmabuf);
    assert_eq!(read("output_route = 'graphics'").unwrap(), Output::Graphics);
    assert_eq!(read("output_route = 'vulkan'").unwrap(), Output::Auto);
    let switches = |o: Output, c, d| (o.compute(c), o.direct(d));
    assert_eq!(switches(Output::Auto, None, None), (true, true));
    assert_eq!(switches(Output::Compute, None, None), (true, false));
    assert_eq!(
        switches(Output::Compute, Some(false), Some(true)),
        (false, true)
    );
    assert_eq!(switches(Output::Dmabuf, None, None), (false, true));
    assert_eq!(switches(Output::Graphics, None, None), (false, false));
    assert_eq!(
        switches(Output::Graphics, Some(true), Some(true)),
        (true, true)
    );
    assert_eq!(
        switches(Output::Auto, Some(false), Some(false)),
        (false, false)
    );
}

#[test]
fn retired_preset_does_not_change_saved_or_environment_settings() {
    let plain = "version = 2\n[[profile]]\nflow_scale = 0.95\nperformance_mode = false\n";
    let saved = Config::parse(&format!("{plain}ultra_performance = true\n")).unwrap();
    assert_eq!(
        saved.entries()[0].profile(),
        Config::parse(plain).unwrap().entries()[0].profile()
    );
    let old =
        Config::environment(env(&[("FGVK_ENV", "1"), ("FGVK_ULTRA_PERFORMANCE", "1")])).unwrap();
    let normal = Config::environment(env(&[("FGVK_ENV", "1")])).unwrap();
    assert_eq!(
        old.unwrap().entries()[0].profile(),
        normal.unwrap().entries()[0].profile()
    );
}

#[test]
fn retired_batch_hold_has_no_effect_on_the_profile() {
    let plain = "version = 2\n[[profile]]\nname = 'game'\nbase_fps_cap = 60\n";
    let with_key = format!("{plain}batch_hold = true\n");
    let expected = Config::parse(plain).unwrap();
    let actual = Config::parse(&with_key).unwrap();
    assert_eq!(
        actual.entries()[0].profile(),
        expected.entries()[0].profile()
    );
}

#[test]
fn profile_validation_handles_versions_bounds_and_legacy_keys() {
    for version in ["1", "3", "2.0", "'2'"] {
        assert!(Config::parse(&format!("version = {version}")).is_err());
    }
    for field in [
        "multiplier=1",
        "multiplier=6",
        "multiplier=-1",
        "base_fps_cap=1001",
        "base_fps_cap=-1",
        "flow_scale=nan",
        "flow_scale=0.249",
        "flow_scale=1.001",
        "pacing='auto'",
    ] {
        assert!(
            Config::parse(&format!("version=2\n[[profile]]\n{field}")).is_err(),
            "{field}"
        );
    }
    let cfg = Config::parse("version=2\nprofile=[{ flow_scale=1, retired_key=1 }]").unwrap();
    assert_eq!(cfg.entries()[0].name, "unnamed");
    assert_eq!(cfg.entries()[0].profile().resources.scale, 1.);
}

#[test]
fn selection_priority_and_launcher_exclusion() {
    let cfg = Config::parse(FIXTURE).unwrap();
    let mut id = Identity {
        executable: "/bin/wine64".into(),
        wine: Some("/games/app.exe".into()),
        process: "worker".into(),
        requested: Some("other".into()),
        fallback: Some("game".into()),
        use_default: true,
    };
    let check = |id: &Identity, how, name: &str| {
        let found = cfg.select(id).unwrap();
        assert_eq!(found.how, how);
        assert_eq!(found.entry.name, name);
    };
    check(&id, Match::Override, "other");
    id.requested = Some("missing".into());
    check(&id, Match::Executable, "native");
    id.executable = "/usr/bin/proton".into();
    check(&id, Match::Wine, "game");
    id.wine = None;
    check(&id, Match::Process, "thread");
    id.process = "Worker".into();
    check(&id, Match::Fallback, "game");
    id.fallback = None;
    check(&id, Match::Fallback, "default");
    id.use_default = false;
    assert!(cfg.select(&id).is_none());
    id.wine = Some("Launcher.exe".into());
    check(&id, Match::Wine, "other");
    id.requested = Some("game".into());
    id.wine = Some(r"C:\test\ReDLauncher.ExE".into());
    assert!(cfg.select(&id).is_none());
    id.executable = "/tmp/REDlauncher.exe".into();
    id.wine = Some("child.exe".into());
    check(&id, Match::Override, "game");
}

#[test]
fn environment_profile_is_static_and_skips_launchers() {
    let mut w = Watch::open(env(&[
        ("FGVK_ENV", ""),
        ("FGVK_CONFIG", "/no-file"),
        ("FGVK_NO_FP16", "0"),
        ("FGVK_DLL_PATH", "/synthetic/legacy.dll"),
        ("FGVK_MULTIPLIER", "4"),
        ("FGVK_BASE_FPS_CAP", "50"),
        ("FGVK_PERFORMANCE_MODE", "1"),
        ("FGVK_COMPATIBILITY", "1"),
        ("FGVK_COPY_QUEUE", "transfer"),
    ]))
    .unwrap();
    assert!(!w.poll(10, true).unwrap());
    let profile = w
        .snapshot()
        .select(&Identity::default())
        .unwrap()
        .entry
        .profile();
    assert_eq!(profile.resources.multiplier, Multiplier::Four);
    assert_eq!(profile.effective_cap(), 50);
    assert!(profile.resources.lighter && profile.startup.allow_fp16);
    assert!(profile.startup.compatibility);
    assert_eq!(profile.startup.copy_queue, CopyMode::Transfer);
    assert!(!profile.resources.optical_flow);
    assert!(w
        .snapshot()
        .select(&Identity {
            executable: "upc.exe".into(),
            ..Identity::default()
        })
        .is_none());
    for raw in ["3bad", "6", "0"] {
        assert!(Config::environment(env(&[("FGVK_ENV", "1"), ("FGVK_MULTIPLIER", raw)])).is_err());
    }
}

#[test]
fn process_files_and_explicit_overrides_stay_separate() {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("identity");
    fs::create_dir_all(&dir).unwrap();
    let link = dir.join("exe");
    if !link.is_symlink() {
        std::os::unix::fs::symlink("/bin/proton", &link).unwrap();
    }
    fs::write(
        dir.join("maps"),
        "a /usr/bin/wine\nb /games/a b/App.EXE\nc /games/second.exe\n",
    )
    .unwrap();
    fs::write(dir.join("comm"), "render\n").unwrap();
    let id = Identity::read(&dir);
    assert_eq!(id.executable, "/bin/proton");
    assert_eq!(id.wine.as_deref(), Some("/games/a b/App.EXE"));
    assert_eq!(id.process, "render");
    assert_eq!(id.requested, None);
    let scoped = id.with_overrides(env(&[
        ("FGVK_PROFILE", "game"),
        ("FGVK_USE_DEFAULT_PROFILE", "1"),
    ]));
    assert_eq!(scoped.requested.as_deref(), Some("game"));
    assert!(scoped.use_default);
}

#[test]
fn path_precedence() {
    for (keys, expected) in [
        (
            &[("FGVK_CONFIG", "/a"), ("XDG_CONFIG_HOME", "/b")][..],
            "/a",
        ),
        (
            &[("XDG_CONFIG_HOME", "/a"), ("HOME", "/b")],
            "/a/framegen-vulkan/conf.toml",
        ),
        (&[("HOME", "/b")], "/b/.config/framegen-vulkan/conf.toml"),
        (&[], "/etc/framegen-vulkan/conf.toml"),
    ] {
        assert_eq!(config_path(env(keys)), PathBuf::from(expected));
    }
}

#[test]
fn failed_reload_preserves_snapshot_and_same_stamp_is_retryable() {
    let path = Path::new(env!("CARGO_TARGET_TMPDIR")).join("watched.toml");
    let write = |text: &str, stamp: u64| {
        fs::write(&path, text).unwrap();
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(stamp))
            .unwrap();
    };
    write(FIXTURE, 10);
    let mut w = Watch::open(env(&[("FGVK_CONFIG", path.to_str().unwrap())])).unwrap();
    let initial = w.snapshot().entries()[1].clone();
    let start = initial.profile();
    let mut rt = Runtime::new(start, 2, ());
    assert!(!w.poll(0, false).unwrap());
    write("version=2\n[[profile]", 20);
    assert!(!w.poll(249_999_999, false).unwrap());
    assert!(w.poll(250_000_000, false).is_err());
    assert_eq!(w.snapshot().entries()[1].profile(), start);
    write(
        &FIXTURE
            .replace("multiplier = 3", "multiplier = 4")
            .replace("base_fps_cap = 60", "base_fps_cap = 80"),
        20,
    );
    assert!(!w.poll(299_999_999, true).unwrap());
    assert!(w.poll(300_000_000, true).unwrap());
    let profile = w.snapshot().entries()[1]
        .profile()
        .project(start.startup, Some(start));
    let edit = rt.edit(300_000_000, profile.runtime, 1);
    assert_eq!(edit.update.replacement, Replacement::Private);
    assert_eq!(rt.applied().effective_cap(), 80);
    assert_eq!(rt.applied().resources.multiplier, Multiplier::Three);
    write(FIXTURE, 30);
    assert!(w.poll(301_000_000, true).unwrap());
    let cancel = rt.edit(301_000_000, w.snapshot().entries()[1].profile(), 2);
    assert_eq!(cancel.update.replacement, Replacement::None);
    assert_eq!(rt.applied(), start);
}

#[test]
fn a_saved_spacing_switch_cannot_override_target_pacing() {
    let profile = "version=2\n[[profile]]\nname='A'\ntarget_output_fps=170\nbase_fps_cap=82\n";
    let plain = Config::parse(profile).unwrap();
    let expected = plain.entries()[0].profile();
    assert_eq!(expected.resources.target, 170);
    assert_eq!(expected.base_fps_cap, 82);
    assert_eq!(expected.effective_cap(), 0);
    for value in ["true", "false", "'wrong'"] {
        let saved = Config::parse(&format!("{profile}steady_real_frames={value}\n")).unwrap();
        assert_eq!(saved.entries()[0].profile(), expected);
    }
}

#[test]
fn a_target_rate_is_optional_and_bounded() {
    let read = |line: &str| {
        let config = Config::parse(&format!("version=2\n[[profile]]\nname='a'\n{line}\n"))?;
        Ok::<_, fgvk_config::Error>(config.entries()[0].profile().resources)
    };
    assert_eq!(read("").unwrap().target, 0);
    assert_eq!(read("").unwrap().capacity(), 1);
    // Retired keys of the old adaptive mode still select nothing.
    let old = read("adaptive = true\ntarget_fps = 144").unwrap();
    assert_eq!((old.target, old.capacity()), (0, 1));
    // A target needs no multiplier and ignores one.
    for line in ["", "multiplier = 2", "multiplier = 5"] {
        let new = read(&format!("target_output_fps = 144\n{line}")).unwrap();
        assert_eq!((new.target, new.capacity()), (144, 4));
    }
    for bad in ["29", "1001", "-1", "'144'", "144.5"] {
        assert!(
            read(&format!("target_output_fps = {bad}")).is_err(),
            "{bad}"
        );
    }
}

/// The layer and the settings window embed this list without checking it.
#[test]
fn the_launcher_exclusions_are_exact_and_unique() {
    let text = include_str!("../launcher_exclusions.json");
    let entries: Vec<serde_json::Map<String, serde_json::Value>> =
        serde_json::from_str(text).unwrap();
    assert!(!entries.is_empty());
    let mut seen = std::collections::BTreeSet::new();
    for entry in &entries {
        let keys: Vec<_> = entry.keys().map(String::as_str).collect();
        assert_eq!(keys, ["executables", "launcher", "reason"]);
        for key in ["launcher", "reason"] {
            assert!(!entry[key].as_str().unwrap().trim().is_empty(), "{key}");
        }
        let launcher = entry["launcher"].as_str().unwrap().to_ascii_lowercase();
        assert!(seen.insert(launcher.clone()), "{launcher} twice");
        let names = entry["executables"].as_array().unwrap();
        assert!(!names.is_empty(), "{launcher}");
        for name in names {
            let name = name.as_str().unwrap().to_ascii_lowercase();
            let stem = name.strip_suffix(".exe").expect("a name that ends in .exe");
            assert!(
                !stem.is_empty()
                    && !stem.starts_with(['.', '-'])
                    && stem
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || b"_.-".contains(&c)),
                "{name} is not a plain file name"
            );
            assert!(seen.insert(name.clone()), "{name} twice");
        }
    }
}

#[test]
fn a_whole_file_name_wins_over_the_end_of_another() {
    let config = Config::parse(
        "version = 2\n[[profile]]\nname = 'short'\nactive_in = ['Game.exe']\n\
         [[profile]]\nname = 'long'\nactive_in = ['XComGame.exe']\n",
    )
    .unwrap();
    let selected = |wine: &str| {
        let id = Identity {
            wine: Some(wine.into()),
            ..Identity::default()
        };
        config.select(&id).map(|s| s.entry.name.clone())
    };
    for (path, name) in [
        ("/games/XComGame.exe", "long"),
        ("Z:\\games\\XComGame.exe", "long"),
        ("/games/Game.exe", "short"),
        ("Game.exe", "short"),
        // The end of a name still counts where nothing fits better.
        ("/games/OtherGame.exe", "short"),
    ] {
        assert_eq!(selected(path).as_deref(), Some(name), "{path}");
    }
    assert_eq!(selected("/games/Tool.exe"), None);
}
