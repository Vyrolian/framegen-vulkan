// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! How long after their slots real and generated outputs leave, or how long
//! their presents take.
use crate::steady::{usual, MEMORY};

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

    fn usual(&self) -> Option<u64> {
        (self.count > 0).then(|| usual(self.times, self.count.min(MEMORY)))
    }
}

#[derive(Default)]
pub struct Lateness {
    real: Recent,
    generated: Recent,
}

impl Lateness {
    /// Report how long after its slot an output left, or its present took.
    pub fn left(&mut self, real: bool, late: u64) {
        if real {
            self.real.add(late);
        } else {
            self.generated.add(late);
        }
    }

    /// How much later than generated outputs the real ones usually leave.
    pub fn difference(&self) -> i64 {
        match (self.real.usual(), self.generated.usual()) {
            (Some(real), Some(generated)) => real as i64 - generated as i64,
            _ => 0,
        }
    }
}
