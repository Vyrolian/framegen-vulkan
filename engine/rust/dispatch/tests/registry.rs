// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
use ash::vk::{Handle, SwapchainKHR};
use fgvk_dispatch::registry::{Context, Entry, Registry, Removed};
use std::{
    thread,
    time::{Duration, Instant},
};

fn key(n: u64) -> SwapchainKHR {
    SwapchainKHR::from_raw(n)
}

fn pin<T>(live: &Registry<T>, n: u64) -> Context<T> {
    let Some(Entry::Managed(context)) = live.find(key(n)) else {
        panic!("missing context")
    };
    context
}

#[test]
fn publication_never_replaces_a_live_lease() {
    let live = Registry::default();
    let rejected = live
        .publish(key(0), Some(String::from("invalid")))
        .unwrap_err();
    assert_eq!(rejected.as_deref(), Some("invalid"));
    live.publish(key(1), Some(String::from("first"))).unwrap();
    let rejected = live
        .publish(key(1), Some(String::from("second")))
        .unwrap_err();
    assert_eq!(rejected.as_deref(), Some("second"));
    live.publish(key(2), None).unwrap();
    assert!(matches!(live.remove(key(2)), Some(Removed::Native)));
    let Some(Removed::Managed {
        context,
        poisoned: false,
    }) = live.remove(key(1))
    else {
        panic!()
    };
    assert_eq!(context, "first");
    assert!(live.remove(key(1)).is_none());
}

#[test]
fn unpublish_before_join_prevents_handle_reuse_from_redirecting_old_pins() {
    let live = Registry::default();
    live.publish(key(1), Some(7)).unwrap();
    let old = pin(&live, 1);
    thread::scope(|scope| {
        let removal = old
            .with(|value| {
                let removal = scope.spawn(|| live.remove(key(1)));
                let deadline = Instant::now() + Duration::from_secs(5);
                while live.find(key(1)).is_some() {
                    assert!(Instant::now() < deadline, "removal did not unpublish");
                    thread::yield_now();
                }
                assert!(!removal.is_finished());
                live.publish(key(1), Some(19)).unwrap();
                *value += 1;
                removal
            })
            .unwrap();
        assert!(matches!(
            removal.join().unwrap(),
            Some(Removed::Managed {
                context: 8,
                poisoned: false
            })
        ));
    });
    assert_eq!(old.with(|value| *value), None);
    assert_eq!(pin(&live, 1).with(|value| *value), Some(19));
}

#[test]
fn visit_uses_a_snapshot_and_never_holds_the_map_during_callbacks() {
    let live = Registry::default();
    live.publish(key(1), Some(1)).unwrap();
    live.publish(key(2), Some(2)).unwrap();
    live.publish(key(3), None).unwrap();
    let mut visited = vec![];
    live.visit(|handle, context| {
        if visited.is_empty() {
            let other = key(3 - handle.as_raw());
            assert!(matches!(live.remove(other), Some(Removed::Managed { .. })));
            live.publish(other, Some(4)).unwrap();
            live.publish(key(5), Some(5)).unwrap();
        }
        visited.push(context.with(|state| *state));
    });
    assert_eq!(visited.len(), 2);
    assert!(matches!(visited[0], Some(1 | 2)));
    assert_eq!(visited[1], None);
}
