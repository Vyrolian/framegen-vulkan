// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Refresh of the monitor showing a surface. Written by compositor feedback
//! or the X11 query, read without a lock by the presenting thread.
use super::{outputs, Observer};
use fgvk_policy::{refresh, vblank::Grid};
use std::sync::{
    atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed},
    Arc,
};

#[derive(Default)]
pub(in crate::layer) struct Refresh {
    period_ns: AtomicU32,
    millihertz: AtomicU32,
    asked: AtomicBool,
    /// A refresh of a display with a fixed rate, in CLOCK_MONOTONIC.
    at_ns: AtomicU64,
}

impl Refresh {
    /// Zero as the period means unknown or variable refresh. The current
    /// mode is then the highest rate the output can show. Ask for it once,
    /// away from the presenting thread.
    pub(super) fn presented(self: &Arc<Self>, period_ns: u32) {
        self.period_ns.store(period_ns, Relaxed);
        if period_ns == 0 && !self.asked.swap(true, Relaxed) {
            let refresh = self.clone();
            outputs::detached(move || {
                if let Some(hz) = outputs::fastest() {
                    refresh.set(hz);
                }
            });
        }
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
            .or_else(|| refresh::from_millihertz(self.millihertz.load(Relaxed)))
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
