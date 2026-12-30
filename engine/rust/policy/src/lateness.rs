// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! How long the presents of real and generated outputs take.
use crate::steady::{History, MEMORY};

/// Longer ones count as this much.
const MOST: u64 = 250_000_000;

#[derive(Default)]
struct Recent {
    /// The latest ones, in no order.
    times: [u64; MEMORY],
    count: usize,
}

impl Recent {
    fn add(&mut self, time: u64) {
        self.times[self.count % MEMORY] = time.min(MOST);
        self.count += 1;
    }

    fn usual(&self, history: History) -> Option<u64> {
        history.estimate(&self.times, self.count)
    }
}

#[derive(Default)]
pub struct Lateness {
    history: History,
    real: Recent,
    generated: Recent,
}

impl Lateness {
    pub fn configured(tuning: crate::tuning::Tuning) -> Self {
        Self {
            history: History::new(tuning.midpoint_history).filtered(tuning.rules),
            ..Self::default()
        }
    }

    /// A zero-length window disables the present-time correction.
    pub fn with_history(samples: u8) -> Self {
        Self {
            history: History::new(samples),
            ..Self::default()
        }
    }

    /// Report how long after its slot the present of an output returned.
    pub fn left(&mut self, real: bool, late: u64) {
        if real {
            self.real.add(late);
        } else {
            self.generated.add(late);
        }
    }

    /// How much longer than for generated outputs it usually takes for real ones.
    pub fn difference(&self) -> i64 {
        match (
            self.real.usual(self.history),
            self.generated.usual(self.history),
        ) {
            (Some(real), Some(generated)) => real as i64 - generated as i64,
            _ => 0,
        }
    }
}
