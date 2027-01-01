// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! VK_AMD_anti_lag: the application tells when it is about to read its input,
//! and the driver may hold it there. A driver takes the time from one present
//! to the next for a frame. With generated images that is only a part of one,
//! so the application would go on far too early. While the layer generates, it
//! holds the application at this place itself and the driver's part is off.
use super::reflex::refused;
use crate::release::{now, Owner, Token};
use ash::vk;
use fgvk_policy::Time;
use std::{
    ffi::c_void,
    sync::{Arc, Mutex, MutexGuard, PoisonError, Weak},
};

const SECOND: u64 = 1_000_000_000;
const DATA: vk::StructureType = vk::StructureType::from_raw(1_000_476_001);
/// Every other mode lets the driver hold the application.
const OFF: i32 = 2;
const STAGE_PRESENT: i32 = 1;

/// VkAntiLagPresentationInfoAMD and VkAntiLagDataAMD, newer than the bindings.
#[derive(Clone, Copy)]
#[repr(C)]
pub(super) struct Presentation {
    s_type: vk::StructureType,
    p_next: *mut c_void,
    stage: i32,
    frame: u64,
}

#[derive(Clone, Copy)]
#[repr(C)]
pub(super) struct Data {
    s_type: vk::StructureType,
    p_next: *const c_void,
    mode: i32,
    max_fps: u32,
    presentation: *const Presentation,
}

pub(super) type Update = unsafe extern "system" fn(vk::Device, *const Data);

/// Frames per second for the shortest time between two frames, which was cut
/// to whole nanoseconds. Never fewer than that allows, because the driver only
/// knows whole numbers. Zero for no limit.
fn rate(interval: u64) -> u32 {
    if interval == 0 {
        return 0;
    }
    SECOND.div_ceil(interval + 1) as u32
}

#[derive(Default)]
struct State {
    /// The swapchains that can generate, the newest last.
    owners: Vec<Weak<Owner>>,
    /// The layer holds the application, and the driver has been told.
    taken: Option<Weak<Owner>>,
    /// When the application last read its input.
    previous: Time,
}

/// One per device.
#[derive(Default)]
pub(super) struct AntiLag(Mutex<State>);

impl AntiLag {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn track(&self, token: &Token) {
        let owners = &mut self.lock().owners;
        owners.retain(|owner| owner.strong_count() > 0);
        owners.push(Arc::downgrade(token));
    }

    /// # Safety
    /// Valid vkAntiLagUpdateAMD arguments, and that command of the next layer.
    pub(super) unsafe fn update(&self, device: vk::Device, data: *const Data, lower: Update) {
        let off = Data {
            s_type: DATA,
            p_next: std::ptr::null(),
            mode: OFF,
            max_fps: 0,
            presentation: std::ptr::null(),
        };
        // SAFETY: null, or live for the call.
        let on = unsafe { data.as_ref() }.filter(|d| d.mode != OFF && !refused());
        let Some(on) = on else {
            let previous = {
                let mut state = self.lock();
                state.previous = Time::ZERO;
                state.taken.take().and_then(|owner| owner.upgrade())
            };
            if let Some(owner) = previous {
                owner.anti_off();
            }
            let off = if refused() { &off } else { data };
            // SAFETY: the caller's own arguments, or the same with the mode off.
            return unsafe { lower(device, off) };
        };
        // SAFETY: null, or live for the call.
        let marker = unsafe { on.presentation.as_ref() };
        if let Some(present) = marker.filter(|p| p.stage == STAGE_PRESENT) {
            let owner = self.lock().taken.as_ref().and_then(Weak::upgrade);
            if let Some(owner) = owner.filter(|o| !o.retired()) {
                owner.anti_present(present.frame);
            } else {
                // SAFETY: the caller's own arguments.
                unsafe { lower(device, data) };
            }
            return;
        }
        let mut state = self.lock();
        // An armed submission can keep an owner alive after its swapchain ends.
        let owner = state
            .owners
            .iter()
            .rev()
            .filter_map(Weak::upgrade)
            .find(|o| !o.retired());
        let (held, cap) = owner.as_ref().map_or((false, 0), |o| o.told());
        // A very slow cap exceeds the bounded layer hold. Leave it to the driver.
        let held = held && fgvk_policy::beat::supports_cap(on.max_fps);
        let taken = state.taken.take().and_then(|old| old.upgrade());
        let same = taken
            .as_ref()
            .zip(owner.as_ref())
            .is_some_and(|(a, b)| Arc::ptr_eq(a, b));
        if let Some(old) = taken.filter(|_| !held || !same) {
            old.anti_off();
        }
        state.taken = owner.as_ref().filter(|_| held).map(Arc::downgrade);
        let shortest = SECOND.checked_div(on.max_fps.into()).unwrap_or(0);
        let limit = if state.previous == Time::ZERO {
            Time::ZERO
        } else {
            state.previous + shortest
        };
        drop(state);
        if let Some(owner) = owner.filter(|_| held) {
            if !same {
                // SAFETY: a valid structure of this extension.
                unsafe { lower(device, &off) };
            }
            owner.hold_anti_lag(limit, marker.map(|p| p.frame), on.max_fps);
        } else {
            // The driver holds the application to the layer's cap as well.
            let capped = Data {
                max_fps: rate(shortest.max(cap)),
                ..*on
            };
            // SAFETY: the caller's own arguments apart from the limit.
            unsafe { lower(device, &capped) };
        }
        self.lock().previous = now();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hold::Point;
    use std::cell::RefCell;

    const MS: u64 = 1_000_000;

    thread_local!(static SENT: RefCell<Vec<(i32, u32)>> = const { RefCell::new(Vec::new()) });
    unsafe extern "system" fn driver(_: vk::Device, data: *const Data) {
        // SAFETY: always a live structure in these tests.
        let sent = unsafe { ((*data).mode, (*data).max_fps) };
        SENT.with_borrow_mut(|s| s.push(sent));
    }

    fn update(anti_lag: &AntiLag, mode: i32, max_fps: u32, stage: Option<i32>) -> u64 {
        let presentation = stage.map(|stage| Presentation {
            s_type: vk::StructureType::from_raw(1_000_476_002),
            p_next: std::ptr::null_mut(),
            stage,
            frame: 7,
        });
        let data = Data {
            s_type: DATA,
            p_next: std::ptr::null(),
            mode,
            max_fps,
            presentation: presentation
                .as_ref()
                .map_or(std::ptr::null(), std::ptr::from_ref),
        };
        let start = now();
        // SAFETY: both structures are live for the call.
        unsafe { anti_lag.update(vk::Device::null(), &data, driver) };
        now().since(start)
    }

    fn sent() -> Vec<(i32, u32)> {
        SENT.with_borrow_mut(std::mem::take)
    }

    fn present(token: &Token, deadline: Time) {
        let point = Point {
            deadline,
            source: 1,
        };
        token.set_input(Some(point), 5 * MS);
    }

    #[test]
    fn the_driver_holds_whenever_the_layer_does_not() {
        let anti_lag = AntiLag::default();
        update(&anti_lag, 1, 60, None);
        let token = Token::default();
        anti_lag.track(&token);
        // This swapchain does not generate yet.
        update(&anti_lag, 1, 60, Some(0));
        update(&anti_lag, 1, 60, Some(STAGE_PRESENT));
        update(&anti_lag, 0, 0, None);
        assert_eq!(sent(), [(1, 60), (1, 60), (1, 60), (0, 0)]);
        present(&token, now());
        update(&anti_lag, 1, 60, Some(0));
        update(&anti_lag, 1, 60, Some(STAGE_PRESENT));
        update(&anti_lag, 0, 60, None);
        // Told once.
        assert_eq!(sent(), [(OFF, 0)]);
        // The application turns it off, and on again.
        update(&anti_lag, OFF, 0, None);
        assert_eq!(sent(), [(OFF, 0)]);
        update(&anti_lag, 1, 0, None);
        assert_eq!(sent(), [(OFF, 0)]);
        // Generation ends. The cap of the layer still counts.
        for (cap, own, both) in [(0, 0, 0), (0, 60, 60), (20 * MS, 0, 50), (20 * MS, 40, 40)] {
            token.set_input(None, cap);
            update(&anti_lag, 1, own, None);
            assert_eq!(sent(), [(1, both)]);
        }
        present(&token, now());
        drop(token);
        update(&anti_lag, 1, 0, None);
        assert_eq!(sent(), [(1, 0)]);
    }

    #[test]
    fn only_a_matched_pair_reaches_the_target_clock_and_off_clears_the_hold() {
        use fgvk_policy::rate::Limiter;
        let (anti_lag, token) = (AntiLag::default(), Token::default());
        anti_lag.track(&token);
        present(&token, now());
        update(&anti_lag, 1, 85, Some(0));
        assert!(token.anti_start(now()).is_none());
        update(&anti_lag, 1, 85, Some(STAGE_PRESENT));
        let input = token.anti_start(now()).unwrap();
        assert_eq!(input.max_fps(), 85);
        assert!(input.started(0).is_some());
        assert!(token.anti_start(now()).is_none());
        assert_eq!(sent(), [(OFF, 0)]);
        present(&token, now());
        update(&anti_lag, 1, 0, Some(0));
        update(&anti_lag, 1, 0, Some(STAGE_PRESENT));
        update(&anti_lag, OFF, 0, None);
        assert!(token.anti_start(now()).is_none());
        assert!(!token.tells());
        assert_eq!(sent(), [(OFF, 0)]);
    }

    #[test]
    fn driver_keeps_limits_longer_than_the_layer_hold() {
        let (anti_lag, token) = (AntiLag::default(), Token::default());
        anti_lag.track(&token);
        present(&token, now());
        update(&anti_lag, 1, 2, Some(0));
        update(&anti_lag, 1, 2, Some(STAGE_PRESENT));
        assert_eq!(sent(), [(1, 2), (1, 2)]);
        assert!(token.anti_start(now()).is_none());
    }

    #[test]
    fn a_retired_owner_cannot_hide_a_live_swapchain_or_disable_the_driver() {
        let anti_lag = AntiLag::default();
        let live = Token::default();
        live.set_input(None, 20 * MS);
        anti_lag.track(&live);
        let old = Token::default();
        anti_lag.track(&old);
        present(&old, now());
        let _armed = Arc::clone(&old);
        old.retire();
        update(&anti_lag, 1, 60, None);
        drop(old);
        update(&anti_lag, 1, 60, None);
        drop(live);
        update(&anti_lag, 1, 60, None);
        assert_eq!(sent(), [(1, 50), (1, 50), (1, 60)]);
    }

    #[test]
    fn the_driver_never_limits_more_than_the_layer() {
        for fps in 1..=1000 {
            assert_eq!(rate(SECOND / fps), fps as u32);
        }
        assert_eq!(rate((1e9 / 82.5) as u64), 83);
        assert_eq!(rate((1e9 / 59.94) as u64), 60);
        assert_eq!(rate(0), 0);
    }

    #[test]
    fn the_application_goes_on_at_the_release_and_no_faster_than_it_asked_for() {
        let (anti_lag, token) = (AntiLag::default(), Token::default());
        anti_lag.track(&token);
        let first = now() + 8 * MS;
        present(&token, first);
        update(&anti_lag, 1, 0, None);
        assert!(now() >= first);
        // A second frame before the next present starts one interval later.
        // A late return from the first wait shortens the remaining sleep.
        let held = update(&anti_lag, 1, 0, Some(0));
        assert!(now() >= first + 5 * MS);
        assert!(held < 50 * MS, "{held}");
        present(&token, now());
        present(&token, now());
        assert!(update(&anti_lag, 1, 100, None) >= 9 * MS);
        present(&token, now());
        assert!(update(&anti_lag, 1, 0, None) < 5 * MS);
    }
}
