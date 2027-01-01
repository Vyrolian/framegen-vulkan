// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! Proofs with Kani, run by `scripts/dev.sh check-rust-proofs`.
use super::*;
use crate::{
    plan::MAX,
    profile::{CopyMode, Device, Multiplier, Output, Startup},
};

fn any_multiplier() -> Multiplier {
    match kani::any::<u8>() % 4 {
        0 => Multiplier::Two,
        1 => Multiplier::Three,
        2 => Multiplier::Four,
        _ => Multiplier::Five,
    }
}

/// What the configuration can ask for. A target rate always comes with the
/// largest multiplier.
fn any_resources() -> Resources {
    let target = kani::any();
    Resources {
        optical_flow: kani::any(),
        dll: kani::any(),
        multiplier: if target > 0 {
            Multiplier::Five
        } else {
            any_multiplier()
        },
        scale: if kani::any() { 1.0 } else { 0.5 },
        lighter: kani::any(),
        target,
    }
}

fn any_profile(provisioned: bool, resources: Resources) -> Profile<'static> {
    Profile {
        startup: Startup {
            provisioned,
            image_compatibility: false,
            allow_fp16: false,
            compatibility: false,
            buffer_copy: None,
            isolate_output: true,
            isolated_overlap: true,
            prefer_mailbox: false,
            anti_lag_target: true,
            tuning: crate::tuning::Tuning::DEFAULT,
            copy_queue: match kani::any::<u8>() % 5 {
                0 => CopyMode::Auto,
                1 => CopyMode::Compute,
                2 => CopyMode::Transfer,
                3 => CopyMode::Graphics,
                _ => CopyMode::Encode,
            },
            output: Output::Auto,
        },
        device: Device { gpu: None },
        resources,
        enabled: kani::any(),
        base_fps_cap: kani::any(),
    }
}

/// The generator that runs has the images for whatever the profile asks.
fn fits(r: &Runtime<'_, u8>) -> bool {
    let target = r.applied.resources.target > 0;
    r.capacity <= MAX && (!target || !r.applied.startup.provisioned || r.capacity == MAX)
}

fn any_runtime() -> Runtime<'static, u8> {
    let provisioned = kani::any();
    let mut resources = any_resources();
    // It may already have the multiplier of a replacement that is on its way.
    resources.multiplier = any_multiplier();
    let runtime = Runtime {
        applied: any_profile(provisioned, resources),
        capacity: kani::any(),
        active: kani::any(),
        candidate: kani::any::<bool>().then(|| {
            let resources = any_resources();
            Candidate {
                key: any_profile(provisioned, resources).key(),
                resources,
                revision: kani::any(),
                stage: if kani::any() {
                    Stage::Waiting(kani::any())
                } else {
                    Stage::Draining(kani::any())
                },
            }
        }),
        pacing: Pacer::default(),
        admission: Ordered::default(),
    };
    kani::assume(fits(&runtime));
    runtime
}

fn enough(r: &Runtime<'_, u8>) {
    assert!(fits(r));
    assert!(r.plan().samples().len() <= r.capacity);
    // The grid of a target rate plans with this number.
    assert!(r.applied.resources.target == 0 || r.applied.demand() <= r.capacity);
}

/// An edit takes effect at once or waits in the candidate. None is lost, and
/// none asks the running generator for more images than it has.
/// Comparing startup settings includes a byte comparison of the tuning array.
#[kani::proof]
#[kani::unwind(65)]
#[kani::solver(kissat)]
fn an_edit_is_applied_or_waits() {
    let mut runtime = any_runtime();
    let startup = runtime.applied.startup;
    let next = any_profile(runtime.applied.startup.provisioned, any_resources());
    let (old, active) = (runtime.applied.resources, runtime.active);
    let edit = runtime.edit(kani::any(), next, 7);
    let applied = edit.update.applied;
    assert!(runtime.applied == applied && runtime.active == active);
    // Queue reservation belongs to device creation, including when the same
    // edit changes the cap or prepares a new generator.
    assert!(applied.startup == startup);
    assert!(applied.enabled == next.enabled && applied.base_fps_cap == next.base_fps_cap);
    assert!(applied.resources.model() == old.model());
    if (old.target == 0) != (next.resources.target == 0) {
        assert!(applied.resources.target == old.target);
        assert!(applied.resources.multiplier == old.multiplier);
    }
    // More than the generator has only stays from a time without generation.
    let more = applied.demand() > runtime.capacity;
    assert!(!more || applied.resources.multiplier == old.multiplier);
    match &runtime.candidate {
        Some(waits) => {
            assert!(edit.update.replacement == Replacement::Private);
            assert!(waits.resources == next.resources && waits.revision == 7);
            assert!(waits.key.capacity == next.reserved());
        }
        None => {
            assert!(edit.update.replacement == Replacement::None);
            assert!(applied.key() == next.key());
            assert!(applied.resources.multiplier == next.resources.multiplier);
            assert!(applied.resources.target == next.resources.target);
        }
    }
    enough(&runtime);
}

/// A replacement arrives whole, and only once the old generator is idle.
#[kani::proof]
#[kani::unwind(65)]
#[kani::solver(kissat)]
fn a_replacement_arrives_whole() {
    let mut runtime = any_runtime();
    let (old, applied) = (runtime.active, runtime.applied);
    let waits = runtime
        .candidate
        .as_ref()
        .map(|c| (c.resources, c.revision));
    let idle: bool = kani::any();
    let prepared: Result<u8, ()> = if kani::any() {
        Ok(kani::any())
    } else {
        Err(())
    };
    let handoff = runtime.poll(
        kani::any(),
        |resources| {
            assert!(waits.is_some_and(|w| w.0 == resources));
            prepared
        },
        |_| if idle { Drain::Idle } else { Drain::SlotsBusy },
    );
    assert!(runtime.applied.startup == applied.startup);
    if let Handoff::Committed { revision, retired } = handoff {
        assert!(idle && retired == old && runtime.candidate.is_none());
        assert!(waits == Some((runtime.applied.resources, revision)));
        assert!(runtime.capacity == runtime.applied.reserved());
    } else {
        assert!(runtime.active == old && runtime.applied == applied);
        assert!(runtime.candidate.is_some() == waits.is_some());
    }
    enough(&runtime);
}
