// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! A moment on the layer's clock. Lengths of time stay plain numbers of
//! nanoseconds, so the compiler refuses to add two moments, to pass a length
//! or an ID as a moment, and the reverse.
//!
//! The policies that are compared with the C++ renderer value by value keep
//! its plain numbers. `ns` and `from_ns` mark that border.
use core::ops::{Add, Sub};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct Time(u64);

impl Time {
    pub const ZERO: Self = Self(0);
    /// Later than every other moment.
    pub const NEVER: Self = Self(u64::MAX);

    pub const fn from_ns(ns: u64) -> Self {
        Self(ns)
    }

    pub const fn ns(self) -> u64 {
        self.0
    }

    /// The time from `earlier` to this moment, or zero if it is later.
    pub const fn since(self, earlier: Self) -> u64 {
        self.0.saturating_sub(earlier.0)
    }

    /// `offset` nanoseconds later, or earlier if it is negative. None is
    /// before the clock began.
    pub fn offset(self, offset: i64) -> Option<Self> {
        self.0.checked_add_signed(offset).map(Self)
    }
}

impl Add<u64> for Time {
    type Output = Self;
    fn add(self, length: u64) -> Self {
        Self(self.0.saturating_add(length))
    }
}

/// Stops at the beginning of the clock.
impl Sub<u64> for Time {
    type Output = Self;
    fn sub(self, length: u64) -> Self {
        Self(self.0.saturating_sub(length))
    }
}
