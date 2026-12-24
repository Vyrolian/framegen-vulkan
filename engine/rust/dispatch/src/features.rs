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
type Core13 = vk::PhysicalDeviceVulkan13Features<'static>;
type Sizes = vk::PhysicalDeviceSubgroupSizeControlFeatures<'static>;

#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Features {
    pub timeline: bool,
    pub maintenance: bool,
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
#[cfg(feature = "layer-probe")]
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
    let matrices = sleet.is_some_and(|s| s.matrices);
    let lanes = sleet.is_some_and(|s| s.lanes == Lanes::Required);
    let mut timeline_bit = Bit::default();
    let mut maintenance_bit = Bit::default();
    let mut storage_bit = Bit::default();
    let mut half_bit = Bit::default();
    let mut model = Bit::default();
    let mut scope = Bit::default();
    let mut matrix = Bit::default();
    let mut control = Bit::default();
    let mut length = Some(0usize);
    let mut copy_length = 0;
    let mut node = head.cast::<Header>();
    while !node.is_null() {
        // SAFETY: read only the common header and the selected feature bit.
        unsafe {
            let tag = (*node).s_type;
            let start = length;
            length = length.and_then(|n| n.checked_add(device_sizes::size(tag)?.div_ceil(16)));
            // Core 1.2 can need multiple edits. Never prepend standalone
            // alternatives to an existing promoted feature block.
            let mut edit = |bit: &mut Bit, offset: usize| {
                if bit.seen {
                    return false;
                }
                bit.seen = true;
                if node.cast::<u8>().add(offset).cast::<vk::Bool32>().read() != vk::TRUE {
                    let (Some(begin), Some(end)) = (start, length) else {
                        return false;
                    };
                    copy_length = end;
                    bit.edit = Some(begin * 16 + offset);
                }
                true
            };
            if attached == Some(true) {
                let valid = match tag {
                    Tag::PHYSICAL_DEVICE_VULKAN_1_2_FEATURES => {
                        edit(&mut half_bit, offset_of!(Core, shader_float16))
                    }
                    Tag::PHYSICAL_DEVICE_SHADER_FLOAT16_INT8_FEATURES => {
                        edit(&mut half_bit, offset_of!(Half, shader_float16))
                    }
                    _ => true,
                };
                if !valid {
                    return Status::ERROR_INITIALIZATION_FAILED;
                }
            }
            if matrices {
                let valid = match tag {
                    Tag::PHYSICAL_DEVICE_VULKAN_1_2_FEATURES => {
                        edit(&mut model, offset_of!(Core, vulkan_memory_model))
                            && edit(
                                &mut scope,
                                offset_of!(Core, vulkan_memory_model_device_scope),
                            )
                    }
                    Tag::PHYSICAL_DEVICE_VULKAN_MEMORY_MODEL_FEATURES => {
                        edit(&mut model, offset_of!(Memory, vulkan_memory_model))
                            && edit(
                                &mut scope,
                                offset_of!(Memory, vulkan_memory_model_device_scope),
                            )
                    }
                    Tag::PHYSICAL_DEVICE_COOPERATIVE_MATRIX_FEATURES_KHR => {
                        edit(&mut matrix, offset_of!(Matrix, cooperative_matrix))
                    }
                    _ => true,
                };
                if !valid {
                    return Status::ERROR_INITIALIZATION_FAILED;
                }
            }
            if lanes {
                let valid = match tag {
                    Tag::PHYSICAL_DEVICE_VULKAN_1_3_FEATURES => {
                        edit(&mut control, offset_of!(Core13, subgroup_size_control))
                    }
                    Tag::PHYSICAL_DEVICE_SUBGROUP_SIZE_CONTROL_FEATURES => {
                        edit(&mut control, offset_of!(Sizes, subgroup_size_control))
                    }
                    _ => true,
                };
                if !valid {
                    return Status::ERROR_INITIALIZATION_FAILED;
                }
            }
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
                Tag::PHYSICAL_DEVICE_FEATURES_2 if attached.is_some() => Some((
                    &mut storage_bit,
                    true,
                    offset_of!(
                        vk::PhysicalDeviceFeatures2<'_>,
                        features.shader_storage_image_extended_formats
                    ),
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
            for bit in [
                timeline_bit.edit,
                maintenance_bit.edit,
                storage_bit.edit,
                half_bit.edit,
                model.edit,
                scope.edit,
                matrix.edit,
                control.edit,
            ]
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
    let mut half = Half::default().shader_float16(true);
    if attached == Some(true) && !half_bit.seen {
        half.p_next = chain.cast_mut();
        chain = ptr::from_ref(&half).cast();
    }
    let mut memory = Memory::default()
        .vulkan_memory_model(true)
        .vulkan_memory_model_device_scope(true);
    if matrices && !model.seen {
        memory.p_next = chain.cast_mut();
        chain = ptr::from_ref(&memory).cast();
    }
    let mut cooperative = Matrix::default().cooperative_matrix(true);
    if matrices && !matrix.seen {
        cooperative.p_next = chain.cast_mut();
        chain = ptr::from_ref(&cooperative).cast();
    }
    let mut sizes = Sizes::default().subgroup_size_control(true);
    if lanes && !control.seen {
        sizes.p_next = chain.cast_mut();
        chain = ptr::from_ref(&sizes).cast();
    }
    let enabled = Features {
        timeline: timeline_bit.enabled || required.timeline,
        maintenance: maintenance_bit.enabled || required.maintenance,
    };
    lower(chain, enabled, storage_bit.seen)
}

#[cfg(all(test, feature = "layer-probe"))]
mod tests {
    use super::*;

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
