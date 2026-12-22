// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
use crate::Plan;

/// Only admission creates a batch. Its destination is either a delivery
/// budget or the exact set of leases acquired before scheduling.
#[derive(Debug)]
#[must_use]
pub struct Batch<D> {
    pub(crate) plan: Plan,
    pub(crate) destination: D,
}

/// The transport supplies the actual remaining wait token. An attached copy
/// has already consumed the application waits.
#[derive(Debug, PartialEq, Eq)]
pub enum Wait<W> {
    Application(W),
    PostCopy(W),
}

#[derive(Debug)]
#[must_use]
pub struct Fallback<W, D, E> {
    pub cause: E,
    pub wait: Wait<W>,
    pub destination: D,
}

impl<D> Batch<D> {
    pub fn plan(&self) -> Plan {
        self.plan
    }

    /// Expose only timestamps to the backend. Return the destination to the
    /// transport for delivery on success or retirement on failure.
    ///
    /// ```compile_fail,E0382
    /// use fgvk_policy::{Batch, Budget, Wait};
    /// fn duplicate(batch: Batch<Budget>) {
    ///     let _ = batch.schedule(Wait::Application(()), |_| Ok::<_, ()>(()));
    ///     let _ = batch.schedule(Wait::Application(()), |_| Ok::<_, ()>(()));
    /// }
    /// ```
    pub fn schedule<W, E>(
        self,
        wait: Wait<W>,
        submit: impl FnOnce(&[f32]) -> Result<(), E>,
    ) -> Result<(Wait<W>, D), Fallback<W, D, E>> {
        match submit(self.plan.samples()) {
            Ok(()) => Ok((wait, self.destination)),
            Err(cause) => Err(Fallback {
                cause,
                wait,
                destination: self.destination,
            }),
        }
    }
}
