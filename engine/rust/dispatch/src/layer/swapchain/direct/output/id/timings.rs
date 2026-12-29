// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! VK_EXT_present_timing revision 3, Vulkan-Headers 1.4.365 (newer than ash).
use super::{ptr, Status, Tag, UNSUPPORTED};
use std::ffi::c_void;

pub(super) const ARRAY: Tag = Tag::from_raw(1_000_208_003);
const ITEM: Tag = Tag::from_raw(1_000_208_004);

#[repr(C)]
struct Array {
    tag: Tag,
    next: *const c_void,
    count: u32,
    items: *const Item,
}

#[repr(C)]
struct Item {
    tag: Tag,
    next: *const c_void,
    flags: u32,
    target: u64,
    domain: u64,
    stages: u32,
    target_stage: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::layer::swapchain::direct) struct Timing {
    flags: u32,
    pub(in crate::layer::swapchain::direct) target: u64,
    pub(in crate::layer::swapchain::direct) domain: u64,
    /// The stages to report, or zero.
    pub(in crate::layer::swapchain::direct) stages: u32,
    pub(in crate::layer::swapchain::direct) target_stage: u32,
}

const RELATIVE: u32 = 1;
const NEAREST: u32 = 2;

impl Timing {
    /// Show an output at this time, without a report.
    pub(in crate::layer::swapchain::direct) fn absolute(
        target: u64,
        domain: u64,
        target_stage: u32,
    ) -> Self {
        Self {
            flags: 0,
            target,
            domain,
            stages: 0,
            target_stage,
        }
    }

    /// The target is a distance from the present before.
    pub(in crate::layer::swapchain::direct) fn relative(&self) -> bool {
        self.flags & RELATIVE != 0
    }

    /// Up to half a refresh before the target is fine too.
    pub(in crate::layer::swapchain::direct) fn nearest(&self) -> bool {
        self.flags & NEAREST != 0
    }

    /// Keep the report. Without a target the clock only applies to that.
    pub(in crate::layer::swapchain::direct) fn report(self) -> Self {
        Self {
            flags: 0,
            target: 0,
            ..self
        }
    }

    // SAFETY: the caller has identified a live VkPresentTimingsInfoEXT.
    pub(super) unsafe fn capture(node: *const c_void) -> Result<Option<Self>, Status> {
        // SAFETY: the array is readable for its declared count when non-null.
        unsafe {
            let array = &*node.cast::<Array>();
            if array.count != 1 {
                return Err(UNSUPPORTED);
            }
            let Some(item) = array.items.as_ref() else {
                return Ok(None);
            };
            if item.tag != ITEM || !item.next.is_null() {
                return Err(UNSUPPORTED);
            }
            Ok(Some(Self {
                flags: item.flags,
                target: item.target,
                domain: item.domain,
                stages: item.stages,
                target_stage: item.target_stage,
            }))
        }
    }

    pub(super) fn forward<R>(
        timing: Option<Self>,
        next: *const c_void,
        f: impl FnOnce(*const c_void) -> R,
    ) -> R {
        let item = timing.map(|t| Item {
            tag: ITEM,
            next: ptr::null(),
            flags: t.flags,
            target: t.target,
            domain: t.domain,
            stages: t.stages,
            target_stage: t.target_stage,
        });
        let array = Array {
            tag: ARRAY,
            next,
            count: 1,
            items: item.as_ref().map_or(ptr::null(), ptr::from_ref),
        };
        f(ptr::from_ref(&array).cast())
    }
}

#[cfg(test)]
mod tests {
    use super::super::Metadata;
    use super::*;
    #[test]
    fn the_first_output_carries_an_owned_timing_request() {
        let mut item = Item {
            tag: ITEM,
            next: ptr::null(),
            flags: 1,
            target: 1 << 41,
            domain: 17,
            stages: 3,
            target_stage: 2,
        };
        let mut array = Array {
            tag: ARRAY,
            next: ptr::null(),
            count: 1,
            items: &item,
        };
        let read = |a: &Array| {
            // SAFETY: the nodes and single element remain live throughout.
            unsafe { Metadata::read(ptr::from_ref(a).cast(), &[], false) }
        };
        let saved = read(&array).unwrap();
        item.target = 0;
        array.items = &item;
        let report = read(&array).unwrap();
        assert_ne!(saved, report);
        // Only a target chooses when the frame is shown.
        assert!(saved.timed() && saved.targeted());
        assert!(report.timed() && !report.targeted());
        assert!(!Metadata::default().targeted());
        saved.output(1).with_chain(|p| assert!(p.is_null()));
        saved.output(0).with_chain(|p| {
            // SAFETY: the chain lives during the callback.
            assert_eq!(unsafe { Metadata::read(p, &[], false) }.unwrap(), saved);
        });
        item.next = ptr::from_ref(&array).cast();
        array.items = &item;
        assert_eq!(read(&array), Err(UNSUPPORTED));
        array.items = ptr::null();
        assert_eq!(read(&array).unwrap().timing, Some(None));
        assert!(!read(&array).unwrap().targeted());
        array.count = 0;
        assert_eq!(read(&array), Err(UNSUPPORTED));
    }
}
