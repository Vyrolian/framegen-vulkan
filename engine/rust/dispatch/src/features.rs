// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Edit a private copy of the shortest necessary prefix of a device chain.
use crate::backend::{Lanes, Support};
use crate::device_sizes;
use ash::vk::{self, Result as Status, StructureType as Tag};
use std::{
    ffi::c_void,
    mem::{offset_of, MaybeUninit},
    ptr,
};

type Header = vk::BaseInStructure<'static>;
type Maintenance = vk::PhysicalDeviceSwapchainMaintenance1FeaturesEXT<'static>;
type Memory = vk::PhysicalDeviceVulkanMemoryModelFeatures<'static>;
type Matrix = vk::PhysicalDeviceCooperativeMatrixFeaturesKHR<'static>;
type Half = vk::PhysicalDeviceShaderFloat16Int8Features<'static>;
type Timeline = vk::PhysicalDeviceTimelineSemaphoreFeatures<'static>;
type Core = vk::PhysicalDeviceVulkan12Features<'static>;
type HostReset = vk::PhysicalDeviceHostQueryResetFeatures<'static>;
type Core13 = vk::PhysicalDeviceVulkan13Features<'static>;
type Sizes = vk::PhysicalDeviceSubgroupSizeControlFeatures<'static>;
type All = vk::PhysicalDeviceFeatures2<'static>;

#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Features {
    pub timeline: bool,
    pub maintenance: bool,
    pub host_query_reset: bool,
}

/// VkPhysicalDevicePresentTimingFeaturesEXT, newer than the bindings.
#[repr(C)]
struct Timing {
    s_type: Tag,
    p_next: *mut c_void,
    timing: vk::Bool32,
    absolute: vk::Bool32,
    relative: vk::Bool32,
}

/// What the application does with image compression control.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Compression {
    /// Nothing. Both nodes can be added.
    Unused,
    /// It enabled the control for its own images, like vkd3d-proton always
    /// does. The one for swapchains can still be added.
    Images,
    /// It may set the compression of its swapchain, or left the feature off.
    Swapchain,
}

/// # Safety
/// The chain must be a valid, acyclic VkDeviceCreateInfo chain.
pub(crate) unsafe fn compression(head: *const c_void) -> Compression {
    let mut found = Compression::Unused;
    let mut node = head.cast::<Header>();
    // SAFETY: every node starts with the common header, and its tag fixes
    // the type.
    unsafe {
        while let Some(header) = node.as_ref() {
            match header.s_type {
                Tag::PHYSICAL_DEVICE_IMAGE_COMPRESSION_CONTROL_FEATURES_EXT => {
                    let image =
                        &*node.cast::<vk::PhysicalDeviceImageCompressionControlFeaturesEXT<'_>>();
                    if image.image_compression_control != vk::TRUE {
                        return Compression::Swapchain;
                    }
                    found = Compression::Images;
                }
                Tag::PHYSICAL_DEVICE_IMAGE_COMPRESSION_CONTROL_SWAPCHAIN_FEATURES_EXT => {
                    return Compression::Swapchain;
                }
                _ => {}
            }
            node = header.p_next;
        }
    }
    found
}

/// Whether the application enabled presents at absolute times.
///
/// # Safety
/// The chain must be a valid, acyclic VkDeviceCreateInfo chain.
pub(crate) unsafe fn timed(head: *const c_void) -> bool {
    let mut node = head.cast::<Header>();
    // SAFETY: every node starts with the common header, and its tag fixes
    // the type.
    unsafe {
        while let Some(header) = node.as_ref() {
            if header.s_type == Tag::from_raw(1_000_208_000) {
                let node = &*node.cast::<Timing>();
                return node.timing == vk::TRUE && node.absolute == vk::TRUE;
            }
            node = header.p_next;
        }
    }
    false
}

#[repr(C, align(16))]
struct Block([MaybeUninit<u8>; 16]);

/// The features that the renderer can need.
#[derive(Clone, Copy)]
enum Need {
    Timeline,
    Maintenance,
    HostReset,
    Storage,
    Half,
    Model,
    Scope,
    Matrix,
    Control,
}
const NEEDS: usize = Need::Control as usize + 1;

/// Every node that has one of them, and where in it.
const PLACES: [(Tag, Need, usize); 15] = [
    (CORE, Need::HostReset, offset_of!(Core, host_query_reset)),
    (
        Tag::PHYSICAL_DEVICE_HOST_QUERY_RESET_FEATURES,
        Need::HostReset,
        offset_of!(HostReset, host_query_reset),
    ),
    (CORE, Need::Timeline, offset_of!(Core, timeline_semaphore)),
    (
        Tag::PHYSICAL_DEVICE_TIMELINE_SEMAPHORE_FEATURES,
        Need::Timeline,
        offset_of!(Timeline, timeline_semaphore),
    ),
    (
        Tag::PHYSICAL_DEVICE_SWAPCHAIN_MAINTENANCE_1_FEATURES_EXT,
        Need::Maintenance,
        offset_of!(Maintenance, swapchain_maintenance1),
    ),
    (
        Tag::PHYSICAL_DEVICE_FEATURES_2,
        Need::Storage,
        offset_of!(All, features.shader_storage_image_extended_formats),
    ),
    (CORE, Need::Half, offset_of!(Core, shader_float16)),
    (
        Tag::PHYSICAL_DEVICE_SHADER_FLOAT16_INT8_FEATURES,
        Need::Half,
        offset_of!(Half, shader_float16),
    ),
    (CORE, Need::Model, offset_of!(Core, vulkan_memory_model)),
    (MEMORY, Need::Model, offset_of!(Memory, vulkan_memory_model)),
    (
        CORE,
        Need::Scope,
        offset_of!(Core, vulkan_memory_model_device_scope),
    ),
    (
        MEMORY,
        Need::Scope,
        offset_of!(Memory, vulkan_memory_model_device_scope),
    ),
    (
        Tag::PHYSICAL_DEVICE_COOPERATIVE_MATRIX_FEATURES_KHR,
        Need::Matrix,
        offset_of!(Matrix, cooperative_matrix),
    ),
    (
        Tag::PHYSICAL_DEVICE_VULKAN_1_3_FEATURES,
        Need::Control,
        offset_of!(Core13, subgroup_size_control),
    ),
    (
        Tag::PHYSICAL_DEVICE_SUBGROUP_SIZE_CONTROL_FEATURES,
        Need::Control,
        offset_of!(Sizes, subgroup_size_control),
    ),
];
const CORE: Tag = Tag::PHYSICAL_DEVICE_VULKAN_1_2_FEATURES;
const MEMORY: Tag = Tag::PHYSICAL_DEVICE_VULKAN_MEMORY_MODEL_FEATURES;

/// What the chain says about one of them.
#[derive(Clone, Copy, Default)]
struct Bit {
    /// Only then it must not be in the chain twice.
    watched: bool,
    needed: bool,
    seen: bool,
    enabled: bool,
    /// Where the copy has to switch it on, in bytes.
    edit: Option<usize>,
}

/// Find the watched features in the chain. Returns how many blocks of it have
/// to be copied for the edits. None if a feature is there twice, or if one
/// must be switched on behind a node of unknown size.
///
/// # Safety
/// The chain must be valid and acyclic.
unsafe fn find(head: *const Header, bits: &mut [Bit; NEEDS]) -> Option<usize> {
    let mut copied = 0;
    // None after a node of unknown size, which cannot safely be copied.
    let mut length = Some(0usize);
    let mut node = head;
    // SAFETY: every node starts with the common header, and its tag fixes the
    // type that has the feature.
    unsafe {
        while let Some(&Header { s_type, p_next, .. }) = node.as_ref() {
            let start = length;
            length = length.and_then(|n| n.checked_add(device_sizes::size(s_type)?.div_ceil(16)));
            for (_, need, offset) in PLACES.iter().filter(|(tag, ..)| *tag == s_type) {
                let bit = &mut bits[*need as usize];
                if !bit.watched {
                    continue;
                }
                if bit.seen {
                    return None;
                }
                bit.seen = true;
                let value = node.cast::<u8>().add(*offset).cast::<vk::Bool32>();
                bit.enabled = value.read() == vk::TRUE;
                if bit.needed && !bit.enabled {
                    // Copy timing is optional. If an unknown node blocks the
                    // edit, leave this feature off and still create the device.
                    if matches!(need, Need::HostReset) && length.is_none() {
                        bit.needed = false;
                        continue;
                    }
                    copied = length?;
                    bit.edit = Some(start? * 16 + offset);
                }
            }
            node = p_next;
        }
    }
    Some(copied)
}

/// Copy the first `length` blocks of the chain. The copy goes on with the
/// original tail.
///
/// # Safety
/// The chain must be valid, and `find` must have returned this length.
unsafe fn copy(head: *const Header, length: usize) -> Option<Vec<Block>> {
    let mut storage = Vec::<Block>::new();
    storage.try_reserve_exact(length).ok()?;
    storage.resize_with(length, || Block([MaybeUninit::uninit(); 16]));
    let base = storage.as_mut_ptr();
    let (mut node, mut offset) = (head, 0);
    // SAFETY: all copied sizes and alignment come from the pinned ABI table.
    // The storage is disjoint and never grows after links are made. Padding
    // is copied as uninitialized bytes.
    unsafe {
        while offset < length {
            let size = device_sizes::size((*node).s_type)?;
            let dest = base.add(offset).cast::<Header>();
            ptr::copy_nonoverlapping(node.cast::<u8>(), dest.cast::<u8>(), size);
            offset += size.div_ceil(16);
            if offset < length {
                (*dest).p_next = base.add(offset).cast();
            }
            node = (*node).p_next;
        }
    }
    Some(storage)
}

/// The chain must be a valid, acyclic VkDeviceCreateInfo chain. The loader
/// link must already be advanced. The callback must not retain any nodes.
pub(crate) unsafe fn prepare(
    head: *const c_void,
    required: Features,
    lower: impl FnOnce(*const c_void, Features) -> Status,
) -> Status {
    // SAFETY: the original chain remains valid through the callback.
    unsafe {
        prepare_chain(head, required, None, None, |chain, enabled, _| {
            lower(chain, enabled)
        })
    }
}

/// Enable the attached provider's core storage feature on the prepared request.
///
/// # Safety
/// The device must support the feature. The loader link must already be
/// advanced. Keep the request, its feature block and the acyclic chain readable
/// through the callback, which must not retain pointers to the temporary copies.
pub(crate) unsafe fn with_extended_storage(
    info: *const vk::DeviceCreateInfo<'_>,
    fp16: bool,
    sleet: Option<Support>,
    lower: impl FnOnce(*const vk::DeviceCreateInfo<'_>) -> Status,
) -> Status {
    if info.is_null() {
        return Status::ERROR_INITIALIZATION_FAILED;
    }
    // SAFETY: all pointers are borrowed for this synchronous call. The chain
    // editor keeps private nodes alive until the lower callback returns.
    unsafe {
        let mut request = info.read();
        prepare_chain(
            request.p_next,
            Features::default(),
            Some(fp16),
            sleet,
            |chain, _, features2| {
                request.p_next = chain;
                if features2 {
                    // VUID-VkDeviceCreateInfo-pNext-00373 forbids specifying both.
                    if !request.p_enabled_features.is_null() {
                        return Status::ERROR_INITIALIZATION_FAILED;
                    }
                    return lower(&request);
                }
                let legacy = request
                    .p_enabled_features
                    .as_ref()
                    .copied()
                    .unwrap_or_default()
                    .shader_storage_image_extended_formats(true);
                request.p_enabled_features = &legacy;
                lower(&request)
            },
        )
    }
}

/// Same chain contract as prepare. The final callback flag reports whether
/// the storage request was handled by an existing Features2 node.
unsafe fn prepare_chain(
    head: *const c_void,
    required: Features,
    attached: Option<bool>,
    sleet: Option<Support>,
    lower: impl FnOnce(*const c_void, Features, bool) -> Status,
) -> Status {
    let half = attached == Some(true);
    let matrices = sleet.is_some_and(|s| s.matrices);
    let lanes = sleet.is_some_and(|s| s.lanes == Lanes::Required);
    let mut bits = [Bit::default(); NEEDS];
    for (need, watched, needed) in [
        (Need::Timeline, true, required.timeline),
        (Need::Maintenance, true, required.maintenance),
        (
            Need::HostReset,
            required.host_query_reset,
            required.host_query_reset,
        ),
        (Need::Storage, attached.is_some(), true),
        (Need::Half, half, true),
        (Need::Model, matrices, true),
        (Need::Scope, matrices, true),
        (Need::Matrix, matrices, true),
        (Need::Control, lanes, true),
    ] {
        let bit = &mut bits[need as usize];
        (bit.watched, bit.needed) = (watched, needed);
    }
    // SAFETY: the caller keeps the chain valid.
    let Some(length) = (unsafe { find(head.cast(), &mut bits) }) else {
        return Status::ERROR_INITIALIZATION_FAILED;
    };
    let mut chain = head;
    // Lives until the callback has returned.
    let mut storage;
    if length > 0 {
        // SAFETY: the same chain and its length.
        match unsafe { copy(head.cast(), length) } {
            Some(copied) => storage = copied,
            None => return Status::ERROR_OUT_OF_HOST_MEMORY,
        }
        let base = storage.as_mut_ptr().cast::<u8>();
        for edit in bits.iter().filter_map(|b| b.edit) {
            // SAFETY: `find` placed every edit inside of the copied nodes.
            unsafe { base.add(edit).cast::<vk::Bool32>().write(vk::TRUE) };
        }
        chain = base.cast_const().cast();
    }
    // Never add a standalone node for what a promoted one already has.
    let bit = |need: Need| bits[need as usize];
    let missing = |need: Need| bit(need).watched && bit(need).needed && !bit(need).seen;
    let mut timeline = Timeline::default().timeline_semaphore(true);
    let mut maintenance = Maintenance::default().swapchain_maintenance1(true);
    let mut host_reset = HostReset::default().host_query_reset(true);
    let mut half = Half::default().shader_float16(true);
    let mut memory = Memory::default()
        .vulkan_memory_model(true)
        .vulkan_memory_model_device_scope(true);
    let mut matrix = Matrix::default().cooperative_matrix(true);
    let mut sizes = Sizes::default().subgroup_size_control(true);
    for (need, node) in [
        (
            Need::Timeline,
            ptr::from_mut(&mut timeline).cast::<Header>(),
        ),
        (Need::Maintenance, ptr::from_mut(&mut maintenance).cast()),
        (Need::HostReset, ptr::from_mut(&mut host_reset).cast()),
        (Need::Half, ptr::from_mut(&mut half).cast()),
        (Need::Model, ptr::from_mut(&mut memory).cast()),
        (Need::Matrix, ptr::from_mut(&mut matrix).cast()),
        (Need::Control, ptr::from_mut(&mut sizes).cast()),
    ] {
        if missing(need) {
            // SAFETY: the node is a local of this call and starts with the
            // common header.
            unsafe { (*node).p_next = chain.cast() };
            chain = node.cast_const().cast();
        }
    }
    let enabled = |need: Need| bit(need).enabled || bit(need).needed;
    let enabled = Features {
        timeline: enabled(Need::Timeline),
        maintenance: enabled(Need::Maintenance),
        host_query_reset: enabled(Need::HostReset),
    };
    lower(chain, enabled, bit(Need::Storage).seen)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_control_over_the_swapchain_belongs_to_the_game() {
        for (image, swapchain, expected) in [
            (None, false, Compression::Unused),
            (Some(true), false, Compression::Images),
            (Some(false), false, Compression::Swapchain),
            (None, true, Compression::Swapchain),
            (Some(true), true, Compression::Swapchain),
        ] {
            let mut core = Core::default();
            let mut ws = vk::PhysicalDeviceImageCompressionControlSwapchainFeaturesEXT::default();
            let mut cc = vk::PhysicalDeviceImageCompressionControlFeaturesEXT::default()
                .image_compression_control(image == Some(true));
            let mut app = vk::DeviceCreateInfo::default();
            if swapchain {
                app = app.push_next(&mut ws);
            }
            if image.is_some() {
                app = app.push_next(&mut cc);
            }
            let app = app.push_next(&mut core);
            // SAFETY: every node remains live through the check.
            assert_eq!(unsafe { compression(app.p_next) }, expected);
        }
    }

    fn support(lanes: Lanes, matrices: bool) -> Option<Support> {
        Some(Support {
            lanes,
            matrices,
            wide: true,
        })
    }

    #[test]
    fn subgroup_size_control_is_enabled_only_where_it_is_needed() {
        let mut core = Core13::default().maintenance4(true);
        let mut sizes = Sizes::default().compute_full_subgroups(true);
        // SAFETY: all nodes remain live and each callback reads the expected type.
        unsafe {
            for (input, lanes, enabled) in [
                (ptr::null(), Lanes::Required, true),
                (
                    ptr::from_mut(&mut core).cast_const().cast::<Header>(),
                    Lanes::Required,
                    true,
                ),
                (
                    ptr::from_mut(&mut sizes).cast_const().cast(),
                    Lanes::Required,
                    true,
                ),
                (
                    ptr::from_mut(&mut sizes).cast_const().cast(),
                    Lanes::Native,
                    false,
                ),
            ] {
                let request = vk::DeviceCreateInfo {
                    p_next: input.cast(),
                    ..Default::default()
                };
                let result =
                    with_extended_storage(&request, false, support(lanes, false), |copy| {
                        let node = (*copy).p_next.cast::<Header>();
                        if !input.is_null() {
                            assert_eq!((*node).s_type, (*input).s_type);
                        }
                        if (*node).s_type == Tag::PHYSICAL_DEVICE_VULKAN_1_3_FEATURES {
                            let features = &*node.cast::<Core13>();
                            assert_eq!(
                                (features.subgroup_size_control, features.maintenance4),
                                (1, 1)
                            );
                        } else {
                            let features = &*node.cast::<Sizes>();
                            assert_eq!(features.subgroup_size_control, u32::from(enabled));
                            assert_eq!(
                                features.compute_full_subgroups,
                                u32::from(!input.is_null())
                            );
                        }
                        Status::SUCCESS
                    });
                assert_eq!(result, Status::SUCCESS);
            }
        }
        assert_eq!(
            (core.subgroup_size_control, sizes.subgroup_size_control),
            (0, 0)
        );
    }

    #[test]
    fn matrix_edits_preserve_app_features_and_promoted_nodes() {
        let mut core = Core::default().timeline_semaphore(true);
        let mut matrix = Matrix::default().cooperative_matrix_robust_buffer_access(true);
        let request = vk::DeviceCreateInfo::default()
            .push_next(&mut core)
            .push_next(&mut matrix);
        // SAFETY: both nodes remain live, and the callback examines only the private copy.
        let result = unsafe {
            with_extended_storage(&request, true, support(Lanes::Native, true), |copy| {
                let m = &*(*copy).p_next.cast::<Matrix>();
                assert_eq!(
                    m.s_type,
                    Tag::PHYSICAL_DEVICE_COOPERATIVE_MATRIX_FEATURES_KHR
                );
                assert_eq!(
                    (
                        m.cooperative_matrix,
                        m.cooperative_matrix_robust_buffer_access
                    ),
                    (1, 1)
                );
                let c = &*m.p_next.cast::<Core>();
                assert_eq!(c.s_type, Tag::PHYSICAL_DEVICE_VULKAN_1_2_FEATURES);
                assert!(c.p_next.is_null());
                assert_eq!(
                    (
                        c.shader_float16,
                        c.vulkan_memory_model,
                        c.vulkan_memory_model_device_scope,
                        c.timeline_semaphore
                    ),
                    (1, 1, 1, 1)
                );
                Status::SUCCESS
            })
        };
        assert_eq!(result, Status::SUCCESS);
        assert_eq!(
            (
                core.shader_float16,
                core.vulkan_memory_model,
                core.vulkan_memory_model_device_scope,
                matrix.cooperative_matrix
            ),
            (0, 0, 0, 0)
        );
    }

    fn unknown(next: *const Header) -> Header {
        Header {
            s_type: Tag::from_raw(1999999999),
            p_next: next,
            ..Default::default()
        }
    }

    #[test]
    fn optional_host_reset_is_enabled_once_and_never_mutates_the_game_chain() {
        let required = Features {
            host_query_reset: true,
            ..Default::default()
        };
        let core = Core::default().shader_int8(true);
        let ext = HostReset::default();
        // SAFETY: all inputs are valid through the callback and tagged as read.
        unsafe {
            for input in [
                ptr::from_ref(&core).cast::<Header>(),
                ptr::from_ref(&ext).cast(),
                ptr::null(),
            ] {
                let result = prepare(input.cast(), required, |chain, enabled| {
                    assert!(enabled.host_query_reset);
                    let node = chain.cast::<Header>();
                    assert!((*node).p_next.is_null());
                    if (*node).s_type == CORE {
                        let f = &*node.cast::<Core>();
                        assert_eq!((f.shader_int8, f.host_query_reset), (vk::TRUE, vk::TRUE));
                    } else {
                        assert_eq!(
                            (*node).s_type,
                            Tag::PHYSICAL_DEVICE_HOST_QUERY_RESET_FEATURES
                        );
                        assert_eq!((*node.cast::<HostReset>()).host_query_reset, vk::TRUE);
                    }
                    Status::SUCCESS
                });
                assert_eq!(result, Status::SUCCESS);
            }
            let blocked = unknown(ptr::from_ref(&core).cast());
            let head = ptr::from_ref(&blocked).cast();
            let result = prepare(head, required, |chain, enabled| {
                assert_eq!(chain, head);
                assert!(!enabled.host_query_reset);
                Status::SUCCESS
            });
            assert_eq!(result, Status::SUCCESS);
        }
        assert_eq!(
            (core.host_query_reset, ext.host_query_reset),
            (vk::FALSE, vk::FALSE)
        );
    }

    #[test]
    fn fp16_combines_with_existing_core_or_standalone_and_preserves_the_caller() {
        let mut core = Core::default().shader_int8(true);
        let mut half = Half::default().shader_int8(true);
        // SAFETY: all nodes remain live and each callback reads the expected type.
        unsafe {
            for input in [
                ptr::from_mut(&mut core).cast::<Header>(),
                ptr::from_mut(&mut half).cast(),
                ptr::null_mut(),
            ] {
                let request = vk::DeviceCreateInfo {
                    p_next: input.cast(),
                    ..Default::default()
                };
                let result = with_extended_storage(&request, true, None, |prepared| {
                    let node = (*prepared).p_next.cast::<Header>();
                    assert_ne!(node, input);
                    assert!((*node).p_next.is_null());
                    if !input.is_null()
                        && (*input).s_type == Tag::PHYSICAL_DEVICE_VULKAN_1_2_FEATURES
                    {
                        let features = &*node.cast::<Core>();
                        assert_eq!(features.shader_float16, vk::TRUE);
                        assert_eq!(features.shader_int8, vk::TRUE);
                    } else {
                        assert_eq!(
                            (*node).s_type,
                            Tag::PHYSICAL_DEVICE_SHADER_FLOAT16_INT8_FEATURES
                        );
                        assert_eq!((*node.cast::<Half>()).shader_float16, vk::TRUE);
                        assert_eq!(
                            (*node.cast::<Half>()).shader_int8,
                            u32::from(!input.is_null())
                        );
                    }
                    Status::SUCCESS
                });
                assert_eq!(result, Status::SUCCESS);
            }
        }
        assert_eq!(core.shader_float16, vk::FALSE);
        assert_eq!(half.shader_float16, vk::FALSE);
    }

    #[test]
    fn legacy_and_absent_features_get_private_storage() {
        let tail = unknown(ptr::null());
        let features = vk::PhysicalDeviceFeatures::default().sampler_anisotropy(true);
        for legacy in [ptr::null(), ptr::from_ref(&features)] {
            let request = vk::DeviceCreateInfo {
                p_enabled_features: legacy,
                p_next: ptr::from_ref(&tail).cast(),
                ..Default::default()
            };
            // SAFETY: both possible feature pointers and the tail live through the call.
            let result = unsafe {
                with_extended_storage(&request, false, None, |copy| {
                    assert_ne!(copy, ptr::from_ref(&request));
                    assert_eq!((*copy).p_next, request.p_next);
                    let enabled = (*copy).p_enabled_features;
                    assert!(!enabled.is_null() && enabled != legacy);
                    assert_eq!((*enabled).shader_storage_image_extended_formats, vk::TRUE);
                    assert_eq!((*enabled).sampler_anisotropy == vk::TRUE, !legacy.is_null());
                    Status::ERROR_DEVICE_LOST
                })
            };
            assert_eq!(result, Status::ERROR_DEVICE_LOST);
            assert_eq!(request.p_enabled_features, legacy);
            assert_eq!(features.shader_storage_image_extended_formats, vk::FALSE);
        }
    }

    #[test]
    fn features2_edits_preserve_the_prepared_prefix_and_share_the_unknown_tail() {
        let tail = unknown(ptr::null());
        let features = vk::PhysicalDeviceFeatures2 {
            p_next: ptr::from_ref(&tail).cast_mut().cast(),
            features: vk::PhysicalDeviceFeatures::default().geometry_shader(true),
            ..Default::default()
        };
        let timeline = Timeline {
            p_next: ptr::from_ref(&features).cast_mut().cast(),
            ..Timeline::default().timeline_semaphore(true)
        };
        let request = vk::DeviceCreateInfo {
            p_next: ptr::from_ref(&timeline).cast(),
            ..Default::default()
        };
        // SAFETY: all tagged structures are live, and only the callback reads the copy.
        let result = unsafe {
            with_extended_storage(&request, false, None, |copy| {
                assert!((*copy).p_enabled_features.is_null());
                assert_ne!((*copy).p_next, request.p_next);
                let prefix = &*(*copy).p_next.cast::<Timeline>();
                assert_eq!(prefix.timeline_semaphore, vk::TRUE);
                assert_ne!(prefix.p_next, timeline.p_next);
                let node = &*prefix.p_next.cast::<vk::PhysicalDeviceFeatures2<'_>>();
                assert_eq!(node.p_next, features.p_next);
                assert_eq!(node.features.geometry_shader, vk::TRUE);
                assert_eq!(
                    node.features.shader_storage_image_extended_formats,
                    vk::TRUE
                );
                Status::SUCCESS
            })
        };
        assert_eq!(result, Status::SUCCESS);
        assert_eq!(
            timeline.p_next.cast_const(),
            ptr::from_ref(&features).cast()
        );
        assert_eq!(
            features.features.shader_storage_image_extended_formats,
            vk::FALSE
        );
    }

    #[test]
    fn unknown_prefix_requires_already_enabled_storage() {
        for enabled in [false, true] {
            let features = vk::PhysicalDeviceFeatures2::default().features(
                vk::PhysicalDeviceFeatures::default()
                    .shader_storage_image_extended_formats(enabled),
            );
            let prefix = unknown(ptr::from_ref(&features).cast());
            let request = vk::DeviceCreateInfo {
                p_next: ptr::from_ref(&prefix).cast(),
                ..Default::default()
            };
            // SAFETY: the unknown node exposes only the common header.
            let result = unsafe {
                with_extended_storage(&request, false, None, |copy| {
                    assert!(enabled);
                    assert_eq!((*copy).p_next, request.p_next);
                    assert!((*copy).p_enabled_features.is_null());
                    Status::SUCCESS
                })
            };
            assert_eq!(
                result,
                if enabled {
                    Status::SUCCESS
                } else {
                    Status::ERROR_INITIALIZATION_FAILED
                }
            );
        }
    }

    #[test]
    fn conflicting_core_feature_sources_never_reach_device_creation() {
        let enabled =
            vk::PhysicalDeviceFeatures::default().shader_storage_image_extended_formats(true);
        let first = vk::PhysicalDeviceFeatures2::default().features(enabled);
        let duplicate = vk::PhysicalDeviceFeatures2 {
            p_next: ptr::from_ref(&first).cast_mut().cast(),
            ..first
        };
        for request in [
            vk::DeviceCreateInfo {
                p_next: ptr::from_ref(&duplicate).cast(),
                ..Default::default()
            },
            vk::DeviceCreateInfo {
                p_next: ptr::from_ref(&first).cast(),
                p_enabled_features: &enabled,
                ..Default::default()
            },
        ] {
            // SAFETY: both malformed combinations use readable, acyclic chains.
            let result = unsafe {
                with_extended_storage(&request, false, None, |_| panic!("unexpected creation"))
            };
            assert_eq!(result, Status::ERROR_INITIALIZATION_FAILED);
        }
    }
}
