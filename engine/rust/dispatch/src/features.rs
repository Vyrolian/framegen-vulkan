// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Edit a private copy of the shortest necessary prefix of a device chain.
use crate::device_sizes;
use ash::vk::{self, Result as Status, StructureType as Tag};
use std::{
    ffi::c_void,
    mem::{offset_of, MaybeUninit},
    ptr,
};

type Header = vk::BaseInStructure<'static>;
type Maintenance = vk::PhysicalDeviceSwapchainMaintenance1FeaturesEXT<'static>;
type Timeline = vk::PhysicalDeviceTimelineSemaphoreFeatures<'static>;
type Core = vk::PhysicalDeviceVulkan12Features<'static>;

#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Features {
    pub timeline: bool,
    pub maintenance: bool,
}

#[repr(C, align(16))]
struct Block([MaybeUninit<u8>; 16]);

// Each planned edit belongs to exactly one node in the original chain.
#[derive(Default)]
struct Bit {
    seen: bool,
    enabled: bool,
    edit: Option<usize>,
}

/// The chain must be a valid, acyclic VkDeviceCreateInfo chain. The loader
/// link must already be advanced. The callback must not retain any nodes.
pub(crate) unsafe fn prepare(
    head: *const c_void,
    required: Features,
    lower: impl FnOnce(*const c_void, Features) -> Status,
) -> Status {
    let mut timeline_bit = Bit::default();
    let mut maintenance_bit = Bit::default();
    let mut length = Some(0usize);
    let mut copy_length = 0;
    let mut node = head.cast::<Header>();
    while !node.is_null() {
        // SAFETY: read only the common header and the selected feature bit.
        unsafe {
            let tag = (*node).s_type;
            let start = length;
            length = length.and_then(|n| n.checked_add(device_sizes::size(tag)?.div_ceil(16)));
            let feature = match tag {
                Tag::PHYSICAL_DEVICE_VULKAN_1_2_FEATURES => Some((
                    &mut timeline_bit,
                    required.timeline,
                    offset_of!(Core, timeline_semaphore),
                )),
                Tag::PHYSICAL_DEVICE_TIMELINE_SEMAPHORE_FEATURES => Some((
                    &mut timeline_bit,
                    required.timeline,
                    offset_of!(Timeline, timeline_semaphore),
                )),
                Tag::PHYSICAL_DEVICE_SWAPCHAIN_MAINTENANCE_1_FEATURES_EXT => Some((
                    &mut maintenance_bit,
                    required.maintenance,
                    offset_of!(Maintenance, swapchain_maintenance1),
                )),
                _ => None,
            };
            if let Some((bit, needed, offset)) = feature {
                if bit.seen {
                    return Status::ERROR_INITIALIZATION_FAILED;
                }
                bit.seen = true;
                bit.enabled = node.cast::<u8>().add(offset).cast::<vk::Bool32>().read() == vk::TRUE;
                if needed && !bit.enabled {
                    let (Some(begin), Some(end)) = (start, length) else {
                        // An unknown prefix cannot safely be copied or modified.
                        return Status::ERROR_INITIALIZATION_FAILED;
                    };
                    copy_length = end;
                    bit.edit = Some(begin * 16 + offset);
                }
            }
            node = (*node).p_next;
        }
    }

    let mut chain = head;
    let mut storage = Vec::<Block>::new();
    if copy_length > 0 {
        if storage.try_reserve_exact(copy_length).is_err() {
            return Status::ERROR_OUT_OF_HOST_MEMORY;
        }
        storage.resize_with(copy_length, || Block([MaybeUninit::uninit(); 16]));
        let base = storage.as_mut_ptr();
        chain = base.cast();
        let mut offset = 0;
        node = head.cast();
        // SAFETY: all copied sizes and alignment come from the pinned ABI
        // table. Storage is disjoint and never grows after links are made.
        // Copy padding as uninitialized bytes and preserve the original tail.
        unsafe {
            while offset < copy_length {
                let size = device_sizes::size((*node).s_type).unwrap();
                let dest = base.add(offset).cast::<Header>();
                ptr::copy_nonoverlapping(node.cast::<u8>(), dest.cast::<u8>(), size);
                offset += size.div_ceil(16);
                if offset < copy_length {
                    (*dest).p_next = base.add(offset).cast();
                }
                node = (*node).p_next;
            }
            for bit in [timeline_bit.edit, maintenance_bit.edit]
                .into_iter()
                .flatten()
            {
                base.cast::<u8>()
                    .add(bit)
                    .cast::<vk::Bool32>()
                    .write(vk::TRUE);
            }
        }
    }
    let mut timeline = Timeline::default().timeline_semaphore(true);
    if required.timeline && !timeline_bit.seen {
        timeline.p_next = chain.cast_mut();
        chain = ptr::from_ref(&timeline).cast();
    }
    let mut maintenance = Maintenance::default().swapchain_maintenance1(true);
    if required.maintenance && !maintenance_bit.seen {
        maintenance.p_next = chain.cast_mut();
        chain = ptr::from_ref(&maintenance).cast();
    }
    let enabled = Features {
        timeline: timeline_bit.enabled || required.timeline,
        maintenance: maintenance_bit.enabled || required.maintenance,
    };
    lower(chain, enabled)
}
