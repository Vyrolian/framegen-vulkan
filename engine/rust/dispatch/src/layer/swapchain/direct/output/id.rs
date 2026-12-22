// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Owned metadata for the final real presentation of one swapchain.
use ash::vk::{self, Result as Status, StructureType as Tag};
use std::{ffi::c_void, ptr};

// Vulkan-Headers v1.4.365 gives VkPresentId2KHR the same C layout as
// VkPresentIdKHR. The pinned ash version only names the original tag.
const ID2: Tag = Tag::from_raw(1_000_479_001);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::layer::swapchain::direct) struct Id {
    tag: Tag,
    // Both versions permit a null array, distinct from an array containing zero.
    value: Option<u64>,
}

impl Id {
    pub(in crate::layer::swapchain::direct) fn requires_id2(self) -> bool {
        self.tag == ID2
    }

    /// # Safety
    /// Supply a null pointer or a readable Vulkan presentation chain. A
    /// non-null ID array with count one must contain a readable u64.
    pub(in crate::layer::swapchain::direct) unsafe fn read(
        chain: *const c_void,
    ) -> Result<Option<Self>, Status> {
        if chain.is_null() {
            return Ok(None);
        }
        // SAFETY: inspect only the common header until the tag proves the
        // layout. Check the count before accessing the caller's array.
        unsafe {
            let header = &*chain.cast::<vk::BaseInStructure<'_>>();
            if !matches!(header.s_type, Tag::PRESENT_ID_KHR | ID2) || !header.p_next.is_null() {
                return Err(Status::ERROR_FEATURE_NOT_PRESENT);
            }
            let node = &*chain.cast::<vk::PresentIdKHR<'_>>();
            if node.swapchain_count != 1 {
                return Err(Status::ERROR_FEATURE_NOT_PRESENT);
            }
            Ok(Some(Self {
                tag: node.s_type,
                value: node.p_present_ids.as_ref().copied(),
            }))
        }
    }

    /// The chain and its array are valid only during the callback.
    pub(in crate::layer::swapchain::direct) fn with_chain<R>(
        &self,
        f: impl FnOnce(*const c_void) -> R,
    ) -> R {
        let value = self.value;
        let node = vk::PresentIdKHR {
            s_type: self.tag,
            swapchain_count: 1,
            p_present_ids: value.as_ref().map_or(ptr::null(), ptr::from_ref),
            ..Default::default()
        };
        f(ptr::from_ref(&node).cast())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capture_keeps_both_tags_and_the_full_scalar_after_caller_reuse() {
        fn transferable<T: Copy + Send + Sync + 'static>() {}
        transferable::<Id>();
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
                let id = unsafe { Id::read(ptr::from_ref(&node).cast()) }
                    .unwrap()
                    .unwrap();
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
        assert_eq!(unsafe { Id::read(ptr::null()) }, Ok(None));
        for tag in [Tag::PRESENT_ID_KHR, ID2] {
            let node = vk::PresentIdKHR {
                s_type: tag,
                swapchain_count: 1,
                ..Default::default()
            };
            // SAFETY: a null array is valid with either tag.
            let id = unsafe { Id::read(ptr::from_ref(&node).cast()) }
                .unwrap()
                .unwrap();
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
    fn rejects_unknown_headers_tails_and_counts_other_than_one() {
        let unknown = vk::BaseInStructure::default();
        let tail = ptr::from_ref(&unknown).cast();
        let rejected = Err(Status::ERROR_FEATURE_NOT_PRESENT);
        // SAFETY: the unsupported tag has only a readable common header.
        assert_eq!(unsafe { Id::read(tail) }, rejected);
        for tag in [Tag::PRESENT_ID_KHR, ID2] {
            for (swapchain_count, p_next) in [(0, ptr::null()), (2, ptr::null()), (1, tail)] {
                let node = vk::PresentIdKHR {
                    s_type: tag,
                    p_next,
                    swapchain_count,
                    ..Default::default()
                };
                // SAFETY: all nodes are live and no array is supplied.
                assert_eq!(unsafe { Id::read(ptr::from_ref(&node).cast()) }, rejected);
            }
        }
    }
}
