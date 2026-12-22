// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! FIFO shows every output, so a queue that filled up during a hitch stays
//! full while the game keeps up with the display. Each queued output adds a
//! refresh of latency. Lower the source cap a little until the queue drains.
use std::sync::atomic::{AtomicU32, Ordering::Relaxed};

/// Outputs left to show at the lower rate.
#[derive(Default)]
pub(in crate::layer::swapchain::direct) struct Backlog(AtomicU32);

impl Backlog {
    /// Too close to the full rate to see.
    pub(super) const PACE: f64 = 0.96;
    /// At this pace the display takes two more outputs off the queue.
    const OUTPUTS: u32 = 50;

    /// The worker has an image for the next output. It was `blocked` if the
    /// display still held all of them.
    pub(in crate::layer::swapchain::direct) fn acquired(&self, blocked: bool) {
        // Only the worker writes.
        let left = if blocked {
            Self::OUTPUTS
        } else {
            self.0.load(Relaxed).saturating_sub(1)
        };
        self.0.store(left, Relaxed);
    }

    pub(super) fn pending(&self) -> bool {
        self.0.load(Relaxed) > 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_full_queue_slows_the_source_until_two_more_outputs_have_drained() {
        let backlog = Backlog::default();
        backlog.acquired(false);
        assert!(!backlog.pending());
        backlog.acquired(true);
        for _ in 0..Backlog::OUTPUTS {
            assert!(backlog.pending());
            backlog.acquired(false);
        }
        assert!(!backlog.pending());
        // What the source falls behind by during that time.
        let drained = f64::from(Backlog::OUTPUTS) * (1.0 - Backlog::PACE);
        assert!((1.99..2.5).contains(&drained));
    }
}
