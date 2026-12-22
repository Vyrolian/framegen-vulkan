// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
use super::{attachments, Description, Result, FAILED, OOM};
use ash::vk::{self, Result as Status};
use std::{
    collections::HashMap,
    hash::Hash,
    ptr,
    sync::{Arc, RwLock},
};

// Ordered attachment indices. The common case never allocates at begin.
#[derive(Default)]
pub(super) struct Indices {
    local: [u32; 8],
    used: usize,
    spill: Vec<u32>,
}

impl Indices {
    pub(super) fn push(&mut self, index: u32) -> Result<()> {
        if self.used < self.local.len() {
            self.local[self.used] = index;
        } else {
            if self.spill.is_empty() {
                self.spill.try_reserve(self.used + 1).map_err(|_| OOM)?;
                self.spill.extend_from_slice(&self.local);
            }
            self.spill.try_reserve(1).map_err(|_| OOM)?;
            self.spill.push(index);
        }
        self.used += 1;
        Ok(())
    }

    pub(super) fn is_empty(&self) -> bool {
        self.used == 0
    }

    fn values(&self) -> &[u32] {
        if self.spill.is_empty() {
            &self.local[..self.used]
        } else {
            &self.spill
        }
    }

    fn matching(&self, mut has: impl FnMut(u32) -> bool) -> Result<Self> {
        let mut selected = Self::default();
        for &index in self.values() {
            if has(index) {
                selected.push(index)?;
            }
        }
        Ok(selected)
    }
}

// A driver can share a non-dispatchable handle across equivalent creates.
pub(super) struct Handles<K, V>(HashMap<K, (usize, V)>);
impl<K, V> Default for Handles<K, V> {
    fn default() -> Self {
        Self(HashMap::new())
    }
}
impl<K: Eq + Hash, V> Handles<K, V> {
    pub(super) fn add(&mut self, key: K, value: V) -> Result<()> {
        if let Some((refs, _)) = self.0.get_mut(&key) {
            *refs = refs.checked_add(1).ok_or(OOM)?;
        } else {
            self.0.try_reserve(1).map_err(|_| OOM)?;
            self.0.insert(key, (1, value));
        }
        Ok(())
    }

    fn get(&self, key: K) -> Option<&V> {
        self.0.get(&key).map(|(_, value)| value)
    }

    pub(super) fn remove(&mut self, key: K) -> Option<V> {
        let (refs, _) = self.0.get_mut(&key)?;
        *refs -= 1;
        if *refs != 0 {
            return None;
        }
        self.0.remove(&key).map(|(_, value)| value)
    }
}

#[derive(Default)]
pub(super) struct Objects {
    pub(super) views: Handles<vk::ImageView, ()>,
    pub(super) frames: Handles<vk::Framebuffer, Indices>,
    pub(super) passes: Handles<vk::RenderPass, Arc<Pass>>,
}

pub(in crate::layer::barrier) struct Store {
    device: vk::Device,
    objects: RwLock<Objects>,
}

impl Store {
    pub(in crate::layer::barrier) fn new(device: vk::Device) -> Self {
        Self {
            device,
            objects: RwLock::default(),
        }
    }

    pub(super) fn write(&self, f: impl FnOnce(&mut Objects) -> Result<()>) -> Result<()> {
        let mut table = self.objects.write().map_err(|_| FAILED)?;
        f(&mut table)
    }

    pub(super) fn remove<T>(&self, f: impl FnOnce(&mut Objects) -> T) -> T {
        let mut table = self.objects.write().unwrap_or_else(|e| e.into_inner());
        f(&mut table)
    }

    pub(super) fn frame(&self, views: &[vk::ImageView]) -> Result<Option<Indices>> {
        let table = self.objects.read().map_err(|_| FAILED)?;
        let mut indices = Indices::default();
        for (index, &view) in views.iter().enumerate() {
            if table.views.get(view).is_some() {
                indices.push(index as u32)?;
            }
        }
        Ok((!indices.is_empty()).then_some(indices))
    }

    pub(super) unsafe fn select(
        &self,
        info: &vk::RenderPassBeginInfo<'_>,
        destroy: vk::PFN_vkDestroyRenderPass,
    ) -> Result<Option<vk::RenderPass>> {
        let (pass, indices) = {
            let table = self.objects.read().map_err(|_| FAILED)?;
            let Some(pass) = table.passes.get(info.render_pass) else {
                return Ok(None);
            };
            let indices = if let Some(frame) = table.frames.get(info.framebuffer) {
                pass.present
                    .matching(|i| frame.values().binary_search(&i).is_ok())?
            } else {
                // SAFETY: the begin chain and its actual attachments are live.
                let Some(views) = (unsafe { attachments(info.p_next) }) else {
                    return Ok(None);
                };
                pass.present.matching(|i| {
                    views
                        .get(i as usize)
                        .is_some_and(|&view| table.views.get(view).is_some())
                })?
            };
            if indices.is_empty() {
                return Ok(None);
            }
            (Arc::clone(pass), indices)
        };
        // SAFETY: a live pass and matching device are retained across the call.
        unsafe {
            pass.resolve(self.device, indices.values(), destroy)
                .map(Some)
        }
    }
}

struct Variant {
    device: vk::Device,
    pass: vk::RenderPass,
    destroy: vk::PFN_vkDestroyRenderPass,
}

impl Drop for Variant {
    fn drop(&mut self) {
        // SAFETY: variants are created with no allocator. The application
        // synchronizes pass destruction with all uses, including recordings.
        unsafe { (self.destroy)(self.device, self.pass, ptr::null()) }
    }
}

pub(super) struct Pass {
    present: Indices,
    description: Option<Description>,
    variants: RwLock<HashMap<Vec<u32>, Variant>>,
}

impl Pass {
    pub(super) fn new(present: Indices, description: Option<Description>) -> Self {
        Self {
            present,
            description,
            variants: RwLock::default(),
        }
    }

    unsafe fn resolve(
        &self,
        device: vk::Device,
        indices: &[u32],
        destroy: vk::PFN_vkDestroyRenderPass,
    ) -> Result<vk::RenderPass> {
        if let Some(hit) = self.variants.read().map_err(|_| FAILED)?.get(indices) {
            return Ok(hit.pass);
        }
        let source = self
            .description
            .as_ref()
            .ok_or(Status::ERROR_FEATURE_NOT_PRESENT)?;
        let mut key = Vec::new();
        key.try_reserve_exact(indices.len()).map_err(|_| OOM)?;
        key.extend_from_slice(indices);
        // SAFETY: device and selected attachments belong to this pass.
        let pass = unsafe { source.create(device, indices)? };
        let candidate = Variant {
            device,
            pass,
            destroy,
        };
        // A concurrent recorder may have won. Release our candidate after
        // the lock, including when the cache could not grow.
        let mut variants = self.variants.write().map_err(|_| FAILED)?;
        if let Some(hit) = variants.get(indices) {
            return Ok(hit.pass);
        }
        variants.try_reserve(1).map_err(|_| OOM)?;
        variants.insert(key, candidate);
        Ok(pass)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ash::vk::{Handle, ImageLayout as Layout};
    use std::{
        cell::Cell,
        slice,
        sync::{
            atomic::{AtomicUsize, Ordering::Relaxed},
            Barrier,
        },
    };

    thread_local! {
        static CREATES: Cell<usize> = const { Cell::new(0) };
        static DESTROYS: Cell<usize> = const { Cell::new(0) };
    }

    unsafe extern "system" fn capture(
        _: vk::Device,
        info: *const vk::RenderPassCreateInfo<'_>,
        alloc: *const vk::AllocationCallbacks<'_>,
        output: *mut vk::RenderPass,
    ) -> Status {
        if !alloc.is_null() {
            return FAILED;
        }
        // SAFETY: the variant supplies a live descriptor and writable output.
        unsafe {
            let input = &*info;
            let attachments =
                slice::from_raw_parts(input.p_attachments, input.attachment_count as usize);
            let mut mask = 0;
            for (i, item) in attachments.iter().enumerate() {
                if item.final_layout == Layout::GENERAL {
                    mask |= 1 << i;
                } else if item.final_layout != Layout::PRESENT_SRC_KHR {
                    return FAILED;
                }
            }
            CREATES.set(CREATES.get() + 1);
            *output = vk::RenderPass::from_raw(mask);
        }
        Status::SUCCESS
    }
    unsafe extern "system" fn destroy(
        _: vk::Device,
        _: vk::RenderPass,
        alloc: *const vk::AllocationCallbacks<'_>,
    ) {
        if alloc.is_null() {
            DESTROYS.set(DESTROYS.get() + 1);
        }
    }

    fn pass(create: vk::PFN_vkCreateRenderPass) -> Pass {
        let attachments =
            [vk::AttachmentDescription::default().final_layout(Layout::PRESENT_SRC_KHR); 12];
        let subpasses = [vk::SubpassDescription::default()];
        let info = vk::RenderPassCreateInfo::default()
            .attachments(&attachments)
            .subpasses(&subpasses);
        let mut indices = Indices::default();
        for i in 0..12 {
            indices.push(i).unwrap();
        }
        // SAFETY: the arrays are live through capture.
        let description = unsafe { Description::legacy(&info, create) }.unwrap();
        Pass::new(indices, Some(description))
    }

    #[test]
    fn select_by_actual_views_reuse_only_equal_subsets_and_count_aliases() {
        CREATES.set(0);
        DESTROYS.set(0);
        let store = Store::new(vk::Device::null());
        let private = vk::ImageView::from_raw(1);
        let native = vk::ImageView::from_raw(2);
        let frame = vk::Framebuffer::from_raw(3);
        let handle = vk::RenderPass::from_raw(4);
        store
            .write(|table| {
                table.views.add(private, ())?;
                table.views.add(private, ())?;
                table.passes.add(handle, Arc::new(pass(capture)))?;
                table.passes.add(handle, Arc::new(pass(capture)))
            })
            .unwrap();
        store.remove(|table| table.views.remove(private));
        let mut views = [private; 12];
        views[1] = native;
        let indices = store.frame(&views).unwrap().unwrap();
        store
            .write(|table| table.frames.add(frame, indices))
            .unwrap();
        let begin = vk::RenderPassBeginInfo::default().render_pass(handle);
        // SAFETY: every selection uses only test-owned storage and mock commands.
        let select = |info: &vk::RenderPassBeginInfo<'_>| unsafe {
            store.select(info, destroy).unwrap().map(|p| p.as_raw())
        };
        assert_eq!(select(&begin), None);
        assert_eq!(select(&begin.framebuffer(frame)), Some(0xffd));
        let dynamic = |values: &[vk::ImageView]| {
            let mut binding = vk::RenderPassAttachmentBeginInfo::default().attachments(values);
            select(&begin.push_next(&mut binding))
        };
        assert_eq!(dynamic(&views), Some(0xffd));
        assert_eq!(dynamic(&[native; 12]), None);
        views.fill(native);
        views[9] = private;
        assert_eq!(dynamic(&views), Some(1 << 9));
        assert_eq!(CREATES.get(), 2);
        store.remove(|table| table.frames.remove(frame));
        store.remove(|table| table.views.remove(private));
        assert_eq!(dynamic(&views), None);
        assert_eq!(select(&begin.framebuffer(frame)), None);
        store.remove(|table| table.passes.remove(handle));
        assert_eq!(DESTROYS.get(), 0);
        store.remove(|table| table.passes.remove(handle));
        assert_eq!(DESTROYS.get(), 2);
    }

    #[test]
    fn unsupported_description_affects_only_private_presentation_attachments() {
        let store = Store::new(vk::Device::null());
        let frame = vk::Framebuffer::from_raw(1);
        let handle = vk::RenderPass::from_raw(2);
        let mut present = Indices::default();
        present.push(1).unwrap();
        store
            .write(|table| table.passes.add(handle, Arc::new(Pass::new(present, None))))
            .unwrap();
        let info = vk::RenderPassBeginInfo::default()
            .render_pass(handle)
            .framebuffer(frame);
        for index in [0, 1] {
            let mut private = Indices::default();
            private.push(index).unwrap();
            store
                .write(|table| table.frames.add(frame, private))
                .unwrap();
            // SAFETY: mock handles, no driver calls required.
            let got = unsafe { store.select(&info, destroy) };
            assert_eq!(
                got,
                if index == 0 {
                    Ok(None)
                } else {
                    Err(Status::ERROR_FEATURE_NOT_PRESENT)
                }
            );
            store.remove(|table| table.frames.remove(frame));
        }
    }

    #[test]
    fn concurrent_first_recordings_keep_one_variant_and_release_the_loser() {
        static ARRIVE: Barrier = Barrier::new(2);
        static CREATED: AtomicUsize = AtomicUsize::new(0);
        static FREED: AtomicUsize = AtomicUsize::new(0);
        unsafe extern "system" fn create(
            _: vk::Device,
            _: *const vk::RenderPassCreateInfo<'_>,
            _: *const vk::AllocationCallbacks<'_>,
            out: *mut vk::RenderPass,
        ) -> Status {
            let index = CREATED.fetch_add(1, Relaxed);
            ARRIVE.wait();
            // SAFETY: valid output slot supplied by the variant builder.
            unsafe { *out = vk::RenderPass::from_raw(1 + index as u64) };
            Status::SUCCESS
        }
        unsafe extern "system" fn release(
            _: vk::Device,
            _: vk::RenderPass,
            _: *const vk::AllocationCallbacks<'_>,
        ) {
            FREED.fetch_add(1, Relaxed);
        }
        let pass = pass(create);
        // SAFETY: both callbacks operate on test handles only.
        let record = || unsafe { pass.resolve(vk::Device::null(), &[0], release).unwrap() };
        std::thread::scope(|s| {
            let other = s.spawn(record);
            assert_eq!(record(), other.join().unwrap());
        });
        assert_eq!(CREATED.load(Relaxed), 2);
        assert_eq!(FREED.load(Relaxed), 1);
        drop(pass);
        assert_eq!(FREED.load(Relaxed), 2);
    }
}
