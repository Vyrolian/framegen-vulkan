// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Refresh of the monitor showing a surface. Written by compositor feedback
//! or the X11 query, read without a lock by the presenting thread.
use super::{outputs, Observer};
use fgvk_policy::{refresh, vblank::Grid};
use std::sync::{
    atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed},
    Arc, Mutex, PoisonError,
};

#[derive(Default)]
pub(in crate::layer) struct Refresh {
    period_ns: AtomicU32,
    /// Last usable v1 period on this output. A fallback for the cap only.
    last_period_ns: AtomicU32,
    /// Advisory rate of this surface from presentation-time v2. Never a
    /// fixed refresh clock for display timing.
    ceiling_ns: AtomicU32,
    millihertz: AtomicU32,
    asked: AtomicBool,
    /// Only hotplug and the detached mode query take this lock.
    topology: Mutex<u64>,
    /// A refresh of a display with a fixed rate, in CLOCK_MONOTONIC.
    at_ns: AtomicU64,
}

impl Refresh {
    /// Only v1 distinguishes a fixed period from a variable one. An
    /// unambiguous mode is a fallback when neither version has a rate.
    pub(super) fn presented(self: &Arc<Self>, period_ns: u32) {
        // VRR feedback can alternate a valid period and zero on every
        // output. Keep the ceiling across zeros, but drop the grid at once.
        if period_ns != 0 {
            if refresh::from_period_ns(period_ns).is_some() {
                self.last_period_ns.store(period_ns, Relaxed);
            }
            self.ceiling_ns.store(0, Relaxed);
        }
        self.period_ns.store(period_ns, Relaxed);
        if period_ns == 0 && !self.asked.swap(true, Relaxed) {
            let refresh = self.clone();
            let version = *self.topology.lock().unwrap_or_else(PoisonError::into_inner);
            outputs::detached(move || {
                if let Some(hz) = outputs::common() {
                    refresh.common_mode(version, hz);
                }
            });
        }
    }

    fn common_mode(&self, version: u64, hz: f64) {
        let current = self.topology.lock().unwrap_or_else(PoisonError::into_inner);
        if *current == version {
            self.set(hz);
        }
    }

    pub(super) fn outputs_changed(&self) {
        let mut current = self.topology.lock().unwrap_or_else(PoisonError::into_inner);
        *current = current.wrapping_add(1);
        self.millihertz.store(0, Relaxed);
        self.clear_surface_rate();
        self.asked.store(false, Relaxed);
    }

    pub(super) fn clear_surface_rate(&self) {
        self.shown(0);
        self.period_ns.store(0, Relaxed);
        self.last_period_ns.store(0, Relaxed);
        self.ceiling(0);
    }

    pub(super) fn ceiling(&self, period_ns: u32) {
        self.ceiling_ns.store(period_ns, Relaxed);
    }

    /// When an output was shown. Zero if that was not at a fixed refresh.
    pub(super) fn shown(&self, at_ns: u64) {
        self.at_ns.store(at_ns, Relaxed);
    }

    /// The refreshes of the display, unless their distance varies.
    pub(in crate::layer) fn grid(&self) -> Option<Grid> {
        Grid::new(
            self.at_ns.load(Relaxed),
            self.period_ns.load(Relaxed).into(),
        )
    }

    /// A display with a fixed rate.
    #[cfg(test)]
    pub(in crate::layer) fn fixed(at_ns: u64, period_ns: u32) -> Self {
        let refresh = Self::default();
        refresh.period_ns.store(period_ns, Relaxed);
        refresh.shown(at_ns);
        refresh
    }

    pub(super) fn set(&self, hz: f64) {
        self.millihertz.store((hz * 1000.0).round() as u32, Relaxed);
    }

    pub(in crate::layer) fn hz(&self) -> Option<f64> {
        refresh::from_period_ns(self.period_ns.load(Relaxed))
            .or_else(|| refresh::from_period_ns(self.ceiling_ns.load(Relaxed)))
            .or_else(|| refresh::from_millihertz(self.millihertz.load(Relaxed)))
            .or_else(|| refresh::from_period_ns(self.last_period_ns.load(Relaxed)))
    }
}

/// Asks for feedback often until a rate is known, then rarely.
pub(in crate::layer) struct Sampler {
    observer: Observer,
    refresh: Arc<Refresh>,
    presents: u64,
}

impl Sampler {
    pub(super) fn new(observer: Observer, refresh: Arc<Refresh>) -> Self {
        Self {
            observer,
            refresh,
            presents: 0,
        }
    }

    /// Snapshot the compositor's support when WSI has created the swapchain.
    pub(in crate::layer) fn has_syncobj(&self) -> bool {
        crate::contain(false, || {
            self.observer.try_lock().is_ok_and(|mut o| o.has_syncobj())
        })
    }

    /// Call on the presenting thread, right before the lower present whose
    /// commit the feedback should describe. Outputs with a display time need
    /// it always, because clocks drift.
    pub(in crate::layer) fn before_present(&mut self, always: bool) {
        let due = always || refresh::feedback_due(self.presents, self.refresh.hz().is_some());
        self.presents += 1;
        if due {
            crate::contain((), || {
                if let Ok(mut observer) = self.observer.lock() {
                    observer.sample();
                }
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn feedback_period_wins_and_variable_refresh_uses_the_mode() {
        let r = Arc::new(Refresh::default());
        r.asked.store(true, Relaxed);
        assert_eq!(r.hz(), None);
        r.presented(4_000_000);
        assert_eq!(r.hz(), Some(250.0));
        r.set(144.0);
        assert_eq!(r.hz(), Some(250.0));
        r.presented(0);
        assert_eq!(r.hz(), Some(144.0));
        r.set(59.951);
        assert_eq!(r.hz(), Some(59.951));
    }

    #[test]
    fn a_completed_query_from_before_hotplug_cannot_restore_an_old_mode() {
        let r = Refresh::default();
        r.common_mode(0, 240.);
        assert_eq!(r.hz(), Some(240.));
        r.outputs_changed();
        r.common_mode(0, 240.);
        assert_eq!(r.hz(), None);
        r.common_mode(1, 144.);
        assert_eq!(r.hz(), Some(144.));
    }

    #[test]
    fn a_surface_rate_can_follow_vrr_between_displays_without_creating_a_grid() {
        let r = Arc::new(Refresh::default());
        r.asked.store(true, Relaxed);
        r.presented(0);
        r.shown(100);
        r.ceiling(5_000_000);
        assert_eq!(r.hz(), Some(200.));
        assert!(r.grid().is_none());
        r.ceiling(8_000_000);
        assert_eq!(r.hz(), Some(125.));
        assert!(r.grid().is_none());
        r.ceiling(0);
        assert_eq!(r.hz(), None);
        r.ceiling(5_000_000);
        r.presented(4_000_000);
        assert_eq!(r.hz(), Some(250.));
        r.presented(0);
        assert_eq!(r.hz(), Some(250.));
        assert!(r.grid().is_none());
        r.clear_surface_rate();
        assert_eq!(r.hz(), None);
    }

    #[test]
    fn alternating_vrr_feedback_keeps_the_automatic_cap_and_release_interval() {
        let r = Arc::new(Refresh::default());
        r.asked.store(true, Relaxed);
        let mut cap = refresh::AutoCap::default();
        let output = refresh::Output {
            per_source: 2,
            target: None,
        };
        let period = 4_167_395;
        let expected = refresh::from_period_ns(period).unwrap() / 2.;
        for frame in 0..960 {
            r.presented(period);
            // Exercise both phases of the 240-frame poll.
            if frame % 480 < 240 {
                r.presented(0);
                assert!(r.grid().is_none());
            }
            assert_eq!(cap.step(0, output, true, || r.hz()).fps, expected);
        }
        r.presented(0);
        r.ceiling(8_000_000);
        assert_eq!(r.hz(), Some(125.));
        r.outputs_changed();
        assert_eq!(r.hz(), None);
        assert!(r.grid().is_none());
    }

    #[test]
    fn only_a_fixed_refresh_has_a_grid() {
        let r = Arc::new(Refresh::default());
        r.asked.store(true, Relaxed);
        let seen = |period, at| {
            r.presented(period);
            r.shown(at);
            r.grid()
        };
        assert_eq!(seen(4_000_000, 9), Grid::new(9, 4_000_000));
        assert!(seen(4_000_000, 9).is_some());
        // Variable refresh, then an output that did not wait for one.
        assert_eq!(seen(0, 13), None);
        assert_eq!(seen(4_000_000, 0), None);
    }
}
