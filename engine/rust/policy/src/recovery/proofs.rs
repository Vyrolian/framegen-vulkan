// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! Proofs with Kani, run by `scripts/dev.sh check-rust-proofs`.
use super::*;
use crate::proofs::{any_time, any_up_to};

fn any() -> Recovery {
    let next_delay = any_up_to(6) as usize;
    let until_ns = kani::any();
    Recovery {
        phase: match kani::any::<u8>() % 3 {
            0 => Phase::Ready,
            1 => Phase::Draining {
                until_ns,
                next_delay,
            },
            _ => Phase::Probe { next_delay },
        },
    }
}

/// However often it fails, generation is tried again after 30 seconds at most.
#[kani::proof]
fn a_failure_ends() {
    let mut recovery = any();
    let now = any_time().ns();
    recovery.fail(now);
    let Phase::Draining {
        until_ns,
        next_delay,
    } = recovery.phase
    else {
        unreachable!()
    };
    assert!(next_delay < RETRY_MS.len());
    assert!(until_ns > now && until_ns - now <= 30_000_000_000);
    let later = kani::any();
    let mode = recovery.before(later);
    assert!(matches!(mode, Mode::Native) == (later < until_ns));
    if later >= until_ns {
        assert!(matches!(mode, Mode::Probe { begin_warmup: true }));
        recovery.success();
        assert!(matches!(recovery.before(kani::any()), Mode::Ready));
    }
}
