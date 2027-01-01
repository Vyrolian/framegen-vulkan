// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
use fgvk_policy::{profile::*, Plan};

/// What the C++ renderer answered, recorded before its removal at 817e76db.
/// Its outputs shared the images of the lower swapchain. These are the cases
/// where they all fit: the start, the change, and then the values in the order
/// of `actual` below.
const RECORDED: &str = include_str!("golden/profile.txt");
const MS: u64 = 1_000_000;
const BASE: Profile<'static> = Profile {
    startup: Startup {
        provisioned: true,
        image_compatibility: false,
        output: Output::Auto,
        compatibility: false,
        buffer_copy: None,
        isolate_output: true,
        isolated_overlap: true,
        prefer_mailbox: false,
        anti_lag_target: true,
        tuning: fgvk_policy::tuning::Tuning::DEFAULT,
        copy_queue: CopyMode::Auto,
        allow_fp16: false,
    },
    device: Device { gpu: None },
    resources: Resources {
        optical_flow: true,
        dll: 0,
        multiplier: Multiplier::Two,
        scale: 1.0,
        lighter: false,
        target: 0,
    },
    enabled: true,
    base_fps_cap: 60,
};
/// Generated images of BASE.
const CAPACITY: usize = 1;
const GROW: Profile<'static> = Profile {
    resources: Resources {
        multiplier: Multiplier::Five,
        ..BASE.resources
    },
    ..BASE
};

#[test]
fn projected_updates_match_the_recorded_answers() {
    assert_eq!(RECORDED.lines().count(), 4096);
    for row in RECORDED.lines() {
        let fields: Vec<u32> = row.split_whitespace().map(|v| v.parse().unwrap()).collect();
        let base = fields[0];
        let bits = fields[1];
        let mut current = BASE;
        current.enabled = base & 1 != 0;
        current.resources.lighter = base & 2 != 0;
        let mut next = current;
        next.device.gpu = (bits & 1 != 0).then_some("secondary");
        next.startup.provisioned = bits & 2 == 0;
        next.startup.image_compatibility = bits & 4 != 0;
        next.resources.scale = [1.0, 0.875, 0.5, 0.625][((bits >> 3) & 3) as usize];
        next.resources.lighter = bits & 32 != 0;
        next.enabled ^= bits & 64 != 0;
        if bits & 128 != 0 {
            next.base_fps_cap = 90;
        }
        next.resources.multiplier = [
            Multiplier::Two,
            Multiplier::Three,
            Multiplier::Four,
            Multiplier::Five,
        ][(bits >> 8) as usize];
        let projection = next.project(current.startup, Some(current));
        let pending = projection.pending;
        let d = current.update(projection.runtime, CAPACITY);
        let p = d.applied;
        let actual = [
            pending.gpu as u32,
            pending.provisioning as u32,
            pending.image_compatibility as u32,
            (p.device.gpu == current.device.gpu) as u32,
            p.startup.provisioned as u32,
            p.startup.image_compatibility as u32,
            (p.resources.scale * 8.0) as u32,
            p.resources.lighter as u32,
            p.enabled as u32,
            p.base_fps_cap,
            p.resources.multiplier as u32,
            p.effective_cap(),
            p.demand() as u32,
            p.reserved() as u32,
            d.enable_changed as u32,
            d.multiplier_changed as u32,
            d.cap_changed as u32,
            (d.replacement == Replacement::Private) as u32,
        ];
        assert_eq!(actual, fields[2..], "{row}");
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Lease(u32);

#[test]
fn pending_restart_does_not_block_live_changes_or_replace_the_startup_choice() {
    let mut next = GROW;
    next.startup.allow_fp16 = true;
    next.startup.compatibility = true;
    next.startup.copy_queue = CopyMode::Compute;
    next.device.gpu = Some("secondary");
    next.base_fps_cap = 90;
    let projected = next.project(BASE.startup, Some(BASE));
    assert!(projected.pending.gpu && projected.pending.fp16);
    let mut rt = Runtime::new(BASE, CAPACITY, Lease(1));
    let edit = rt.edit(0, projected.runtime, 2);
    assert_eq!(edit.update.replacement, Replacement::Private);
    assert_eq!(rt.applied().base_fps_cap, 90);
    assert_eq!(rt.applied().startup, BASE.startup);
    assert_eq!(rt.applied().device, BASE.device);
}

const LOSSLESS: Profile<'static> = Profile {
    resources: Resources {
        optical_flow: false,
        scale: 0.5,
        ..BASE.resources
    },
    ..BASE
};

#[test]
fn the_model_changes_live_together_with_its_quality() {
    let mut rt = Runtime::new(BASE, CAPACITY, Lease(1));
    let edit = rt.edit(0, LOSSLESS, 1);
    assert_eq!(edit.update.replacement, Replacement::Private);
    // The old model keeps running with its own settings.
    assert_eq!(rt.applied().resources, BASE.resources);
    let build = |r| {
        assert_eq!(r, LOSSLESS.resources);
        Ok::<_, ()>(Lease(2))
    };
    assert_eq!(
        rt.poll(500 * MS, build, |_| Drain::BackendBusy),
        Handoff::NativeWhileDraining
    );
    assert_eq!(rt.applied().resources, BASE.resources);
    assert_eq!(
        rt.poll(501 * MS, build, |_| Drain::Idle),
        Handoff::Committed {
            revision: 1,
            retired: Lease(1)
        }
    );
    assert_eq!(rt.applied().resources, LOSSLESS.resources);
    let back = rt.edit(600 * MS, BASE, 2);
    assert_eq!(back.update.replacement, Replacement::Private);
    // Changing one's mind before the new model runs costs nothing.
    let again = rt.edit(700 * MS, LOSSLESS, 3);
    assert_eq!(again.update.replacement, Replacement::None);
}

#[test]
fn a_model_that_cannot_be_built_leaves_the_running_one() {
    let mut rt = Runtime::new(BASE, CAPACITY, Lease(1));
    let _ = rt.edit(0, LOSSLESS, 1);
    assert_eq!(
        rt.poll(500 * MS, |_| Err("DLL"), |_| panic!()),
        Handoff::Retry("DLL")
    );
    assert_eq!((rt.active(), rt.applied()), (&Lease(1), BASE));
    assert_eq!(rt.edit(600 * MS, BASE, 2).superseded, None);
    assert_eq!(
        rt.poll(9000 * MS, |_| Err("DLL"), |_| panic!()),
        Handoff::Running
    );
}

#[test]
fn another_dll_matters_only_to_the_model_that_uses_it() {
    let other = |mut profile: Profile<'static>| {
        profile.resources.dll += 1;
        profile
    };
    let update = BASE.update(other(BASE), CAPACITY);
    assert_eq!(update.replacement, Replacement::None);
    let update = LOSSLESS.update(other(LOSSLESS), CAPACITY);
    assert_eq!(update.replacement, Replacement::Private);
    assert_eq!(update.applied.resources, LOSSLESS.resources);
}

#[test]
fn replacement_keeps_new_live_edits_and_requires_both_completion_proofs() {
    let mut rt = Runtime::new(BASE, CAPACITY, Lease(1));
    assert!(rt.edit(0, GROW, 2).superseded.is_none());
    let newer = Profile {
        base_fps_cap: 85,
        ..GROW
    };
    let _ = rt.edit(450 * MS, newer, 3);
    let never = |_| -> Result<Lease, ()> { panic!("unexpected preparation") };
    assert_eq!(rt.poll(500 * MS - 1, never, |_| panic!()), Handoff::Running);
    assert_eq!(
        rt.poll(
            500 * MS,
            |res| {
                assert_eq!(res, GROW.resources);
                Ok::<_, ()>(Lease(2))
            },
            |_| Drain::BackendBusy
        ),
        Handoff::NativeWhileDraining
    );
    let newest = Profile {
        base_fps_cap: 90,
        ..newer
    };
    assert!(rt.edit(501 * MS, newest, 4).superseded.is_none());
    assert_eq!(
        rt.poll(502 * MS, never, |_| Drain::SlotsBusy),
        Handoff::NativeWhileDraining
    );
    assert_eq!(rt.active(), &Lease(1));
    assert_eq!(rt.applied().resources, BASE.resources);
    assert_eq!(
        rt.poll(503 * MS, never, |_| Drain::Idle),
        Handoff::Committed {
            revision: 4,
            retired: Lease(1)
        }
    );
    assert_eq!(rt.active(), &Lease(2));
    assert_eq!(rt.applied(), newest);
    let plan = rt.plan();
    assert_eq!(plan.samples().len(), 4);
    for _ in 0..3 {
        assert_eq!(rt.admission.streaming_plan(0, plan), Some(Plan::default()));
        rt.admission.history_submitted();
    }
    assert_eq!(rt.admission.streaming_plan(1, plan), Some(plan));
}

#[test]
fn retry_and_reversion_return_only_prepared_candidates() {
    let mut rt = Runtime::new(BASE, CAPACITY, Lease(1));
    let _ = rt.edit(0, GROW, 2);
    assert_eq!(
        rt.poll(500 * MS, |_| Err("allocation"), |_| panic!()),
        Handoff::Retry("allocation")
    );
    let _ = rt.edit(501 * MS, GROW, 3);
    let build = |_| Ok::<_, ()>(Lease(2));
    assert_eq!(
        rt.poll(5500 * MS - 1, build, |_| panic!()),
        Handoff::Running
    );
    assert_eq!(
        rt.poll(5500 * MS, build, |_| Drain::SlotsBusy),
        Handoff::NativeWhileDraining
    );
    assert_eq!(rt.edit(5501 * MS, BASE, 4).superseded, Some(Lease(2)));
    assert_eq!(rt.poll(6000 * MS, build, |_| panic!()), Handoff::Running);
    assert_eq!(rt.active(), &Lease(1));
}

#[test]
fn live_changes_clear_recovery_and_disabling_stops_it() {
    let mut rt = Runtime::new(BASE, CAPACITY, Lease(1));
    rt.admission.transport_failed(0);
    let _ = rt.edit(
        1,
        Profile {
            base_fps_cap: 70,
            ..BASE
        },
        1,
    );
    // Only the warm-up of the new swapchain is left.
    let plan = rt.plan();
    for _ in 0..3 {
        assert_eq!(rt.admission.streaming_plan(2, plan), Some(Plan::default()));
        rt.admission.history_submitted();
    }
    assert_eq!(rt.admission.streaming_plan(2, plan), Some(plan));
    rt.admission.transport_failed(3);
    let _ = rt.edit(
        4,
        Profile {
            enabled: false,
            ..BASE
        },
        2,
    );
    assert_eq!(rt.plan().samples(), &[]);
    let _ = rt.edit(5, BASE, 3);
    assert_eq!(rt.admission.streaming_plan(6, plan), Some(Plan::default()));
}

#[test]
fn a_new_shape_replaces_the_candidate_and_restarts_the_quiet_time() {
    let mut rt = Runtime::new(BASE, CAPACITY, Lease(1));
    let lighter = Profile {
        resources: Resources {
            lighter: true,
            ..BASE.resources
        },
        ..BASE
    };
    let _ = rt.edit(0, lighter, 1);
    let _ = rt.poll(500 * MS, |_| Ok::<_, ()>(Lease(2)), |_| Drain::BackendBusy);
    let edit = rt.edit(600 * MS, GROW, 2);
    assert_eq!(edit.superseded, Some(Lease(2)));
    assert_eq!(edit.update.replacement, Replacement::Private);
    let build = |_| Ok::<_, ()>(Lease(3));
    assert_eq!(
        rt.poll(1100 * MS - 1, build, |_| Drain::Idle),
        Handoff::Running
    );
    assert_eq!(
        rt.poll(1100 * MS, build, |_| Drain::Idle),
        Handoff::Committed {
            revision: 2,
            retired: Lease(1)
        }
    );
    assert_eq!(rt.applied(), GROW);
}

#[test]
fn transient_reload_strings_can_expire_before_commit() {
    let mut rt: Runtime<'static, _> = Runtime::new(BASE, CAPACITY, Lease(1));
    {
        let temporary = String::from("other gpu");
        let mut requested = GROW;
        requested.device.gpu = Some(&temporary);
        let projected = requested.project(BASE.startup, Some(BASE));
        assert!(projected.pending.gpu);
        let _ = rt.edit(0, projected.runtime, 2);
    }
    let outcome = rt.poll(500 * MS, |_| Ok::<_, ()>(Lease(2)), |_| Drain::Idle);
    assert_eq!(
        outcome,
        Handoff::Committed {
            revision: 2,
            retired: Lease(1)
        }
    );
    assert_eq!(rt.applied(), GROW);
}

#[test]
fn editing_the_saved_fixed_cap_does_not_restart_target_pacing() {
    let mut before = GROW;
    before.resources.target = 170;
    let after = Profile {
        base_fps_cap: 82,
        ..before
    };
    let edit = before.update(after, before.demand());
    assert_eq!(edit.applied, after);
    assert_eq!(edit.replacement, Replacement::None);
    assert_eq!(edit.applied.effective_cap(), 0);
    assert!(!edit.cap_changed && !edit.multiplier_changed);
}

#[test]
fn pending_or_failed_exit_from_target_preserves_active_capacity() {
    let mut target = GROW;
    target.resources.target = 150;
    let mut rt = Runtime::new(target, 4, Lease(0));
    let edit = rt.edit(0, BASE, 1);
    assert_eq!(edit.update.replacement, Replacement::Private);
    assert_eq!(rt.applied().resources, target.resources);
    let outcome = rt.poll(500 * MS, |_| Err(()), |_| Drain::Idle);
    assert!(matches!(outcome, Handoff::Retry(())));
    assert_eq!(rt.applied().resources, target.resources);
    assert_eq!(rt.applied().demand(), 4);
}

#[test]
fn fixed_limit_follows_the_applied_mode_through_both_live_handoffs() {
    let mut rt = Runtime::new(BASE, CAPACITY, Lease(0));
    let mut target = GROW;
    target.resources.target = 160;
    for (revision, next, old_cap, new_cap) in [(1, target, 60, 0), (2, BASE, 0, 60)] {
        let now = revision * 1000 * MS;
        let edit = rt.edit(now, next, revision);
        assert_eq!(edit.update.replacement, Replacement::Private);
        assert_eq!(rt.applied().effective_cap(), old_cap);
        let outcome = rt.poll(now + 500 * MS, |_| Ok::<_, ()>(Lease(1)), |_| Drain::Idle);
        assert!(matches!(outcome, Handoff::Committed { .. }));
        assert_eq!(rt.applied().effective_cap(), new_cap);
        assert_eq!(rt.applied().base_fps_cap, 60);
    }
}

#[test]
fn a_target_rate_grows_the_images_and_keeps_the_fixed_plan() {
    let mut target = BASE;
    target.resources.target = 144;
    assert_eq!(target.demand(), BASE.demand() + 1);
    // Presents that cannot be resampled still show evenly placed outputs.
    assert_eq!(target.plan(4), BASE.plan(4));

    let update = BASE.update(target, BASE.reserved());
    assert_eq!(update.replacement, Replacement::Private);
    assert_eq!(update.applied.resources, BASE.resources);
    let mut faster = target;
    faster.resources.target = 165;
    let update = target.update(faster, target.reserved());
    assert_eq!(update.replacement, Replacement::None);
    assert!(update.multiplier_changed);
    assert_eq!(update.applied.resources.target, 165);
}
