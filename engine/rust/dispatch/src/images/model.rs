// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! What the proofs take the standard library to do. Its own code would only
//! make them slower. Taking a held lock again is a deadlock and fails here.
use super::MAX;
use std::{
    cell::{Cell, RefCell, RefMut},
    time::Duration,
};

#[derive(Default)]
pub struct Mutex<T>(RefCell<T>);

// SAFETY: a proof runs on one thread.
unsafe impl<T> Sync for Mutex<T> {}

impl<T> Mutex<T> {
    pub fn new(value: T) -> Self {
        Self(RefCell::new(value))
    }

    pub fn lock(&self) -> Result<RefMut<'_, T>, ()> {
        Ok(self.0.borrow_mut())
    }
}

#[derive(Default)]
pub struct Condvar(Cell<u32>);

// SAFETY: a proof runs on one thread.
unsafe impl Sync for Condvar {}

impl Condvar {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn notify_all(&self) {
        self.0.set(self.0.get() + 1);
    }

    pub fn woken(&self) -> u32 {
        self.0.get()
    }

    /// The proofs start in any state, so one that ends a wait is among them.
    pub fn wait_while<'a, T>(
        &self,
        mut value: RefMut<'a, T>,
        mut blocked: impl FnMut(&mut T) -> bool,
    ) -> Result<RefMut<'a, T>, ()> {
        kani::assume(!blocked(&mut value));
        Ok(value)
    }

    /// Nothing happened in time.
    pub fn wait_timeout_while<'a, T>(
        &self,
        value: RefMut<'a, T>,
        _: Duration,
        _: impl FnMut(&mut T) -> bool,
    ) -> Result<(RefMut<'a, T>, ()), ()> {
        Ok((value, ()))
    }
}

/// A queue that cannot hold more than every image once.
#[derive(Clone, Copy)]
pub struct VecDeque {
    items: [u32; MAX],
    len: usize,
}

impl VecDeque {
    /// Any content.
    pub fn any() -> Self {
        let len = kani::any();
        kani::assume(len <= MAX);
        Self {
            items: kani::any(),
            len,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn front(&self) -> Option<&u32> {
        self.as_slice().first()
    }

    pub fn as_slice(&self) -> &[u32] {
        &self.items[..self.len]
    }

    pub fn push_back(&mut self, index: u32) {
        self.items[self.len] = index;
        self.len += 1;
    }

    pub fn pop_front(&mut self) -> Option<u32> {
        let first = *self.front()?;
        for i in 1..MAX {
            self.items[i - 1] = self.items[i];
        }
        self.len -= 1;
        Some(first)
    }
}

impl FromIterator<u32> for VecDeque {
    fn from_iter<I: IntoIterator<Item = u32>>(items: I) -> Self {
        let mut queue = Self {
            items: [0; MAX],
            len: 0,
        };
        items.into_iter().for_each(|i| queue.push_back(i));
        queue
    }
}
