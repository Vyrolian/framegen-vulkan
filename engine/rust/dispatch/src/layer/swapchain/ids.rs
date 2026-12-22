// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Application present IDs that the output worker still holds. A wait may
//! only reach the driver after the driver has seen the ID.
use super::Status;
use ash::vk;
use std::{
    collections::HashMap,
    sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

/// IDs only grow on one swapchain, so the latest of each kind is enough.
#[derive(Default)]
struct State {
    /// Handed to the worker.
    accepted: u64,
    /// Handed to the driver, which answers waits up to here.
    driver: u64,
    /// The worker is done with it. Above `driver`, a newer frame replaced
    /// the image before any present.
    settled: u64,
    /// The newest ID that the application waited for.
    waited: u64,
    failure: Option<Status>,
}

#[derive(Default)]
pub(super) struct Delivery {
    state: Mutex<State>,
    changed: Condvar,
}

/// Who completes a wait.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Answer {
    /// The driver, within the remaining nanoseconds.
    Driver(u64),
    Layer(Status),
}

impl Delivery {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn accept(&self, id: u64) {
        let mut state = self.lock();
        state.accepted = state.accepted.max(id);
    }

    /// Whether the application paces itself by waits on its recent IDs. Its
    /// frame rate then follows the times of our outputs.
    pub fn paces(&self, id: u64) -> bool {
        let waited = self.lock().waited;
        waited > 0 && id.saturating_sub(waited) < 64
    }

    /// The worker presented this ID, or released its image unpresented.
    pub fn settle(&self, id: u64, presented: bool) {
        let mut state = self.lock();
        state.settled = state.settled.max(id);
        if presented {
            state.driver = state.driver.max(id);
        }
        self.changed.notify_all();
    }

    /// No accepted ID can reach the driver any more.
    pub fn fail(&self, error: Status) {
        self.lock().failure.get_or_insert(error);
        self.changed.notify_all();
    }

    pub fn wait(&self, id: u64, timeout: u64) -> Answer {
        let started = Instant::now();
        let mut state = self.lock();
        if timeout > 0 {
            state.waited = state.waited.max(id);
        }
        loop {
            // An unknown ID belongs to a later present. Let the driver time out.
            if id <= state.driver || id > state.accepted {
                let spent = started.elapsed().as_nanos() as u64;
                return Answer::Driver(match timeout {
                    u64::MAX => timeout,
                    _ => timeout.saturating_sub(spent),
                });
            }
            if id <= state.settled {
                return Answer::Layer(Status::SUCCESS);
            }
            if let Some(error) = state.failure {
                return Answer::Layer(error);
            }
            // Too long for the clock is the same as forever.
            let left = started.checked_add(Duration::from_nanos(timeout));
            state = match left {
                Some(end) => {
                    let left = end.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        return Answer::Layer(Status::TIMEOUT);
                    }
                    self.changed
                        .wait_timeout(state, left)
                        .unwrap_or_else(PoisonError::into_inner)
                        .0
                }
                None => self
                    .changed
                    .wait(state)
                    .unwrap_or_else(PoisonError::into_inner),
            };
        }
    }
}

#[derive(Default)]
pub(super) struct Deliveries(Mutex<HashMap<vk::SwapchainKHR, Arc<Delivery>>>);

impl Deliveries {
    fn lock(&self) -> MutexGuard<'_, HashMap<vk::SwapchainKHR, Arc<Delivery>>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn track(&self, handle: vk::SwapchainKHR) -> Arc<Delivery> {
        let delivery = Arc::new(Delivery::default());
        self.lock().insert(handle, delivery.clone());
        delivery
    }

    pub fn forget(&self, handle: vk::SwapchainKHR) {
        self.lock().remove(&handle);
    }

    /// The driver answers for swapchains without a worker.
    pub fn wait(&self, handle: vk::SwapchainKHR, id: u64, timeout: u64) -> Answer {
        let delivery = self.lock().get(&handle).cloned();
        delivery.map_or(Answer::Driver(timeout), |d| d.wait(id, timeout))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    #[test]
    fn a_wait_reaches_the_driver_only_after_its_present() {
        let ids = Delivery::default();
        // Never seen here.
        assert_eq!(ids.wait(1, 0), Answer::Driver(0));
        ids.accept(3);
        assert_eq!(ids.wait(3, 0), Answer::Layer(Status::TIMEOUT));
        assert_eq!(ids.wait(4, u64::MAX), Answer::Driver(u64::MAX));
        ids.settle(3, true);
        assert_eq!(ids.wait(3, u64::MAX), Answer::Driver(u64::MAX));
        assert!(matches!(ids.wait(2, 1 << 40), Answer::Driver(left) if left <= 1 << 40));
    }

    #[test]
    fn replaced_images_complete_and_failures_end_waits() {
        let ids = Delivery::default();
        ids.accept(5);
        ids.settle(5, false);
        assert_eq!(ids.wait(5, 0), Answer::Layer(Status::SUCCESS));
        ids.accept(7);
        ids.fail(Status::ERROR_OUT_OF_DATE_KHR);
        ids.fail(Status::ERROR_DEVICE_LOST);
        let failed = Answer::Layer(Status::ERROR_OUT_OF_DATE_KHR);
        assert_eq!(ids.wait(7, u64::MAX), failed);
        // What already completed stays complete.
        assert_eq!(ids.wait(5, 0), Answer::Layer(Status::SUCCESS));
    }

    #[test]
    fn only_recent_blocking_waits_pace_the_application() {
        let ids = Delivery::default();
        ids.accept(100);
        ids.settle(100, true);
        assert!(!ids.paces(100));
        let _ = ids.wait(100, 0);
        assert!(!ids.paces(101));
        let _ = ids.wait(100, 1);
        assert!(ids.paces(101) && ids.paces(163));
        assert!(!ids.paces(164));
    }

    #[test]
    fn another_thread_can_wait_for_the_worker() {
        let all = Deliveries::default();
        let handle = <vk::SwapchainKHR as vk::Handle>::from_raw(7);
        assert_eq!(all.wait(handle, 1, 5), Answer::Driver(5));
        let ids = all.track(handle);
        ids.accept(1);
        thread::scope(|s| {
            let waiter = s.spawn(|| all.wait(handle, 1, u64::MAX));
            thread::sleep(Duration::from_millis(5));
            ids.settle(1, true);
            assert_eq!(waiter.join().unwrap(), Answer::Driver(u64::MAX));
        });
        all.forget(handle);
        assert_eq!(all.wait(handle, 2, 5), Answer::Driver(5));
    }
}
