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
    images: RwLock<HashMap<vk::Image, Image>>,
    errors: Mutex<HashMap<vk::CommandBuffer, Status>>,
    pending: AtomicBool,
    lost: AtomicBool,
}

#[derive(Clone, Copy)]
struct Image {
    usage: vk::ImageUsageFlags,
    concurrent: bool,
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
    fn indices(&self) -> Option<(u32, u32)> {
        None
    }
    fn adjust(&mut self, transfer: Option<Side>);
}

#[derive(Clone, Copy)]
enum Side {
    Local,
    Release,
    Acquire,
}

fn substitute(layout: Layout) -> Layout {
    if layout == Layout::PRESENT_SRC_KHR {
        Layout::GENERAL
    } else {
        layout
    }
}

macro_rules! barrier {
    ($kind:ident $(, $src:ident, $dst:ident $(, $src_stage:ident, $dst_stage:ident)?)?) => {
        impl Barrier for vk::$kind<'_> {
            fn image(&self) -> vk::Image {
                self.image
            }
            fn present(&self) -> bool {
                self.old_layout == Layout::PRESENT_SRC_KHR
                    || self.new_layout == Layout::PRESENT_SRC_KHR
            }
            $(
                fn indices(&self) -> Option<(u32, u32)> {
                    let pair = (self.$src, self.$dst);
                    (pair != (vk::QUEUE_FAMILY_IGNORED, vk::QUEUE_FAMILY_IGNORED)).then_some(pair)
                }
            )?
            fn adjust(&mut self, _transfer: Option<Side>) {
                $(
                    if let Some(side) = _transfer {
                        // A paired exclusive transfer specifies the transition
                        // twice. Execute it once on the releasing queue.
                        match side {
                            Side::Release => {
                                self.dst_access_mask = Default::default();
                                $(self.$dst_stage = Default::default();)?
                            }
                            Side::Acquire => {
                                self.old_layout = self.new_layout;
                                self.src_access_mask = Default::default();
                                $(self.$src_stage = Default::default();)?
                            }
                            Side::Local => {}
                        }
                        self.$src = vk::QUEUE_FAMILY_IGNORED;
                        self.$dst = vk::QUEUE_FAMILY_IGNORED;
                    }
                )?
                self.old_layout = substitute(self.old_layout);
                self.new_layout = substitute(self.new_layout);
            }
        }
    };
}
barrier!(
    ImageMemoryBarrier,
    src_queue_family_index,
    dst_queue_family_index
);
barrier!(
    ImageMemoryBarrier2,
    src_queue_family_index,
    dst_queue_family_index,
    src_stage_mask,
    dst_stage_mask
);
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

    pub(crate) fn usage(&self, image: vk::Image) -> Result<Option<vk::ImageUsageFlags>, Status> {
        if !self.active() {
            return Ok(None);
        }
        Ok(self
            .images
            .read()
            .map_err(|_| Status::ERROR_UNKNOWN)?
            .get(&image)
            .map(|image| image.usage))
    }

    pub fn track(self: &Arc<Self>, handles: &[vk::Image]) -> Result<Registration, Status> {
        self.track_with_usage(handles, vk::ImageUsageFlags::empty(), false)
    }

    pub(crate) fn track_with_usage(
        self: &Arc<Self>,
        handles: &[vk::Image],
        usage: vk::ImageUsageFlags,
        concurrent: bool,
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
        images.extend(
            handles
                .iter()
                .map(|&image| (image, Image { usage, concurrent })),
        );
        self.active.store(true, Release);
        Ok(Registration {
            owner: self.clone(),
            images: owned,
        })
    }

    fn translated<B: Barrier, R>(
        &self,
        input: &[B],
        family: &impl Fn() -> Option<u32>,
        call: impl FnOnce(&[B]) -> R,
    ) -> Result<R, Status> {
        if !self.active.load(Acquire) {
            return Ok(call(input));
        }
        let Some(start) = input
            .iter()
            .position(|b| b.present() || b.indices().is_some())
        else {
            return Ok(call(input));
        };
        let images = self.images.read().map_err(|_| Status::ERROR_UNKNOWN)?;
        let needs = |b: &B| {
            images
                .get(&b.image())
                .is_some_and(|image| b.present() || (image.concurrent && b.indices().is_some()))
        };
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
        for barrier in adjusted[first..].iter_mut().filter(|b| needs(b)) {
            let indices = barrier
                .indices()
                .filter(|_| images[&barrier.image()].concurrent);
            let side = match indices {
                None => None,
                Some((src, dst)) if src == dst => Some(Side::Local),
                Some((src, dst)) => match family() {
                    Some(f) if f == src => Some(Side::Release),
                    Some(f) if f == dst => Some(Side::Acquire),
                    _ => return Err(INVALID),
                },
            };
            barrier.adjust(side);
        }
        drop(images);
        Ok(call(adjusted))
    }

    pub fn barriers<'a, R>(
        &self,
        input: &[vk::ImageMemoryBarrier<'a>],
        call: impl FnOnce(&[vk::ImageMemoryBarrier<'a>]) -> R,
    ) -> Result<R, Status> {
        self.barriers_for(input, || None, call)
    }

    pub(crate) fn barriers_for<'a, R>(
        &self,
        input: &[vk::ImageMemoryBarrier<'a>],
        family: impl Fn() -> Option<u32>,
        call: impl FnOnce(&[vk::ImageMemoryBarrier<'a>]) -> R,
    ) -> Result<R, Status> {
        self.translated(input, &family, call)
    }

    pub fn transitions<'a>(
        &self,
        input: &[vk::HostImageLayoutTransitionInfoEXT<'a>],
        call: impl FnOnce(&[vk::HostImageLayoutTransitionInfoEXT<'a>]) -> Status,
    ) -> Status {
        self.translated(input, &|| None, call).unwrap_or_else(|e| e)
    }

    /// # Safety
    /// Every nonempty image array must remain readable through the call.
    /// The callback must not retain temporary pointers.
    pub unsafe fn dependencies<'a, R>(
        &self,
        input: &[vk::DependencyInfo<'a>],
        call: impl FnOnce(&[vk::DependencyInfo<'_>]) -> R,
    ) -> Result<R, Status> {
        // SAFETY: same arrays and lifetime as the caller.
        unsafe { self.dependencies_for(input, || None, call) }
    }

    pub(crate) unsafe fn dependencies_for<'a, R>(
        &self,
        input: &[vk::DependencyInfo<'a>],
        family: impl Fn() -> Option<u32>,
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
                return self.translated(images, &family, |changed| {
                    if changed.as_ptr() == images.as_ptr() {
                        call(input)
                    } else {
                        call(&[info.image_memory_barriers(changed)])
                    }
                });
            }
            self.translated(images, &family, |changed| -> Result<(), Status> {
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

#[cfg(test)]
mod tests {
    use super::*;
    use ash::vk::Handle;

    #[test]
    fn legacy_barriers_for_concurrent_sources_have_no_local_ownership_indices() {
        let layouts = Arc::new(Layouts::default());
        let image = vk::Image::from_raw(1);
        let _registration = layouts
            .track_with_usage(&[image], vk::ImageUsageFlags::TRANSFER_DST, true)
            .unwrap();
        let dst = Layout::TRANSFER_DST_OPTIMAL;
        let release = vk::ImageMemoryBarrier::default()
            .image(image)
            .old_layout(dst)
            .new_layout(Layout::PRESENT_SRC_KHR)
            .src_queue_family_index(1)
            .dst_queue_family_index(0)
            .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
            .dst_access_mask(vk::AccessFlags::MEMORY_READ);
        let local = release.new_layout(dst).src_queue_family_index(0);
        let other = release.image(vk::Image::from_raw(2));
        for family in [0, 1] {
            layouts
                .barriers_for(
                    &[local, release, other],
                    || Some(family),
                    |out| {
                        for b in &out[..2] {
                            assert_eq!(b.src_queue_family_index, vk::QUEUE_FAMILY_IGNORED);
                            assert_eq!(b.dst_queue_family_index, vk::QUEUE_FAMILY_IGNORED);
                        }
                        assert_eq!(
                            out[1].old_layout,
                            if family == 1 { dst } else { Layout::GENERAL }
                        );
                        assert_eq!(out[1].new_layout, Layout::GENERAL);
                        assert_eq!(out[1].src_access_mask.is_empty(), family == 0);
                        assert_eq!(out[1].dst_access_mask.is_empty(), family == 1);
                        assert_eq!(out[2].old_layout, dst);
                        assert_eq!(out[2].new_layout, Layout::PRESENT_SRC_KHR);
                        assert_eq!(out[2].src_queue_family_index, 1);
                    },
                )
                .unwrap();
        }
        assert_eq!(
            layouts.barriers(&[release], |_| unreachable!()),
            Err(INVALID)
        );
    }

    #[test]
    fn synchronization2_executes_a_paired_layout_transition_only_once() {
        let layouts = Arc::new(Layouts::default());
        let image = vk::Image::from_raw(1);
        let _registration = layouts
            .track_with_usage(&[image], vk::ImageUsageFlags::TRANSFER_DST, true)
            .unwrap();
        let barriers = [vk::ImageMemoryBarrier2::default()
            .image(image)
            .src_queue_family_index(1)
            .dst_queue_family_index(0)
            .src_stage_mask(vk::PipelineStageFlags2::TRANSFER)
            .dst_stage_mask(vk::PipelineStageFlags2::FRAGMENT_SHADER)
            .old_layout(Layout::TRANSFER_DST_OPTIMAL)
            .new_layout(Layout::GENERAL)];
        for family in [0, 1] {
            layouts
                .translated(&barriers, &|| Some(family), |out| {
                    assert_eq!(out[0].old_layout == Layout::GENERAL, family == 0);
                    assert_eq!(out[0].src_stage_mask.is_empty(), family == 0);
                    assert_eq!(out[0].dst_stage_mask.is_empty(), family == 1);
                    assert_eq!(out[0].dst_queue_family_index, vk::QUEUE_FAMILY_IGNORED);
                })
                .unwrap();
        }
    }
}
