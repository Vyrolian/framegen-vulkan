// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! What the registry holds for one managed swapchain.
use super::{present, release, vk, wsi, Deferred, Direct, Result, Scheduled, State, Status};

pub(in crate::layer::swapchain) enum Route {
    Single(Box<Direct>),
    Scheduled(Scheduled),
}

impl Route {
    pub(super) fn token(&self) -> Option<&release::Token> {
        match self {
            Self::Single(_) => None,
            Self::Scheduled(schedule) => schedule.token(),
        }
    }

    pub(in crate::layer::swapchain) fn present(
        &mut self,
        state: &State,
        call: present::Managed<'_>,
    ) -> Status {
        match self {
            Self::Single(direct) => direct.present(state, call),
            Self::Scheduled(schedule) => schedule.present(call),
        }
    }

    pub(in crate::layer::swapchain) fn flush(&mut self, device: bool) {
        match self {
            Self::Single(direct) => direct.flush(device),
            Self::Scheduled(schedule) => schedule.flush(),
        }
    }

    pub(in crate::layer::swapchain) fn join(&mut self) -> Result<()> {
        match self {
            Self::Single(direct) => direct.join(),
            Self::Scheduled(schedule) => schedule.join(),
        }
    }

    pub(in crate::layer::swapchain) fn supersede(&mut self) -> Result<()> {
        self.join()?;
        let direct = match self {
            Self::Single(direct) => direct.as_mut(),
            Self::Scheduled(schedule) => schedule.joined()?,
        };
        if let Some(super::generation::Exchange::Live(live)) = &direct.resources.generator {
            live.token.retire();
        }
        if direct.failure.is_none() {
            let _ = direct.stop(Status::ERROR_OUT_OF_DATE_KHR);
        }
        direct.retire_spares()?;
        if let Some(output) = &direct.resources.direct {
            output.stop();
        }
        Ok(())
    }

    pub(super) fn into_direct(self) -> Result<Direct> {
        match self {
            Self::Single(direct) => Ok(*direct),
            Self::Scheduled(schedule) => schedule.finish(),
        }
    }

    pub(in crate::layer::swapchain) fn retire(
        self,
        state: &State,
        handle: vk::SwapchainKHR,
    ) -> Result<()> {
        self.into_direct()?.retire(state, handle)
    }
}

impl Deferred for Route {
    fn retained(&self) -> bool {
        false
    }
    fn pending(&self) -> bool {
        match self {
            Self::Single(direct) => direct.pending(),
            Self::Scheduled(schedule) => schedule.pending(),
        }
    }
    fn overlap(&self) -> bool {
        false
    }
    fn complete(&mut self, timeout: u64, _: bool) -> Status {
        match self {
            Self::Single(direct) => direct.complete(timeout),
            Self::Scheduled(schedule) => schedule.resolve(timeout != 0),
        }
    }
    fn poll_spare(&mut self, poll: impl FnOnce() -> Status) -> Status {
        poll()
    }
    fn wait_overlap(&mut self, _: u64, mut poll: impl FnMut() -> Status) -> Status {
        poll()
    }
}
impl wsi::Application for Route {
    fn retired(&self) -> bool {
        false
    }
    fn release_in_ns(&mut self) -> Option<u64> {
        let now = release::now();
        let at = self.token()?.acquire_release(now)?;
        Some(at.since(now))
    }
    fn released(&mut self, held: u64, expired: bool) {
        if let Some(token) = self.token().filter(|_| !expired) {
            token.acquire_returned(held > 0);
        }
    }
    fn observe_internal_acquire(&mut self) {}
}
