// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Immutable render pass inputs for lazy, framebuffer-specific variants.
use ash::vk::{self, ImageLayout as Layout, Result as Status, StructureType as Tag};
use std::{
    ffi::c_void,
    mem::{align_of, size_of, MaybeUninit},
    ptr,
};

type Result<T> = std::result::Result<T, Status>;
type Header = vk::BaseInStructure<'static>;
const OOM: Status = Status::ERROR_OUT_OF_HOST_MEMORY;
const INVALID: Status = Status::ERROR_VALIDATION_FAILED_EXT;

// Scalar-only extensions added after ash 0.38. Layouts and tags match
// Vulkan-Headers v1.4.365. Tile shading has flags followed by VkExtent2D.
const ACCESS_3: Tag = Tag::from_raw(1_000_574_002);
const TILE_SIZE: Tag = Tag::from_raw(1_000_547_004);
const TILE_SHADING: Tag = Tag::from_raw(1_000_309_002);
const EXTERNAL_OHOS: Tag = Tag::from_raw(1_000_452_005);

#[repr(C)]
#[derive(Clone, Copy)]
struct Extension<T> {
    header: Header,
    payload: T,
}

// Each allocation has a stable address even when the list grows. Copy as
// uninitialized storage to preserve C padding. All copied types are plain
// Vulkan values, and the completed graph only contains links into this store.
#[derive(Default)]
struct Storage(Vec<Vec<MaybeUninit<u64>>>);

impl Storage {
    unsafe fn copy<T: Copy>(&mut self, source: *const T, count: u32) -> Result<*mut T> {
        if count == 0 || source.is_null() {
            return Ok(ptr::null_mut());
        }
        const { assert!(align_of::<T>() <= align_of::<u64>()) };
        let bytes = size_of::<T>().checked_mul(count as usize).ok_or(OOM)?;
        let words = bytes.div_ceil(size_of::<u64>());
        self.0.try_reserve(1).map_err(|_| OOM)?;
        let mut block = Vec::<MaybeUninit<u64>>::new();
        block.try_reserve_exact(words).map_err(|_| OOM)?;
        block.resize_with(words, MaybeUninit::uninit);
        let out = block.as_mut_ptr().cast::<T>();
        // SAFETY: the caller provides count readable values. This fresh
        // allocation has the required alignment and at least that many bytes.
        unsafe { ptr::copy_nonoverlapping(source, out, count as usize) };
        self.0.push(block);
        Ok(out)
    }

    unsafe fn chained<T: vk::TaggedStructure + Copy>(
        &mut self,
        source: *const T,
        count: u32,
    ) -> Result<*mut T> {
        // SAFETY: all arrays passed here have a Vulkan header on every element.
        unsafe {
            let out = self.copy(source, count)?;
            if !out.is_null() {
                for i in 0..count as usize {
                    let node = out.add(i).cast::<Header>();
                    (*node).p_next = self.chain((*node).p_next.cast())?.cast();
                }
            }
            Ok(out)
        }
    }

    unsafe fn chain(&mut self, source: *const c_void) -> Result<*const c_void> {
        if source.is_null() {
            return Ok(ptr::null());
        }
        // SAFETY: only read the common header before checking the tag. Copy
        // each node into separate storage and replace all nested pointers.
        unsafe {
            let header = &*source.cast::<Header>();
            let copy: *mut Header = match header.s_type {
                Tag::RENDER_PASS_CREATION_FEEDBACK_CREATE_INFO_EXT
                | Tag::RENDER_PASS_SUBPASS_FEEDBACK_CREATE_INFO_EXT => {
                    // Output buffers belong solely to the original creation.
                    return self.chain(header.p_next.cast());
                }
                Tag::RENDER_PASS_MULTIVIEW_CREATE_INFO => {
                    let n = self.copy(source.cast::<vk::RenderPassMultiviewCreateInfo<'_>>(), 1)?;
                    (*n).p_view_masks = self.copy((*n).p_view_masks, (*n).subpass_count)?;
                    (*n).p_view_offsets = self.copy((*n).p_view_offsets, (*n).dependency_count)?;
                    (*n).p_correlation_masks =
                        self.copy((*n).p_correlation_masks, (*n).correlation_mask_count)?;
                    n.cast()
                }
                Tag::RENDER_PASS_INPUT_ATTACHMENT_ASPECT_CREATE_INFO => {
                    let n = self.copy(
                        source.cast::<vk::RenderPassInputAttachmentAspectCreateInfo<'_>>(),
                        1,
                    )?;
                    (*n).p_aspect_references =
                        self.copy((*n).p_aspect_references, (*n).aspect_reference_count)?;
                    n.cast()
                }
                Tag::SUBPASS_DESCRIPTION_DEPTH_STENCIL_RESOLVE => {
                    let n = self.copy(
                        source.cast::<vk::SubpassDescriptionDepthStencilResolve<'_>>(),
                        1,
                    )?;
                    (*n).p_depth_stencil_resolve_attachment =
                        self.chained((*n).p_depth_stencil_resolve_attachment, 1)?;
                    n.cast()
                }
                Tag::FRAGMENT_SHADING_RATE_ATTACHMENT_INFO_KHR => {
                    let n = self.copy(
                        source.cast::<vk::FragmentShadingRateAttachmentInfoKHR<'_>>(),
                        1,
                    )?;
                    (*n).p_fragment_shading_rate_attachment =
                        self.chained((*n).p_fragment_shading_rate_attachment, 1)?;
                    n.cast()
                }
                Tag::RENDER_PASS_FRAGMENT_DENSITY_MAP_CREATE_INFO_EXT => self
                    .copy(
                        source.cast::<vk::RenderPassFragmentDensityMapCreateInfoEXT<'_>>(),
                        1,
                    )?
                    .cast(),
                Tag::ATTACHMENT_REFERENCE_STENCIL_LAYOUT => self
                    .copy(source.cast::<vk::AttachmentReferenceStencilLayout<'_>>(), 1)?
                    .cast(),
                Tag::ATTACHMENT_DESCRIPTION_STENCIL_LAYOUT => self
                    .copy(
                        source.cast::<vk::AttachmentDescriptionStencilLayout<'_>>(),
                        1,
                    )?
                    .cast(),
                Tag::MEMORY_BARRIER_2 => self
                    .copy(source.cast::<vk::MemoryBarrier2<'_>>(), 1)?
                    .cast(),
                Tag::MULTISAMPLED_RENDER_TO_SINGLE_SAMPLED_INFO_EXT => self
                    .copy(
                        source.cast::<vk::MultisampledRenderToSingleSampledInfoEXT<'_>>(),
                        1,
                    )?
                    .cast(),
                Tag::RENDER_PASS_CREATION_CONTROL_EXT => self
                    .copy(source.cast::<vk::RenderPassCreationControlEXT<'_>>(), 1)?
                    .cast(),
                ACCESS_3 => self.copy(source.cast::<Extension<[u64; 2]>>(), 1)?.cast(),
                TILE_SHADING => self.copy(source.cast::<Extension<[u32; 3]>>(), 1)?.cast(),
                TILE_SIZE | EXTERNAL_OHOS | Tag::EXTERNAL_FORMAT_ANDROID => {
                    self.copy(source.cast::<Extension<u64>>(), 1)?.cast()
                }
                _ => return Err(Status::ERROR_FEATURE_NOT_PRESENT),
            };
            (*copy).p_next = self.chain(header.p_next.cast())?.cast();
            Ok(copy.cast())
        }
    }
}

enum Input {
    Legacy(
        vk::RenderPassCreateInfo<'static>,
        vk::PFN_vkCreateRenderPass,
    ),
    Modern(
        vk::RenderPassCreateInfo2<'static>,
        vk::PFN_vkCreateRenderPass2,
    ),
}

pub(super) struct Description {
    input: Input,
    _storage: Storage,
}

// Both APIs use the same array counts. Only the modern API has pNext
// chains on attachments, dependencies, subpasses and attachment references.
macro_rules! capture {
    ($store:ident, $info:ident, $copy:ident) => {{
        $info.p_next = $store.chain($info.p_next)?;
        $info.p_attachments = $store.$copy($info.p_attachments, $info.attachment_count)?;
        $info.p_dependencies = $store.$copy($info.p_dependencies, $info.dependency_count)?;
        let subpasses = $store.$copy($info.p_subpasses, $info.subpass_count)?;
        if $info.subpass_count != 0 && subpasses.is_null() {
            return Err(INVALID);
        }
        $info.p_subpasses = subpasses;
        for i in 0..$info.subpass_count as usize {
            let sub = &mut *subpasses.add(i);
            sub.p_input_attachments =
                $store.$copy(sub.p_input_attachments, sub.input_attachment_count)?;
            sub.p_color_attachments =
                $store.$copy(sub.p_color_attachments, sub.color_attachment_count)?;
            sub.p_resolve_attachments =
                $store.$copy(sub.p_resolve_attachments, sub.color_attachment_count)?;
            sub.p_depth_stencil_attachment = $store.$copy(sub.p_depth_stencil_attachment, 1)?;
            sub.p_preserve_attachments =
                $store.copy(sub.p_preserve_attachments, sub.preserve_attachment_count)?;
        }
    }};
}

impl Description {
    /// # Safety
    /// All arrays and extension chains must be valid through capture.
    pub(super) unsafe fn legacy(
        info: &vk::RenderPassCreateInfo<'_>,
        create: vk::PFN_vkCreateRenderPass,
    ) -> Result<Self> {
        let mut store = Storage::default();
        // SAFETY: erase the marker only on our private copy. Every borrowed
        // pointer is replaced before publishing the description.
        unsafe {
            let mut owned = ptr::from_ref(info)
                .cast::<vk::RenderPassCreateInfo<'static>>()
                .read();
            capture!(store, owned, copy);
            Ok(Self {
                input: Input::Legacy(owned, create),
                _storage: store,
            })
        }
    }

    /// # Safety
    /// All arrays and extension chains must be valid through capture.
    pub(super) unsafe fn modern(
        info: &vk::RenderPassCreateInfo2<'_>,
        create: vk::PFN_vkCreateRenderPass2,
    ) -> Result<Self> {
        let mut store = Storage::default();
        // SAFETY: as for legacy, including the modern correlation masks.
        unsafe {
            let mut owned = ptr::from_ref(info)
                .cast::<vk::RenderPassCreateInfo2<'static>>()
                .read();
            capture!(store, owned, chained);
            owned.p_correlated_view_masks = store.copy(
                owned.p_correlated_view_masks,
                owned.correlated_view_mask_count,
            )?;
            Ok(Self {
                input: Input::Modern(owned, create),
                _storage: store,
            })
        }
    }

    /// # Safety
    /// Use the original live device and destroy the returned pass with a null allocator.
    pub(super) unsafe fn create(
        &self,
        device: vk::Device,
        indices: &[u32],
    ) -> Result<vk::RenderPass> {
        let mut pass = vk::RenderPass::null();
        macro_rules! variant {
            ($source:ident, $create:ident) => {{
                let mut info = *$source;
                let mut attachments = Vec::new();
                attachments
                    .try_reserve_exact(info.attachment_count as usize)
                    .map_err(|_| OOM)?;
                attachments
                    .extend_from_slice(super::array(info.p_attachments, info.attachment_count));
                for &index in indices {
                    let a = attachments.get_mut(index as usize).ok_or(INVALID)?;
                    if a.initial_layout == Layout::PRESENT_SRC_KHR {
                        a.initial_layout = Layout::GENERAL;
                    }
                    if a.final_layout == Layout::PRESENT_SRC_KHR {
                        a.final_layout = Layout::GENERAL;
                    }
                }
                if !attachments.is_empty() {
                    info.p_attachments = attachments.as_ptr();
                }
                $create(device, &info, ptr::null(), &mut pass).result()?;
            }};
        }
        // SAFETY: storage remains immutable for all simultaneous variant
        // requests. Only this call's temporary attachment array is edited.
        unsafe {
            match &self.input {
                Input::Legacy(info, create) => variant!(info, create),
                Input::Modern(info, create) => variant!(info, create),
            }
        }
        if pass == vk::RenderPass::null() {
            return Err(Status::ERROR_INITIALIZATION_FAILED);
        }
        Ok(pass)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ash::vk::Handle;

    unsafe extern "system" fn legacy(
        _: vk::Device,
        info: *const vk::RenderPassCreateInfo<'_>,
        alloc: *const vk::AllocationCallbacks<'_>,
        pass: *mut vk::RenderPass,
    ) -> Status {
        // SAFETY: the fixture supplies two attachments and one multiview subpass.
        unsafe {
            let info = &*info;
            let first = &*info.p_attachments;
            let second = &*info.p_attachments.add(1);
            let sub = &*info.p_subpasses;
            let views = &*info.p_next.cast::<vk::RenderPassMultiviewCreateInfo<'_>>();
            if !alloc.is_null()
                || first.final_layout != Layout::COLOR_ATTACHMENT_OPTIMAL
                || second.initial_layout != Layout::UNDEFINED
                || (*sub.p_color_attachments).attachment != 1
                || !sub.p_resolve_attachments.is_null()
                || *sub.p_preserve_attachments != 0
                || *views.p_view_masks != 3
                || *views.p_correlation_masks != 2
            {
                return INVALID;
            }
            let result = match (first.initial_layout, second.final_layout) {
                (Layout::GENERAL, Layout::PRESENT_SRC_KHR) => 1,
                (Layout::PRESENT_SRC_KHR, Layout::GENERAL) => 2,
                _ => return INVALID,
            };
            pass.write(vk::RenderPass::from_raw(result));
        }
        Status::SUCCESS
    }

    #[test]
    fn legacy_variants_use_owned_arrays_and_never_edit_each_other() {
        fn shared<T: Send + Sync + 'static>() {}
        shared::<Description>();
        let mut attachments = [
            vk::AttachmentDescription::default()
                .initial_layout(Layout::PRESENT_SRC_KHR)
                .final_layout(Layout::COLOR_ATTACHMENT_OPTIMAL),
            vk::AttachmentDescription::default().final_layout(Layout::PRESENT_SRC_KHR),
        ];
        let mut colors = [vk::AttachmentReference::default().attachment(1)];
        let mut masks = [3];
        let mut views = vk::RenderPassMultiviewCreateInfo::default()
            .view_masks(&masks)
            .correlation_masks(&[2]);
        let subpasses = [vk::SubpassDescription::default()
            .color_attachments(&colors)
            .preserve_attachments(&[0])];
        let info = vk::RenderPassCreateInfo::default()
            .attachments(&attachments)
            .subpasses(&subpasses)
            .push_next(&mut views);
        // SAFETY: the arrays and nested references are valid during capture.
        let description = unsafe { Description::legacy(&info, legacy) }.unwrap();
        attachments.fill(Default::default());
        colors.fill(Default::default());
        masks.fill(0);
        // SAFETY: the fake creation function accepts a null device.
        unsafe {
            for index in [0, 1] {
                let pass = description.create(vk::Device::null(), &[index]).unwrap();
                assert_eq!(pass.as_raw(), u64::from(index + 1));
            }
            assert_eq!(description.create(vk::Device::null(), &[2]), Err(INVALID));
        }
    }

    unsafe extern "system" fn modern(
        _: vk::Device,
        info: *const vk::RenderPassCreateInfo2<'_>,
        alloc: *const vk::AllocationCallbacks<'_>,
        _: *mut vk::RenderPass,
    ) -> Status {
        // SAFETY: the fixture supplies a modern pass with one attachment.
        unsafe {
            if alloc.is_null() && (*(*info).p_attachments).final_layout == Layout::GENERAL {
                return Status::ERROR_DEVICE_LOST;
            }
        }
        INVALID
    }

    #[test]
    fn modern_nested_chains_survive_capture_without_replaying_feedback() {
        let mut stencil =
            vk::AttachmentReferenceStencilLayout::default().stencil_layout(Layout::GENERAL);
        let mut reference = vk::AttachmentReference2::default()
            .attachment(1)
            .push_next(&mut stencil);
        let mut resolve = vk::SubpassDescriptionDepthStencilResolve::default()
            .depth_stencil_resolve_attachment(&reference);
        let mut feedback = vk::RenderPassSubpassFeedbackCreateInfoEXT::default();
        let subpasses = [vk::SubpassDescription2::default()
            .push_next(&mut resolve)
            .push_next(&mut feedback)];
        let mut output = vk::RenderPassCreationFeedbackCreateInfoEXT::default();
        let mut control = vk::RenderPassCreationControlEXT::default().disallow_merging(true);
        let mut barrier =
            vk::MemoryBarrier2::default().src_stage_mask(vk::PipelineStageFlags2::TRANSFER);
        let deps = [vk::SubpassDependency2::default().push_next(&mut barrier)];
        let attachments =
            [vk::AttachmentDescription2::default().final_layout(Layout::PRESENT_SRC_KHR)];
        let mut masks = [7];
        let info = vk::RenderPassCreateInfo2::default()
            .push_next(&mut control)
            .push_next(&mut output)
            .subpasses(&subpasses)
            .attachments(&attachments)
            .dependencies(&deps)
            .correlated_view_masks(&masks);
        // SAFETY: all arrays and extension nodes live through capture.
        let description = unsafe { Description::modern(&info, modern) }.unwrap();
        masks.fill(0);
        reference.attachment = 0;
        let Input::Modern(owned, _) = &description.input else {
            unreachable!()
        };
        // SAFETY: inspect the captured chains by their known tags while the
        // description owns them. The fake creation function accepts a null device.
        unsafe {
            assert_eq!(*owned.p_correlated_view_masks, 7);
            let root = &*owned.p_next.cast::<Header>();
            assert_eq!(root.s_type, Tag::RENDER_PASS_CREATION_CONTROL_EXT);
            assert!(root.p_next.is_null());
            let next = (*owned.p_subpasses).p_next;
            assert_eq!(
                (*next.cast::<Header>()).s_type,
                Tag::SUBPASS_DESCRIPTION_DEPTH_STENCIL_RESOLVE
            );
            let copied = &*next.cast::<vk::SubpassDescriptionDepthStencilResolve<'_>>();
            let attachment = &*copied.p_depth_stencil_resolve_attachment;
            assert_ne!(attachment.attachment, reference.attachment);
            assert_eq!(attachment.attachment, 1);
            assert_ne!(attachment.p_next, reference.p_next);
            let layout = &*attachment
                .p_next
                .cast::<vk::AttachmentReferenceStencilLayout<'_>>();
            assert_eq!(layout.stencil_layout, Layout::GENERAL);
            let memory = &*(*owned.p_dependencies)
                .p_next
                .cast::<vk::MemoryBarrier2<'_>>();
            assert_eq!(memory.src_stage_mask, vk::PipelineStageFlags2::TRANSFER);
            assert_eq!(
                description.create(vk::Device::null(), &[0]),
                Err(Status::ERROR_DEVICE_LOST)
            );
        }
    }

    #[test]
    fn unknown_nested_reference_prevents_variant_capture() {
        let unknown = Header::default();
        let colors = [vk::AttachmentReference2 {
            p_next: ptr::from_ref(&unknown).cast(),
            ..Default::default()
        }];
        let subpasses = [vk::SubpassDescription2::default().color_attachments(&colors)];
        let info = vk::RenderPassCreateInfo2::default().subpasses(&subpasses);
        // SAFETY: the unsupported node has a readable header.
        let result = unsafe { Description::modern(&info, modern) };
        assert!(matches!(result, Err(Status::ERROR_FEATURE_NOT_PRESENT)));
    }
}
