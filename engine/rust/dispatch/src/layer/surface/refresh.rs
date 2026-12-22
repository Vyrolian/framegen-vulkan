// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Refresh of the monitor showing a surface. Written by compositor feedback
//! or the X11 query, read without a lock by the presenting thread.
use super::{outputs, Observer};
use fgvk_policy::refresh;
use std::{
    sync::{
        atomic::{AtomicBool, AtomicU32, Ordering::Relaxed},
        Arc,
    },
    time::{Duration, Instant},
};

#[derive(Default)]
pub(in crate::layer) struct Refresh {
    period_ns: AtomicU32,
    millihertz: AtomicU32,
    asked: AtomicBool,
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

    pub(super) fn set(&self, hz: f64) {
        self.millihertz.store((hz * 1000.0).round() as u32, Relaxed);
    }

    pub(in crate::layer) fn hz(&self) -> Option<f64> {
        refresh::from_period_ns(self.period_ns.load(Relaxed))
            .or_else(|| refresh::from_millihertz(self.millihertz.load(Relaxed)))
    }
}

/// The outputs that the compositor has not shown yet, if all of them ask for
/// feedback.
pub(in crate::layer) struct Queue(pub(super) Observer);

impl Queue {
    /// Wait until at most `left` are queued. Without an answer, as for a hidden
    /// window, `limit` ends the wait.
    pub(in crate::layer) fn wait(&self, left: u32, limit: Duration) {
        let end = Instant::now() + limit;
        crate::contain((), || loop {
            // The worker presents meanwhile, so sleep without the lock.
            let Some(pending) = self.0.lock().ok().and_then(|mut o| o.above(left)) else {
                return;
            };
            if !pending.read(end) {
                return;
            }
        });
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
    pub(in crate::layer) fn before_present(&mut self, every: bool) {
        let due = every || refresh::feedback_due(self.presents, self.refresh.hz().is_some());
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
}
