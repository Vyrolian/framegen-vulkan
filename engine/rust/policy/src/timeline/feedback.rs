// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
use super::{Slot, MAX_WORK, OUTPUTS};
use core::cmp::{max, min};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutputId {
    Legacy(u32),
    Staged(u64),
}

#[derive(Default)]
struct Legacy {
    first: u32,
    ordinal: u64,
    targets: [u64; OUTPUTS],
    submitted: u64,
    lead: u64,
    refresh: u64,
    queued_duration: u64,
}

#[derive(Default)]
struct Staged {
    first: u64,
    // Taking the timestamp acknowledges that output exactly once.
    outstanding: [Option<u64>; OUTPUTS],
}

#[derive(Default)]
enum Records {
    #[default]
    Empty,
    Legacy(Legacy),
    Staged(Staged),
}

#[derive(Default)]
struct Batch {
    records: Records,
    count: usize,
    observed: bool,
}

#[derive(Default)]
pub(super) struct Pending {
    ring: [Batch; 16],
    current: usize,
    submitted: u64,
    completed: u64,
    /// Occupancy is sampled once per source batch.
    pub(super) queued: u64,
}

impl Pending {
    pub(super) fn advance(&mut self) {
        self.current = (self.current + 1) % self.ring.len();
        let expired = core::mem::take(&mut self.ring[self.current]);
        if let Records::Staged(s) = expired.records {
            self.completed += s.outstanding.iter().flatten().count() as u64;
        }
        self.queued = self.submitted.saturating_sub(self.completed);
    }

    pub(super) fn register(&mut self, slot: Slot, id: OutputId, at: u64) {
        let batch = &mut self.ring[self.current];
        let i = batch.count;
        if i == OUTPUTS {
            return;
        }
        if i == 0 {
            batch.records = match id {
                OutputId::Legacy(first) => Records::Legacy(Legacy {
                    first,
                    ordinal: self.submitted + 1,
                    submitted: at,
                    lead: slot.lead,
                    refresh: slot.refresh,
                    queued_duration: slot.interval
                        * min(
                            self.submitted.saturating_sub(self.completed),
                            OUTPUTS as u64,
                        ),
                    ..Legacy::default()
                }),
                OutputId::Staged(first) => Records::Staged(Staged {
                    first,
                    ..Staged::default()
                }),
            };
        }
        match (&mut batch.records, id) {
            (Records::Legacy(l), OutputId::Legacy(n)) if l.first.wrapping_add(i as u32) == n => {
                l.targets[i] = slot.present_ns
            }
            (Records::Staged(s), OutputId::Staged(n)) if s.first.wrapping_add(i as u64) == n => {
                s.outstanding[i] = Some(at)
            }
            _ => return,
        }
        batch.count += 1;
        self.submitted += 1;
    }

    pub(super) fn staged(&mut self, serial: u64, end: u64, received: u64) -> Option<u64> {
        for batch in &mut self.ring {
            let Records::Staged(s) = &mut batch.records else {
                continue;
            };
            let i = serial.wrapping_sub(s.first);
            if i >= batch.count as u64 {
                continue;
            }
            let Some(at) = s.outstanding[i as usize].take() else {
                continue;
            };
            self.completed += 1;
            if batch.observed || end == 0 || end > received {
                return None;
            }
            let work = end.checked_sub(at)?;
            if work > MAX_WORK {
                return None;
            }
            batch.observed = true;
            return Some(work);
        }
        None
    }

    pub(super) fn legacy(
        &mut self,
        id: u32,
        desired: u64,
        earliest: u64,
        margin: i64,
    ) -> Option<u64> {
        for batch in &mut self.ring {
            let Records::Legacy(l) = &batch.records else {
                continue;
            };
            let i = id.wrapping_sub(l.first) as usize;
            if i >= batch.count || l.targets[i] != desired {
                continue;
            }
            self.completed = max(self.completed, l.ordinal + i as u64);
            let margin = u64::try_from(margin).ok()?;
            if batch.observed || earliest <= margin {
                return None;
            }
            let ready = earliest - margin;
            if ready.checked_sub(l.submitted)? > MAX_WORK {
                return None;
            }
            batch.observed = true;
            let reserved = l.targets[0]
                .saturating_sub(l.submitted)
                .saturating_sub(l.lead);
            let queued = l.queued_duration.saturating_sub(reserved);
            // Subtract the hold already accounted for by older queued outputs.
            // Use signed differences so early readiness can reduce the lead.
            let work = i128::from(l.lead) + i128::from(ready) - i128::from(l.targets[0])
                + i128::from(min(margin, l.refresh) / 2)
                - i128::from(queued);
            return (work <= i128::from(MAX_WORK)).then_some(work.max(0) as u64);
        }
        None
    }
}
