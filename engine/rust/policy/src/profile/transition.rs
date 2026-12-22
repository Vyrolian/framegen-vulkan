// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
use super::{Context, Key, Profile, Replacement, Resources, Support, Update};
use crate::{pacing::Pacer, Ordered, Plan};

const QUIET_NS: u64 = 500_000_000;
const RETRY_NS: u64 = 5_000_000_000;

#[derive(Debug, PartialEq, Eq)]
pub enum Recreation {
    Enable,
    Resources { revision: u64 },
}

/// The transport must establish retirement protection on this present.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Present {
    Failed,
    Unprotected,
    ProtectedSuccess,
    ProtectedSuboptimal,
}

#[derive(Default)]
enum Signal {
    #[default]
    Idle,
    Armed(u64),
    Spent,
}

impl Signal {
    fn arm(now: u64) -> Self {
        Self::Armed(now.saturating_add(QUIET_NS))
    }
    fn fire(&mut self, now: u64) -> bool {
        if matches!(*self, Self::Armed(at) if now >= at) {
            *self = Self::Spent;
            true
        } else {
            false
        }
    }
}

struct Request {
    key: Key,
    revision: u64,
    signal: Signal,
}

enum Stage<T> {
    Waiting(u64),
    Draining(T),
}

struct Candidate<T> {
    key: Key,
    resources: Resources,
    revision: u64,
    stage: Stage<T>,
}

#[derive(Debug)]
#[must_use]
pub struct Edit<'a, T> {
    pub update: Update<'a>,
    /// An uncommitted candidate returned to its owner for disposal.
    pub superseded: Option<T>,
}

#[derive(Debug, PartialEq, Eq)]
#[must_use]
pub enum Handoff<T, E> {
    Running,
    Retry(E),
    NativeWhileDraining,
    Committed { revision: u64, retired: T },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Drain {
    BackendBusy,
    SlotsBusy,
    Idle,
}

/// The only owner of an active private context and its optional successor.
/// Construction is synchronous. The borrow prevents a reload during prepare.
pub struct Runtime<'a, T> {
    applied: Profile<'a>,
    context: Context,
    ordered: bool,
    active: T,
    candidate: Option<Candidate<T>>,
    request: Option<Request>,
    enable: Signal,
    pub pacing: Pacer,
    pub admission: Ordered,
}

impl<'a, T> Runtime<'a, T> {
    pub fn new(profile: Profile<'a>, context: Context, ordered: bool, active: T) -> Self {
        let mut admission = Ordered::default();
        if profile.active() && context.support == Support::Ready {
            admission.request_warmup(true);
        }
        Self {
            applied: profile,
            context,
            ordered,
            active,
            candidate: None,
            request: None,
            enable: Signal::Idle,
            pacing: Pacer::default(),
            admission,
        }
    }

    pub fn applied(&self) -> Profile<'a> {
        self.applied
    }
    pub fn active(&self) -> &T {
        &self.active
    }
    pub fn active_mut(&mut self) -> &mut T {
        &mut self.active
    }

    /// Transfer both contexts to the owner for explicit retirement.
    pub fn into_contexts(mut self) -> (T, Option<T>) {
        let candidate = self.discard_candidate();
        (self.active, candidate)
    }

    pub fn plan(&self) -> Plan {
        self.applied.plan(self.context.capacity)
    }

    /// Call only for a swapchain known to have been created disabled.
    fn request_enable(&mut self, now_ns: u64, wanted: bool) {
        match (&self.enable, wanted) {
            (Signal::Idle, true) => self.enable = Signal::arm(now_ns),
            (Signal::Armed(_), false) => self.enable = Signal::Idle,
            _ => {}
        }
    }

    pub fn presented(&mut self, now_ns: u64, result: Present) -> Option<Recreation> {
        if !matches!(
            result,
            Present::ProtectedSuccess | Present::ProtectedSuboptimal
        ) {
            return None;
        }
        if self.enable.fire(now_ns) {
            return Some(Recreation::Enable);
        }
        let request = self.request.as_mut()?;
        request
            .signal
            .fire(now_ns)
            .then_some(Recreation::Resources {
                revision: request.revision,
            })
    }

    fn discard_candidate(&mut self) -> Option<T> {
        match self.candidate.take()?.stage {
            Stage::Draining(candidate) => Some(candidate),
            Stage::Waiting(_) => None,
        }
    }

    pub fn edit(&mut self, now_ns: u64, next: Profile<'_>, revision: u64) -> Edit<'a, T> {
        let mut next = next;
        if self.context.support == Support::CreatedOff {
            self.request_enable(now_ns, next.active());
            next.enabled = false;
        }
        let update = self.applied.update(next, self.context);
        let mut superseded = None;
        if update.replacement == Replacement::Private {
            let key = next.private_key();
            match &mut self.candidate {
                Some(old) if old.key == key => {
                    old.revision = revision;
                    old.resources = next.resources;
                }
                _ => {
                    superseded = self.discard_candidate();
                    self.candidate = Some(Candidate {
                        key,
                        resources: next.resources,
                        revision,
                        stage: Stage::Waiting(now_ns.saturating_add(QUIET_NS)),
                    });
                }
            }
        } else {
            superseded = self.discard_candidate();
        }

        let key = next.active_key();
        if update.replacement != Replacement::Guarded || key == self.applied.active_key() {
            self.request = None;
        } else if self.request.as_ref().map(|old| old.key) != Some(key) {
            self.request = Some(Request {
                key,
                revision,
                signal: Signal::arm(now_ns),
            });
        }

        let enabling = !self.applied.active() && update.applied.active();
        let disabling = self.applied.active() && !update.applied.active();
        self.applied = update.applied;
        if self.context.support == Support::Ready {
            if update.cap_changed || enabling || disabling {
                self.pacing = Pacer::default();
            }
            if update.multiplier_changed || update.cap_changed || enabling {
                self.admission.reset_recovery();
            }
            if disabling {
                self.admission.disable();
            }
            if enabling {
                self.admission.request_warmup(true);
            }
            if self.ordered && self.applied.active() && (enabling || update.multiplier_changed) {
                self.admission.arm_recreation();
            }
        }
        Edit { update, superseded }
    }

    /// The owner reports Idle only after backend readiness and all in-flight
    /// application render slots are confirmed idle. A failed poll stays busy.
    pub fn poll<E>(
        &mut self,
        now_ns: u64,
        prepare: impl FnOnce(Resources) -> Result<T, E>,
        inspect: impl FnOnce(&T) -> Drain,
    ) -> Handoff<T, E> {
        let Some(next) = self.candidate.as_mut() else {
            return Handoff::Running;
        };
        if let Stage::Waiting(after) = next.stage {
            if now_ns < after {
                return Handoff::Running;
            }
            match prepare(next.resources) {
                Ok(value) => next.stage = Stage::Draining(value),
                Err(error) => {
                    next.stage = Stage::Waiting(now_ns.saturating_add(RETRY_NS));
                    return Handoff::Retry(error);
                }
            }
        }
        if inspect(&self.active) != Drain::Idle {
            return Handoff::NativeWhileDraining;
        }
        let Some(Candidate {
            resources,
            revision,
            key,
            stage: Stage::Draining(value),
        }) = self.candidate.take()
        else {
            unreachable!("only a prepared candidate enters drain")
        };
        let retired = core::mem::replace(&mut self.active, value);
        self.applied.resources = resources;
        self.context.capacity = key.capacity;
        self.admission.reset_recovery();
        self.admission.request_warmup(true);
        self.pacing = Pacer::default();
        Handoff::Committed { revision, retired }
    }
}
