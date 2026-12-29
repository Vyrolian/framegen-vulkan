// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Per-device live swapchains. The map lock protects publication only.
use crate::wsi::Images;
use ash::vk::SwapchainKHR;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, MutexGuard},
};

pub struct Registry<T> {
    entries: Mutex<HashMap<SwapchainKHR, Entry<T>>>,
}

impl<T> Default for Registry<T> {
    fn default() -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
        }
    }
}

pub enum Entry<T> {
    Native,
    Managed(Context<T>),
}

/// A pin keeps the record alive, but removal can still detach the context.
pub struct Context<T> {
    state: Arc<Mutex<Option<T>>>,
    images: Option<Arc<Images>>,
}

impl<T> Context<T> {
    /// Returns None after removal or a previous panic. Do not recursively
    /// visit, remove or lock this same entry from the callback.
    pub fn with<R>(&self, operation: impl FnOnce(&mut T) -> R) -> Option<R> {
        let mut guard = self.state.lock().ok()?;
        guard.as_mut().map(operation)
    }

    pub(crate) fn images(&self) -> Option<&Images> {
        self.images.as_deref()
    }

    fn pin(&self) -> Self {
        Self {
            images: self.images.clone(),
            ..self.visitor()
        }
    }

    /// Another thread may destroy the swapchain during a visit, and its owner
    /// must then be the only one that holds the images.
    fn visitor(&self) -> Self {
        Self {
            state: Arc::clone(&self.state),
            images: None,
        }
    }
}

#[derive(Debug)]
#[must_use = "the owner must arrange retirement before destroying GPU resources"]
pub enum Removed<T> {
    Native,
    Managed { context: T, poisoned: bool },
}

impl<T> Registry<T> {
    fn lock(&self) -> MutexGuard<'_, HashMap<SwapchainKHR, Entry<T>>> {
        // The map never runs user code under this lock. Context locks have
        // their own independent poison state.
        self.entries.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// None registers native forwarding. Return the unpublished context on
    /// a null or duplicate handle, or when the map cannot reserve space.
    pub fn publish(&self, handle: SwapchainKHR, context: Option<T>) -> Result<(), Option<T>> {
        self.insert(handle, context, None)
    }

    /// The owner retains the images until all users and GPU work have drained.
    pub fn publish_internal(
        &self,
        handle: SwapchainKHR,
        context: T,
        images: &Arc<Images>,
    ) -> Result<(), T> {
        self.insert(handle, Some(context), Some(images))
            .map_err(|c| c.expect("internal context"))
    }

    fn insert(
        &self,
        handle: SwapchainKHR,
        context: Option<T>,
        images: Option<&Arc<Images>>,
    ) -> Result<(), Option<T>> {
        let mut entries = self.lock();
        if handle == SwapchainKHR::null()
            || entries.contains_key(&handle)
            || entries.try_reserve(1).is_err()
        {
            return Err(context);
        }
        let entry = match context {
            Some(value) => Entry::Managed(Context {
                state: Arc::new(Mutex::new(Some(value))),
                images: images.cloned(),
            }),
            None => Entry::Native,
        };
        entries.insert(handle, entry);
        Ok(())
    }

    pub fn find(&self, handle: SwapchainKHR) -> Option<Entry<T>> {
        Some(match self.lock().get(&handle)? {
            Entry::Native => Entry::Native,
            Entry::Managed(context) => Entry::Managed(context.pin()),
        })
    }

    pub fn remove(&self, handle: SwapchainKHR) -> Option<Removed<T>> {
        let entry = self.lock().remove(&handle)?;
        Some(match entry {
            Entry::Native => Removed::Native,
            Entry::Managed(context) => {
                let (mut guard, poisoned) = match context.state.lock() {
                    Ok(guard) => (guard, false),
                    Err(error) => (error.into_inner(), true),
                };
                // Only the thread that removed this record may detach it.
                let context = guard.take().expect("published context already detached");
                Removed::Managed { context, poisoned }
            }
        })
    }

    /// Pin managed records before invoking a visitor. The visitor chooses
    /// when to borrow the context, and can observe concurrent detachment.
    pub fn visit(&self, mut visit: impl FnMut(SwapchainKHR, Context<T>)) {
        let (first, rest) = {
            let entries = self.lock();
            let mut managed = entries.iter().filter_map(|(&key, entry)| match entry {
                Entry::Native => None,
                Entry::Managed(context) => Some((key, context.visitor())),
            });
            (managed.next(), managed.collect::<Vec<_>>())
        };
        for (key, context) in first.into_iter().chain(rest) {
            visit(key, context);
        }
    }
}
