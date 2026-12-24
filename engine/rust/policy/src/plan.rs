// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.

pub(crate) const MAX: usize = 4;

#[derive(Debug, PartialEq, Eq)]
pub enum PlanError {
    Capacity,
    InvalidTimestamp,
}

/// Value data only. Copying timestamps transfers no image ownership.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Plan {
    values: [f32; MAX],
    count: u8,
}

impl Plan {
    pub fn fixed(count: usize) -> Result<Self, PlanError> {
        if count > MAX {
            return Err(PlanError::Capacity);
        }
        Ok(Self::even(count))
    }

    fn even(count: usize) -> Self {
        let mut values = [0.0; MAX];
        for (i, t) in values[..count].iter_mut().enumerate() {
            *t = (i + 1) as f32 / (count + 1) as f32;
        }
        Self {
            values,
            count: count as u8,
        }
    }

    pub fn explicit(samples: &[f32]) -> Result<Self, PlanError> {
        if samples.len() > MAX {
            return Err(PlanError::Capacity);
        }
        let mut previous = 0.0;
        let mut plan = Self::default();
        for &sample in samples {
            if !(previous < sample && sample < 1.0) {
                return Err(PlanError::InvalidTimestamp);
            }
            plan.values[plan.len()] = sample;
            plan.count += 1;
            previous = sample;
        }
        Ok(plan)
    }

    pub fn samples(&self) -> &[f32] {
        &self.values[..self.len()]
    }

    pub(crate) fn len(self) -> usize {
        self.count.into()
    }

    pub(crate) fn midpoint() -> Self {
        Self::even(1)
    }
}

#[cfg(kani)]
mod proofs;
