// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! A short scheduler slice for the threads that present on a deadline.
//!
//! When every core has work, a thread that wakes queues behind the running
//! one for up to that one's slice, a few milliseconds. The kernel lets a thread
//! with a shorter slice of its own run first. It gets no larger share of the
//! CPU and needs no privilege. Before Linux 6.12 the request has no effect.
use libc::sched_attr;
use std::{io, mem::size_of, sync::OnceLock};

/// The shortest slice that the kernel accepts.
const SLICE_NS: u64 = 100_000;

const SIZE: u32 = size_of::<sched_attr>() as u32;

fn read() -> io::Result<sched_attr> {
    let mut now = sched_attr {
        size: SIZE,
        sched_policy: 0,
        sched_flags: 0,
        sched_nice: 0,
        sched_priority: 0,
        sched_runtime: 0,
        sched_deadline: 0,
        sched_period: 0,
    };
    // SAFETY: thread 0 is the caller and the kernel writes at most SIZE bytes.
    let status = unsafe { libc::syscall(libc::SYS_sched_getattr, 0, &mut now, SIZE, 0) };
    if status == 0 {
        Ok(now)
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Shortens the slice of the calling thread. Its policy and nice value stay.
/// A real-time thread already runs first and is left alone.
fn shorten() -> io::Result<()> {
    let mut next = read()?;
    if next.sched_policy != libc::SCHED_OTHER as u32 {
        return Ok(());
    }
    next.size = SIZE;
    next.sched_runtime = SLICE_NS;
    // SAFETY: thread 0 is the caller and `next` is a whole structure of `size`.
    if unsafe { libc::syscall(libc::SYS_sched_setattr, 0, &next, 0) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Asks for prompt wake-ups. Presentation works without them, so a refusal is
/// logged once and otherwise ignored. `FGVK_WAKE_SLICE=0` skips the request.
pub(super) fn promptly() {
    static REFUSED: OnceLock<()> = OnceLock::new();
    if std::env::var_os("FGVK_WAKE_SLICE").is_some_and(|v| v == "0") {
        return;
    }
    if let Err(error) = shorten() {
        REFUSED.get_or_init(|| {
            eprintln!("framegen-vulkan: the output thread keeps its scheduler slice: {error}");
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_slice_of_the_calling_thread_changes() {
        std::thread::spawn(|| {
            let before = read().unwrap();
            shorten().unwrap();
            let after = read().unwrap();
            assert_eq!(
                (after.sched_policy, after.sched_nice),
                (before.sched_policy, before.sched_nice)
            );
            // Kernels before 6.12 report no slice.
            assert!(after.sched_runtime == SLICE_NS || after.sched_runtime == before.sched_runtime);
            let child = std::thread::spawn(|| read().unwrap().sched_policy)
                .join()
                .unwrap();
            assert_eq!(child, before.sched_policy);
        })
        .join()
        .unwrap();
        assert_ne!(read().unwrap().sched_runtime, SLICE_NS);
    }
}
