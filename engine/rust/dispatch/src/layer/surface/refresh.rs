// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Refresh of the monitor showing a surface. Written by compositor feedback
//! or the X11 query, read without a lock by the presenting thread.
use super::Observer;
use fgvk_policy::refresh;
use std::sync::{
    atomic::{AtomicU32, Ordering::Relaxed},
    Arc,
};

#[derive(Default)]
pub(in crate::layer) struct Refresh {
    period_ns: AtomicU32,
    millihertz: AtomicU32,
}

impl Refresh {
    /// Zero as the period means unknown or variable refresh. The current
    /// mode is then the highest rate the output can show.
    pub(super) fn presented(&self, period_ns: u32, synced: u32, only: u32) {
        self.period_ns.store(period_ns, Relaxed);
        let mode = refresh::output_millihertz(period_ns, synced, only);
        self.millihertz.store(mode, Relaxed);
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

    /// Call on the presenting thread, right before the lower present whose
    /// commit the feedback should describe.
    pub(in crate::layer) fn before_present(&mut self) {
        let due = refresh::feedback_due(self.presents, self.refresh.hz().is_some());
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
        let r = Refresh::default();
        assert_eq!(r.hz(), None);
        r.presented(4_000_000, 144_000, 0);
        assert_eq!(r.hz(), Some(250.0));
        r.presented(0, 144_000, 60_000);
        assert_eq!(r.hz(), Some(144.0));
        r.presented(0, 0, 0);
        assert_eq!(r.hz(), None);
        r.set(59.951);
        assert_eq!(r.hz(), Some(59.951));
    }
}
