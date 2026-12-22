// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
mod common;
use fgvk_policy::{profile::*, Decision, Pool};

const MS: u64 = 1_000_000;
const BASE: Profile<'static> = Profile {
    startup: Startup {
        provisioned: true,
        image_compatibility: false,
        output: Output::Auto,
        backend: Backend {
            dll: None,
            allow_fp16: false,
            optical_flow: true,
        },
    },
    device: Device { gpu: None },
    resources: Resources {
        multiplier: Multiplier::Two,
        scale: 1.0,
        lighter: false,
        target: 0,
    },
    enabled: true,
    base_fps_cap: 60,
    real_present_lead: false,
};
const ROOM: Context = Context {
    capacity: 1,
    pool: Pool {
        minimum: 2,
        returned: 6,
    },
    support: Support::Ready,
    retirement_enabled: true,
};
const SMALL: Context = Context {
    pool: Pool {
        minimum: 2,
        returned: 3,
    },
    ..ROOM
};
const GROW: Profile<'static> = Profile {
    resources: Resources {
        multiplier: Multiplier::Five,
        ..BASE.resources
    },
    ..BASE
};

#[test]
fn projected_updates_match_cpp() {
    let output = common::reference("profile").output().unwrap();
    assert!(output.status.success());
    let data = String::from_utf8(output.stdout).unwrap();
    assert_eq!(data.lines().count(), 16384);
    for row in data.lines() {
        let fields: Vec<u32> = row.split_whitespace().map(|v| v.parse().unwrap()).collect();
        let base = fields[0];
        let bits = fields[1];
        let scenario = fields[2];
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
        let context = match scenario {
            0 => Context {
                support: Support::Missing,
                ..SMALL
            },
            1 => Context {
                support: Support::Retained,
                ..SMALL
            },
            2 => SMALL,
            _ => ROOM,
        };
        let d = current.update(projection.runtime, context);
        let p = d.applied;
        let action = match d.action {
            Action::Unchanged => 0,
            Action::Live => 1,
            Action::Recreate => 2,
            Action::Restart => 3,
        };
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
            action,
            d.enable_changed as u32,
            d.multiplier_changed as u32,
            d.cap_changed as u32,
            d.shape_changed as u32,
            d.growth as u32,
            (d.replacement == Replacement::Private) as u32,
            d.deferred as u32,
            d.restart as u32,
            (d.replacement == Replacement::Guarded) as u32,
        ];
        assert_eq!(actual, &fields[3..], "{row}");
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Lease(u32);

#[test]
fn pending_restart_does_not_block_a_live_cap_or_replace_backend_identity() {
    let mut next = GROW;
    next.startup.backend.allow_fp16 = true;
    next.startup.backend.dll = Some("other");
    next.device.gpu = Some("secondary");
    next.base_fps_cap = 90;
    let projected = next.project(BASE.startup, Some(BASE));
    assert!(projected.pending.gpu && projected.pending.backend);
    let mut rt = Runtime::new(BASE, ROOM, true, Lease(1));
    let edit = rt.edit(0, projected.runtime, 2);
    assert_eq!(edit.update.replacement, Replacement::Private);
    assert_eq!(rt.applied().base_fps_cap, 90);
    assert_eq!(rt.applied().startup.backend, BASE.startup.backend);
    assert_eq!(rt.applied().device, BASE.device);
    assert_eq!(next.for_existing_backend(BASE.device).device, BASE.device);
}

#[test]
fn replacement_keeps_new_live_edits_and_requires_both_completion_proofs() {
    let mut rt = Runtime::new(BASE, ROOM, true, Lease(1));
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
        real_present_lead: true,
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
        assert!(matches!(
            rt.admission.begin(0, plan, ROOM.pool, None),
            Decision::History
        ));
        rt.admission.history_submitted();
    }
    assert!(matches!(
        rt.admission.begin(1, plan, ROOM.pool, None),
        Decision::Deliver(_)
    ));
}

#[test]
fn retry_and_reversion_return_only_prepared_candidates() {
    let mut rt = Runtime::new(BASE, ROOM, true, Lease(1));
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
fn oversize_edit_cancels_candidate_and_waits_for_protected_present() {
    let mut rt = Runtime::new(BASE, SMALL, true, Lease(1));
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
    assert_eq!(edit.update.replacement, Replacement::Guarded);
    let _ = rt.edit(950 * MS, GROW, 3);
    assert_eq!(rt.presented(1100 * MS - 1, Present::ProtectedSuccess), None);
    assert_eq!(rt.presented(1100 * MS, Present::Unprotected), None);
    assert_eq!(rt.presented(1100 * MS, Present::Failed), None);
    assert_eq!(
        rt.presented(1100 * MS, Present::ProtectedSuboptimal),
        Some(Recreation::Resources { revision: 2 })
    );
    let _ = rt.edit(1200 * MS, GROW, 4);
    assert_eq!(rt.presented(2000 * MS, Present::ProtectedSuccess), None);
    let _ = rt.edit(
        2100 * MS,
        Profile {
            resources: Resources {
                lighter: true,
                ..GROW.resources
            },
            ..GROW
        },
        5,
    );
    assert_eq!(
        rt.presented(2600 * MS, Present::ProtectedSuccess),
        Some(Recreation::Resources { revision: 5 })
    );
}

#[test]
fn disabled_context_has_one_enable_request_for_its_lifetime() {
    let mut rt = Runtime::new(
        Profile {
            enabled: false,
            ..BASE
        },
        Context {
            support: Support::CreatedOff,
            ..ROOM
        },
        true,
        (),
    );
    let off = rt.applied();
    let edit = rt.edit(0, BASE, 1);
    assert!(!edit.update.applied.enabled);
    assert_eq!(rt.plan().samples(), &[]);
    let _ = rt.edit(100 * MS, off, 2);
    assert_eq!(rt.presented(500 * MS, Present::ProtectedSuccess), None);
    let _ = rt.edit(600 * MS, BASE, 3);
    assert_eq!(rt.presented(1100 * MS, Present::Unprotected), None);
    assert_eq!(
        rt.presented(1100 * MS, Present::ProtectedSuccess),
        Some(Recreation::Enable)
    );
    let _ = rt.edit(1200 * MS, off, 4);
    let _ = rt.edit(1300 * MS, BASE, 5);
    assert_eq!(rt.presented(1800 * MS, Present::ProtectedSuccess), None);
}

#[test]
fn cap_only_change_clears_recovery_without_arming_recreation() {
    let mut rt = Runtime::new(BASE, ROOM, true, Lease(1));
    rt.admission.transport_failed(0);
    let _ = rt.edit(
        1,
        Profile {
            base_fps_cap: 70,
            ..BASE
        },
        1,
    );
    assert!(matches!(
        rt.admission.begin(2, rt.plan(), ROOM.pool, None),
        Decision::History
    ));
    rt.admission.transport_failed(3);
    assert!(!rt.admission.take_recreation());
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
    rt.admission.transport_failed(6);
    assert!(rt.admission.take_recreation());
}

#[test]
fn transient_reload_strings_can_expire_before_commit() {
    let mut rt: Runtime<'static, _> = Runtime::new(BASE, ROOM, true, Lease(1));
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
fn a_target_rate_grows_the_images_and_keeps_the_fixed_plan() {
    let mut target = BASE;
    target.resources.target = 144;
    assert_eq!(target.demand(), BASE.demand() + 1);
    // Presents that cannot be resampled still show evenly placed outputs.
    assert_eq!(target.plan(4), BASE.plan(4));

    let context = Context {
        capacity: BASE.reserved(),
        ..ROOM
    };
    let update = BASE.update(target, context);
    assert_eq!(update.replacement, Replacement::Private);
    assert_eq!(update.applied.resources, BASE.resources);
    let grown = Context {
        capacity: target.reserved(),
        ..ROOM
    };
    let mut faster = target;
    faster.resources.target = 165;
    let update = target.update(faster, grown);
    assert_eq!(update.replacement, Replacement::None);
    assert_eq!(update.action, Action::Live);
    assert_eq!(update.applied.resources.target, 165);
}
