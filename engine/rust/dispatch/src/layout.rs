// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Translate application layout transitions for private swapchain images.
use ash::vk::{self, ImageLayout as Layout, Result as Status};
use std::{
    collections::HashMap,
    slice,
    sync::{
        atomic::{
            AtomicBool,
            Ordering::{Acquire, Release},
        },
        Arc, Mutex, RwLock,
    },
};

const OOM: Status = Status::ERROR_OUT_OF_HOST_MEMORY;
const INVALID: Status = Status::ERROR_VALIDATION_FAILED_EXT;
const INLINE: usize = 8;

#[derive(Default)]
pub struct Layouts {
    active: AtomicBool,
    images: RwLock<HashMap<vk::Image, vk::ImageUsageFlags>>,
    errors: Mutex<HashMap<vk::CommandBuffer, Status>>,
    pending: AtomicBool,
    lost: AtomicBool,
}

/// Owns the registration only. Drop before freeing the backing images.
#[must_use]
pub struct Registration {
    owner: Arc<Layouts>,
    images: Vec<vk::Image>,
}

impl Drop for Registration {
    fn drop(&mut self) {
        let mut images = self.owner.images.write().unwrap_or_else(|e| e.into_inner());
        for image in &self.images {
            images.remove(image);
        }
        self.owner.active.store(!images.is_empty(), Release);
    }
}

trait Barrier: Copy {
    fn image(&self) -> vk::Image;
    fn present(&self) -> bool;
    fn adjust(&mut self);
}

fn substitute(layout: Layout) -> Layout {
    if layout == Layout::PRESENT_SRC_KHR {
        Layout::GENERAL
    } else {
        layout
    }
}

macro_rules! barrier {
    ($kind:ident) => {
        impl Barrier for vk::$kind<'_> {
            fn image(&self) -> vk::Image {
                self.image
            }
            fn present(&self) -> bool {
                self.old_layout == Layout::PRESENT_SRC_KHR
                    || self.new_layout == Layout::PRESENT_SRC_KHR
            }
            fn adjust(&mut self) {
                self.old_layout = substitute(self.old_layout);
                self.new_layout = substitute(self.new_layout);
            }
        }
    };
}
barrier!(ImageMemoryBarrier);
barrier!(ImageMemoryBarrier2);
barrier!(HostImageLayoutTransitionInfoEXT);

fn copy<T: Copy>(input: &[T]) -> Result<Vec<T>, Status> {
    let mut owned = Vec::new();
    owned.try_reserve_exact(input.len()).map_err(|_| OOM)?;
    owned.extend_from_slice(input);
    Ok(owned)
}

impl Layouts {
    pub fn active(&self) -> bool {
        self.active.load(Acquire)
    }

    #[cfg(feature = "layer-probe")]
    pub(crate) fn usage(&self, image: vk::Image) -> Result<Option<vk::ImageUsageFlags>, Status> {
        if !self.active() {
            return Ok(None);
        }
        Ok(self
            .images
            .read()
            .map_err(|_| Status::ERROR_UNKNOWN)?
            .get(&image)
            .copied())
    }

    pub fn track(self: &Arc<Self>, handles: &[vk::Image]) -> Result<Registration, Status> {
        self.track_with_usage(handles, vk::ImageUsageFlags::empty())
    }

    pub(crate) fn track_with_usage(
        self: &Arc<Self>,
        handles: &[vk::Image],
        usage: vk::ImageUsageFlags,
    ) -> Result<Registration, Status> {
        if handles.is_empty() || handles.len() > 8 {
            return Err(INVALID);
        }
        let mut images = self.images.write().map_err(|_| Status::ERROR_UNKNOWN)?;
        for (i, h) in handles.iter().enumerate() {
            if *h == vk::Image::null() || handles[..i].contains(h) || images.contains_key(h) {
                return Err(INVALID);
            }
        }
        let owned = copy(handles)?;
        images.try_reserve(handles.len()).map_err(|_| OOM)?;
        images.extend(handles.iter().map(|&image| (image, usage)));
        self.active.store(true, Release);
        Ok(Registration {
            owner: self.clone(),
            images: owned,
        })
    }

    fn translated<B: Barrier, R>(
        &self,
        input: &[B],
        call: impl FnOnce(&[B]) -> R,
    ) -> Result<R, Status> {
        if !self.active.load(Acquire) {
            return Ok(call(input));
        }
        let Some(start) = input.iter().position(Barrier::present) else {
            return Ok(call(input));
        };
        let images = self.images.read().map_err(|_| Status::ERROR_UNKNOWN)?;
        let needs = |b: &B| b.present() && images.contains_key(&b.image());
        let Some(first) = input[start..].iter().position(needs) else {
            drop(images);
            return Ok(call(input));
        };
        let mut local;
        let mut spill;
        let adjusted = if input.len() <= INLINE {
            local = [input[0]; INLINE];
            local[..input.len()].copy_from_slice(input);
            &mut local[..input.len()]
        } else {
            spill = copy(input)?;
            &mut spill[..]
        };
        let first = start + first;
        adjusted[first].adjust();
        for barrier in &mut adjusted[first + 1..] {
            if needs(barrier) {
                barrier.adjust();
            }
        }
        drop(images);
        Ok(call(adjusted))
    }

    pub fn barriers<'a, R>(
        &self,
        input: &[vk::ImageMemoryBarrier<'a>],
        call: impl FnOnce(&[vk::ImageMemoryBarrier<'a>]) -> R,
    ) -> Result<R, Status> {
        self.translated(input, call)
    }

    pub fn transitions<'a>(
        &self,
        input: &[vk::HostImageLayoutTransitionInfoEXT<'a>],
        call: impl FnOnce(&[vk::HostImageLayoutTransitionInfoEXT<'a>]) -> Status,
    ) -> Status {
        self.translated(input, call).unwrap_or_else(|e| e)
    }

    /// # Safety
    /// Every nonempty image array must remain readable through the call.
    /// The callback must not retain temporary pointers.
    pub unsafe fn dependencies<'a, R>(
        &self,
        input: &[vk::DependencyInfo<'a>],
        call: impl FnOnce(&[vk::DependencyInfo<'_>]) -> R,
    ) -> Result<R, Status> {
        if !self.active.load(Acquire) {
            return Ok(call(input));
        }
        let mut adjusted = Vec::new();
        let mut storage = Vec::new();
        for (i, info) in input.iter().enumerate() {
            if info.image_memory_barrier_count == 0 {
                continue;
            }
            if info.p_image_memory_barriers.is_null() {
                return Err(INVALID);
            }
            // SAFETY: the caller supplies the full dependency list.
            let images = unsafe {
                slice::from_raw_parts(
                    info.p_image_memory_barriers,
                    info.image_memory_barrier_count as usize,
                )
            };
            if input.len() == 1 {
                return self.translated(images, |changed| {
                    if changed.as_ptr() == images.as_ptr() {
                        call(input)
                    } else {
                        call(&[info.image_memory_barriers(changed)])
                    }
                });
            }
            self.translated(images, |changed| -> Result<(), Status> {
                if changed.as_ptr() != images.as_ptr() {
                    if adjusted.is_empty() {
                        adjusted = copy(input)?;
                    }
                    storage.try_reserve(1).map_err(|_| OOM)?;
                    let held = copy(changed)?;
                    // Moving a Vec does not move its heap allocation.
                    adjusted[i].p_image_memory_barriers = held.as_ptr();
                    storage.push(held);
                }
                Ok(())
            })??;
        }
        Ok(call(if adjusted.is_empty() {
            input
        } else {
            &adjusted
        }))
    }

    /// Remember a failure in a void recording command until vkEndCommandBuffer.
    pub fn fail(&self, buffer: vk::CommandBuffer, status: Status) {
        let mut errors = self.errors.lock().unwrap_or_else(|e| e.into_inner());
        if !errors.contains_key(&buffer) && errors.try_reserve(1).is_err() {
            self.lost.store(true, Release);
            return;
        }
        errors.entry(buffer).or_insert(status);
        self.pending.store(true, Release);
    }

    /// Also call at begin with SUCCESS to discard an abandoned recording.
    pub fn finish(&self, buffer: vk::CommandBuffer, lower: Status) -> Status {
        if self.lost.load(Acquire) {
            return if lower == Status::SUCCESS { OOM } else { lower };
        }
        if !self.pending.load(Acquire) {
            return lower;
        }
        let mut errors = self.errors.lock().unwrap_or_else(|e| e.into_inner());
        let error = errors.remove(&buffer);
        self.pending.store(!errors.is_empty(), Release);
        if lower != Status::SUCCESS {
            return lower;
        }
        error.unwrap_or(lower)
    }
}
