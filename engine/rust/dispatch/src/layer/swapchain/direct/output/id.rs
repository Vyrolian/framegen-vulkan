// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Owned single-swapchain metadata. Modes take effect on the first output
//! and persist. The caller's ID and timing belong to the first output.
mod timings;
use ash::vk::{self, PresentModeKHR as Mode, Result as Status, StructureType as Tag};
use std::{
    ffi::c_void,
    ptr, slice,
    sync::atomic::{AtomicBool, Ordering::Relaxed},
};
pub(in crate::layer::swapchain::direct) use timings::Timing;

// Vulkan-Headers v1.4.365 gives VkPresentId2KHR the same C layout as
// VkPresentIdKHR. The pinned ash version only names the original tag.
const ID2: Tag = Tag::from_raw(1_000_479_001);

const UNSUPPORTED: Status = Status::ERROR_FEATURE_NOT_PRESENT;

/// Surface compatibility is a Vulkan creation requirement. Own the list so
/// no application pointers survive swapchain creation.
///
/// # Safety
/// Supply a readable creation chain and all declared mode entries.
pub(in crate::layer::swapchain::direct) unsafe fn declared_modes(
    app: &vk::SwapchainCreateInfoKHR<'_>,
) -> Result<Vec<Mode>, Status> {
    let mut modes = Vec::new();
    let mut next = app.p_next.cast::<vk::BaseInStructure<'_>>();
    let mut latency = false;
    let mut formats = false;
    // SAFETY: the original chain remains live through lower creation.
    unsafe {
        while let Some(header) = next.as_ref() {
            let node = next;
            next = header.p_next;
            match header.s_type {
                Tag::SWAPCHAIN_LATENCY_CREATE_INFO_NV if !latency => {
                    latency = true;
                    continue;
                }
                // Storage gives the same list to the application's images.
                Tag::IMAGE_FORMAT_LIST_CREATE_INFO if !formats => {
                    formats = true;
                    continue;
                }
                Tag::SWAPCHAIN_PRESENT_MODES_CREATE_INFO_EXT if modes.is_empty() => {}
                _ => return Err(UNSUPPORTED),
            }
            let list = &*node.cast::<vk::SwapchainPresentModesCreateInfoEXT<'_>>();
            if list.present_mode_count == 0 || list.p_present_modes.is_null() {
                return Err(UNSUPPORTED);
            }
            let declared =
                slice::from_raw_parts(list.p_present_modes, list.present_mode_count as usize);
            if !declared.contains(&app.present_mode) {
                return Err(UNSUPPORTED);
            }
            modes
                .try_reserve_exact(declared.len())
                .map_err(|_| Status::ERROR_OUT_OF_HOST_MEMORY)?;
            modes.extend_from_slice(declared);
        }
    }
    Ok(modes)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Id {
    tag: Tag,
    // Both versions permit a null array, distinct from an array containing zero.
    value: Option<u64>,
}

#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::layer::swapchain::direct) struct Metadata {
    id: Option<Id>,
    // Outer option tracks the node, inner option tracks a null array.
    timing: Option<Option<timings::Timing>>,
    fence: Option<vk::Fence>,
    mode: Option<Mode>,
    id_first: bool,
}

fn ignored(tag: Tag) {
    static REPORTED: AtomicBool = AtomicBool::new(false);
    if !REPORTED.swap(true, Relaxed) {
        log!("framegen-vulkan: ignoring presentation extension {tag:?}");
    }
}

impl Metadata {
    /// # Safety
    /// Supply a null pointer or a readable Vulkan presentation chain. A
    /// non-null extension array with count one must contain a readable entry.
    pub(in crate::layer::swapchain::direct) unsafe fn read(
        chain: *const c_void,
        modes: &[Mode],
        id2: bool,
    ) -> Result<Self, Status> {
        let mut result = Self::default();
        let mut next = chain.cast::<vk::BaseInStructure<'_>>();
        // SAFETY: validate each tag and count before accessing its array.
        // A known node may appear once. The rest only have a common header.
        unsafe {
            while let Some(header) = next.as_ref() {
                match header.s_type {
                    timings::ARRAY if result.timing.is_none() => {
                        result.timing = Some(timings::Timing::capture(next.cast())?);
                    }
                    Tag::SWAPCHAIN_PRESENT_FENCE_INFO_EXT if result.fence.is_none() => {
                        let node = &*next.cast::<vk::SwapchainPresentFenceInfoEXT<'_>>();
                        if node.swapchain_count != 1 || node.p_fences.is_null() {
                            return Err(UNSUPPORTED);
                        }
                        result.fence = Some(node.p_fences.read());
                    }
                    Tag::PRESENT_ID_KHR | ID2 if result.id.is_none() => {
                        let node = &*next.cast::<vk::PresentIdKHR<'_>>();
                        if node.swapchain_count != 1 || (node.s_type == ID2 && !id2) {
                            return Err(UNSUPPORTED);
                        }
                        result.id = Some(Id {
                            tag: node.s_type,
                            value: node.p_present_ids.as_ref().copied(),
                        });
                    }
                    Tag::SWAPCHAIN_PRESENT_MODE_INFO_EXT if result.mode.is_none() => {
                        let node = &*next.cast::<vk::SwapchainPresentModeInfoEXT<'_>>();
                        if node.swapchain_count != 1 || node.p_present_modes.is_null() {
                            return Err(UNSUPPORTED);
                        }
                        let mode = node.p_present_modes.read();
                        if !modes.contains(&mode) {
                            return Err(UNSUPPORTED);
                        }
                        result.mode = Some(mode);
                        result.id_first = result.id.is_some();
                    }
                    timings::ARRAY
                    | Tag::SWAPCHAIN_PRESENT_FENCE_INFO_EXT
                    | Tag::PRESENT_ID_KHR
                    | ID2
                    | Tag::SWAPCHAIN_PRESENT_MODE_INFO_EXT => return Err(UNSUPPORTED),
                    // The pNext rules require a layer to skip what it does
                    // not know. These requests describe the application's own
                    // image, such as its changed regions or frame boundary,
                    // and would be wrong for the images presented here.
                    other => ignored(other),
                }
                next = header.p_next;
            }
        }
        Ok(result)
    }

    pub(in crate::layer::swapchain::direct) fn take_fence(&mut self) -> vk::Fence {
        self.fence.take().unwrap_or_default()
    }

    pub(in crate::layer::swapchain::direct) fn timed(self) -> bool {
        self.timing.is_some()
    }

    /// The application chose when this frame is shown. A request without a
    /// target only wants a report.
    pub(in crate::layer::swapchain::direct) fn targeted(&self) -> bool {
        self.timing().is_some_and(|t| t.target != 0)
    }

    /// The application's non-zero present ID.
    pub(in crate::layer::swapchain::direct) fn id(&self) -> Option<u64> {
        self.id.as_ref()?.value.filter(|&id| id != 0)
    }
    pub(in crate::layer::swapchain::direct) fn identified(self) -> bool {
        self.id.is_some()
    }

    pub(in crate::layer::swapchain::direct) fn prefer_mailbox(&mut self) {
        self.mode = self.mode.map(super::super::mailbox::translate);
    }

    pub(in crate::layer::swapchain::direct) fn mode(self) -> Option<Mode> {
        self.mode
    }

    pub(in crate::layer::swapchain::direct) fn has_mode(self) -> bool {
        self.mode.is_some()
    }

    /// The part that one output of a batch carries.
    ///
    /// The ID goes with the first output. A game may wait for this frame to
    /// be shown before it starts the next one, as D3D12 games do with VSync.
    /// The real output is held back for even motion, so a wait for that one
    /// would slow the game, which lengthens the hold again. Timing is read
    /// back by ID and stays with it.
    pub(in crate::layer::swapchain::direct) fn output(self, index: usize) -> Self {
        Self {
            timing: self.timing.filter(|_| index == 0),
            fence: None,
            id: self.id.filter(|_| index == 0),
            mode: self.mode.filter(|_| index == 0),
            id_first: self.id_first,
        }
    }

    /// What the application asks for this present.
    pub(in crate::layer::swapchain::direct) fn timing(&self) -> Option<Timing> {
        self.timing.flatten()
    }

    /// The plan already accounts for the application's target.
    pub(in crate::layer::swapchain::direct) fn aim(&mut self, at: Option<Timing>) {
        self.timing = at.or(self.timing().map(Timing::report)).map(Some);
    }

    /// The chain and its array are valid only during the callback.
    pub(in crate::layer::swapchain::direct) fn with_chain<R>(
        &self,
        f: impl FnOnce(*const c_void) -> R,
    ) -> R {
        let mut mode = vk::SwapchainPresentModeInfoEXT::default();
        let mut id = vk::PresentIdKHR::default();
        let mut chain = ptr::null();
        if let Some(value) = &self.mode {
            mode = mode.present_modes(slice::from_ref(value));
            chain = ptr::from_ref(&mode).cast();
        }
        if let Some(value) = &self.id {
            id.s_type = value.tag;
            id.swapchain_count = 1;
            id.p_present_ids = value.value.as_ref().map_or(ptr::null(), ptr::from_ref);
            if self.mode.is_some() && !self.id_first {
                mode.p_next = ptr::from_ref(&id).cast();
                chain = ptr::from_ref(&mode).cast();
            } else {
                id.p_next = chain;
                chain = ptr::from_ref(&id).cast();
            }
        }
        match self.timing {
            Some(request) => timings::Timing::forward(request, chain, f),
            None => f(chain),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mailbox_mapping_only_changes_the_driver_mode_on_the_first_output() {
        for mode in [
            None,
            Some(Mode::IMMEDIATE),
            Some(Mode::FIFO),
            Some(Mode::MAILBOX),
            Some(Mode::FIFO_RELAXED),
        ] {
            let game = Metadata {
                mode,
                ..Default::default()
            };
            let mut first = game.output(0);
            let mut next = game.output(1);
            first.prefer_mailbox();
            next.prefer_mailbox();
            assert_eq!(game.mode(), mode);
            assert_eq!(
                first.mode(),
                if mode == Some(Mode::IMMEDIATE) {
                    Some(Mode::MAILBOX)
                } else {
                    mode
                }
            );
            assert_eq!(next.mode(), None);
        }
    }

    #[test]
    fn latency_and_modes_accept_either_order_once() {
        let modes = [Mode::FIFO];
        for first in [true, false] {
            let mut latency = vk::SwapchainLatencyCreateInfoNV::default().latency_mode_enable(true);
            let mut list = vk::SwapchainPresentModesCreateInfoEXT::default().present_modes(&modes);
            let app = vk::SwapchainCreateInfoKHR::default().present_mode(Mode::FIFO);
            let app = if first {
                app.push_next(&mut list).push_next(&mut latency)
            } else {
                app.push_next(&mut latency).push_next(&mut list)
            };
            // SAFETY: all nodes live through capture.
            assert_eq!(unsafe { declared_modes(&app) }.unwrap(), modes);
            let mut duplicate = vk::SwapchainLatencyCreateInfoNV::default();
            let app = app.push_next(&mut duplicate);
            // SAFETY: both latency nodes remain readable.
            assert_eq!(unsafe { declared_modes(&app) }, Err(UNSUPPORTED));
        }
    }

    #[test]
    fn one_view_format_list_is_accepted_next_to_the_modes() {
        let modes = [Mode::FIFO];
        let formats = [vk::Format::R8G8B8A8_UNORM, vk::Format::R8G8B8A8_SRGB];
        let mut list = vk::SwapchainPresentModesCreateInfoEXT::default().present_modes(&modes);
        let mut views = vk::ImageFormatListCreateInfo::default().view_formats(&formats);
        let mut second = views;
        let app = vk::SwapchainCreateInfoKHR::default()
            .present_mode(Mode::FIFO)
            .push_next(&mut views)
            .push_next(&mut list);
        // SAFETY: all nodes live through capture.
        assert_eq!(unsafe { declared_modes(&app) }.unwrap(), modes);
        let app = app.push_next(&mut second);
        // SAFETY: both format lists remain readable.
        assert_eq!(unsafe { declared_modes(&app) }, Err(UNSUPPORTED));
    }

    #[test]
    fn application_fence_is_taken_once_and_reaches_no_output() {
        use vk::Handle;
        let fences = [vk::Fence::from_raw(17)];
        let mut node = vk::SwapchainPresentFenceInfoEXT::default().fences(&fences);
        let read = |n: &vk::SwapchainPresentFenceInfoEXT<'_>| {
            // SAFETY: extension and array are live through capture.
            unsafe { Metadata::read(ptr::from_ref(n).cast(), &[], false) }
        };
        let mut metadata = read(&node).unwrap();
        metadata
            .output(1)
            .with_chain(|chain| assert!(chain.is_null()));
        assert_eq!(metadata.take_fence(), fences[0]);
        assert_eq!(metadata.take_fence(), vk::Fence::null());
        // A null entry asks for no signal.
        let null = [vk::Fence::null()];
        let empty = vk::SwapchainPresentFenceInfoEXT::default().fences(&null);
        assert_eq!(read(&empty).unwrap().take_fence(), vk::Fence::null());
        let duplicate = node;
        node.p_next = ptr::from_ref(&duplicate).cast();
        assert_eq!(read(&node), Err(UNSUPPORTED));
        node.p_next = ptr::null();
        node.p_fences = ptr::null();
        assert_eq!(read(&node), Err(UNSUPPORTED));
    }

    #[test]
    fn capture_keeps_both_tags_and_the_full_scalar_after_caller_reuse() {
        fn transferable<T: Copy + Send + Sync + 'static>() {}
        transferable::<Metadata>();
        for tag in [Tag::PRESENT_ID_KHR, ID2] {
            for expected in [0, u64::MAX] {
                let mut value = expected;
                let mut node = vk::PresentIdKHR {
                    s_type: tag,
                    swapchain_count: 1,
                    p_present_ids: &value,
                    ..Default::default()
                };
                // SAFETY: the supplied node and scalar are live through capture.
                let id = unsafe { Metadata::read(ptr::from_ref(&node).cast(), &[], true) }.unwrap();
                value = !expected;
                node.s_type = Tag::PRESENT_INFO_KHR;
                let forwarded = id.with_chain(|chain| {
                    // SAFETY: the reconstructed node and its scalar live in this callback.
                    let copy = unsafe { &*chain.cast::<vk::PresentIdKHR<'_>>() };
                    assert_ne!(copy.s_type, node.s_type);
                    assert_eq!(copy.s_type, tag);
                    assert!(copy.p_next.is_null());
                    assert_eq!(copy.swapchain_count, 1);
                    assert_ne!(copy.p_present_ids, ptr::from_ref(&value));
                    // SAFETY: the callback owns any non-null scalar for this call.
                    unsafe { copy.p_present_ids.as_ref().copied() }
                });
                assert_eq!(forwarded, Some(expected));
            }
        }
    }

    #[test]
    fn missing_chain_and_null_arrays_remain_distinct() {
        // SAFETY: null denotes absent metadata.
        let read = unsafe { Metadata::read(ptr::null(), &[], true) };
        assert_eq!(read, Ok(Metadata::default()));
        for tag in [Tag::PRESENT_ID_KHR, ID2] {
            let node = vk::PresentIdKHR {
                s_type: tag,
                swapchain_count: 1,
                ..Default::default()
            };
            // SAFETY: a null array is valid with either tag.
            let id = unsafe { Metadata::read(ptr::from_ref(&node).cast(), &[], true) }.unwrap();
            id.with_chain(|chain| {
                // SAFETY: the temporary node remains live during the callback.
                let copy = unsafe { &*chain.cast::<vk::PresentIdKHR<'_>>() };
                assert_eq!(copy.s_type, tag);
                assert_eq!(copy.swapchain_count, 1);
                assert!(copy.p_present_ids.is_null());
            });
        }
    }

    #[test]
    fn skips_unknown_headers_and_rejects_counts_other_than_one() {
        let region = vk::PresentRegionsKHR::default();
        let tail = ptr::from_ref(&region).cast();
        let rejected = Err(Status::ERROR_FEATURE_NOT_PRESENT);
        // SAFETY: only the common header of the unknown node is read.
        let read = unsafe { Metadata::read(tail, &[], true) };
        assert_eq!(read, Ok(Metadata::default()));
        for tag in [Tag::PRESENT_ID_KHR, ID2] {
            let node = vk::PresentIdKHR {
                s_type: tag,
                p_next: tail,
                swapchain_count: 1,
                ..Default::default()
            };
            // SAFETY: both nodes are live and the null array is permitted.
            let id = unsafe { Metadata::read(ptr::from_ref(&node).cast(), &[], true) }.unwrap();
            assert!(id.identified());
            let duplicate = vk::PresentIdKHR {
                s_type: tag,
                p_next: ptr::from_ref(&node).cast(),
                swapchain_count: 1,
                ..Default::default()
            };
            for (swapchain_count, p_next) in [
                (0, ptr::null()),
                (2, ptr::null()),
                (1, ptr::from_ref(&duplicate).cast()),
            ] {
                let node = vk::PresentIdKHR {
                    s_type: tag,
                    p_next,
                    swapchain_count,
                    ..Default::default()
                };
                // SAFETY: all nodes are live and no array is supplied.
                let read = unsafe { Metadata::read(ptr::from_ref(&node).cast(), &[], true) };
                assert_eq!(read, rejected);
            }
        }
    }

    #[test]
    fn creation_owns_the_declared_list_and_requires_the_initial_mode() {
        let mut modes = [Mode::FIFO, Mode::MAILBOX];
        let mut list = vk::SwapchainPresentModesCreateInfoEXT::default().present_modes(&modes);
        let app = vk::SwapchainCreateInfoKHR::default()
            .present_mode(Mode::FIFO)
            .push_next(&mut list);
        // SAFETY: app, list and both entries remain live through capture.
        let owned = unsafe { declared_modes(&app) }.unwrap();
        modes[0] = Mode::IMMEDIATE;
        assert_eq!(owned, [Mode::FIFO, Mode::MAILBOX]);
        for count in [0, 2] {
            let mut list =
                vk::SwapchainPresentModesCreateInfoEXT::default().present_modes(&modes[..count]);
            let app = vk::SwapchainCreateInfoKHR::default()
                .present_mode(Mode::FIFO)
                .push_next(&mut list);
            // SAFETY: list spans count entries and omits FIFO.
            assert_eq!(unsafe { declared_modes(&app) }, Err(UNSUPPORTED));
        }
        let mut list = vk::SwapchainPresentModesCreateInfoEXT::default().present_modes(&modes);
        let mut second = list;
        let app = vk::SwapchainCreateInfoKHR::default()
            .present_mode(Mode::MAILBOX)
            .push_next(&mut list)
            .push_next(&mut second);
        // SAFETY: both nodes and their shared array are readable.
        assert_eq!(unsafe { declared_modes(&app) }, Err(UNSUPPORTED));
    }

    #[test]
    fn mode_and_id_keep_input_order_on_single_output_and_split_across_generated_group() {
        for tag in [Tag::PRESENT_ID_KHR, ID2] {
            for id_first in [false, true] {
                let captured = {
                    let ids = [u64::MAX - 1];
                    let modes = [Mode::MAILBOX];
                    let mut id = vk::PresentIdKHR::default().present_ids(&ids);
                    id.s_type = tag;
                    let mut mode = vk::SwapchainPresentModeInfoEXT::default().present_modes(&modes);
                    let chain = if id_first {
                        id.p_next = ptr::from_ref(&mode).cast();
                        ptr::from_ref(&id).cast()
                    } else {
                        mode.p_next = ptr::from_ref(&id).cast();
                        ptr::from_ref(&mode).cast()
                    };
                    // SAFETY: all nodes and arrays live through capture only.
                    unsafe { Metadata::read(chain, &modes, true) }.unwrap()
                };
                assert_eq!(
                    captured.id,
                    Some(Id {
                        tag,
                        value: Some(u64::MAX - 1)
                    })
                );
                assert_eq!(captured.mode, Some(Mode::MAILBOX));
                assert_eq!(captured.id_first, id_first);
                for generated in [0, 1, 4] {
                    for index in 0..=generated {
                        captured.output(index).with_chain(|chain| {
                            // SAFETY: reconstructed nodes are valid during the callback.
                            let copy =
                                unsafe { Metadata::read(chain, &[Mode::MAILBOX], true) }.unwrap();
                            assert_eq!(copy.mode, if index == 0 { captured.mode } else { None });
                            assert_eq!(
                                copy.id,
                                if index == 0 { captured.id } else { None },
                                "a wait for this frame must not include our own hold"
                            );
                            assert_eq!(copy.id_first, index == 0 && id_first);
                        });
                    }
                }
            }
        }
    }

    #[test]
    fn rejects_invalid_modes_duplicate_nodes_and_id2_without_enablement() {
        let modes = [Mode::FIFO];
        let mode = vk::SwapchainPresentModeInfoEXT::default().present_modes(&modes);
        let mut duplicate = mode;
        duplicate.p_next = ptr::from_ref(&mode).cast();
        let mode_ptr = ptr::from_ref(&mode).cast();
        let mut id = vk::PresentIdKHR {
            s_type: ID2,
            swapchain_count: 1,
            ..Default::default()
        };
        let first = vk::PresentIdKHR {
            swapchain_count: 1,
            p_next: ptr::from_ref(&id).cast(),
            ..Default::default()
        };
        // SAFETY: both pairs of nodes remain live and all arrays match the counts.
        unsafe {
            assert_eq!(Metadata::read(mode_ptr, &[], true), Err(UNSUPPORTED));
            assert_eq!(
                Metadata::read(mode_ptr, &[Mode::MAILBOX], true),
                Err(UNSUPPORTED)
            );
            let alone = Metadata::read(mode_ptr, &modes, true).unwrap();
            assert!(alone.has_mode() && !alone.identified());
            assert_eq!(
                Metadata::read(ptr::from_ref(&duplicate).cast(), &modes, true),
                Err(UNSUPPORTED)
            );
            assert_eq!(
                Metadata::read(ptr::from_ref(&first).cast(), &modes, true),
                Err(UNSUPPORTED)
            );
            id.p_next = mode_ptr;
            assert_eq!(
                Metadata::read(ptr::from_ref(&id).cast(), &modes, false),
                Err(UNSUPPORTED)
            );
        }
        for swapchain_count in [0, 1, 2] {
            let null = vk::SwapchainPresentModeInfoEXT {
                swapchain_count,
                ..Default::default()
            };
            // SAFETY: null arrays are rejected without reading any element.
            let read = unsafe { Metadata::read(ptr::from_ref(&null).cast(), &modes, true) };
            assert_eq!(read, Err(UNSUPPORTED));
        }
    }
}
