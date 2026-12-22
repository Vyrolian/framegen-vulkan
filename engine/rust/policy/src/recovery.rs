// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.

/// Each delay begins at the observed failure, not the previous deadline.
const RETRY_MS: [u64; 7] = [250, 500, 1000, 2000, 5000, 15000, 30000];

#[derive(Default)]
enum Phase {
    #[default]
    Ready,
    Draining {
        until_ns: u64,
        next_delay: usize,
    },
    Probe {
        next_delay: usize,
    },
}

#[derive(Default)]
enum Recreation {
    #[default]
    Idle,
    Armed,
    Failed,
    Spent,
}

#[derive(Default)]
pub(crate) struct Recovery {
    phase: Phase,
    recreation: Recreation,
}

pub(crate) enum Mode {
    Ready,
    Native,
    Probe { begin_warmup: bool },
}

impl Recovery {
    pub fn before(&mut self, now_ns: u64) -> Mode {
        match self.phase {
            Phase::Ready => Mode::Ready,
            Phase::Draining { until_ns, .. } if now_ns < until_ns => Mode::Native,
            Phase::Draining { next_delay, .. } => {
                self.phase = Phase::Probe { next_delay };
                Mode::Probe { begin_warmup: true }
            }
            Phase::Probe { .. } => Mode::Probe {
                begin_warmup: false,
            },
        }
    }

    pub fn fail(&mut self, now_ns: u64) {
        let index = match self.phase {
            Phase::Ready => 0,
            Phase::Draining { next_delay, .. } | Phase::Probe { next_delay } => next_delay,
        };
        self.phase = Phase::Draining {
            until_ns: now_ns.saturating_add(RETRY_MS[index] * 1_000_000),
            next_delay: (index + 1).min(RETRY_MS.len() - 1),
        };
        if matches!(self.recreation, Recreation::Armed) {
            self.recreation = Recreation::Failed;
        }
    }

    pub fn success(&mut self) {
        if matches!(self.phase, Phase::Probe { .. }) {
            self.phase = Phase::Ready;
        }
        if matches!(self.recreation, Recreation::Armed) {
            self.recreation = Recreation::Idle;
        }
    }

    pub fn reset(&mut self) {
        self.phase = Phase::Ready;
        if !matches!(self.recreation, Recreation::Spent) {
            self.recreation = Recreation::Idle;
        }
    }

    pub fn arm(&mut self) {
        if !matches!(self.recreation, Recreation::Spent) {
            self.recreation = Recreation::Armed;
        }
    }

    pub fn take_recreation(&mut self) -> bool {
        if matches!(self.recreation, Recreation::Failed) {
            self.recreation = Recreation::Spent;
            true
        } else {
            false
        }
    }
}
