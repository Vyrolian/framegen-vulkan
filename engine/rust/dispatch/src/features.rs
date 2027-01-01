// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Edit a private copy of the shortest necessary prefix of a device chain.
use crate::backend::{Lanes, Support};
use crate::device_sizes;
use ash::vk::{self, Result as Status, StructureType as Tag};
use std::{
    ffi::c_void,
    iter::successors,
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
type Images = vk::PhysicalDeviceImageCompressionControlFeaturesEXT<'static>;
type Swapchain = vk::PhysicalDeviceImageCompressionControlSwapchainFeaturesEXT<'static>;

/// VkPhysicalDevicePresentTimingFeaturesEXT, newer than the bindings.
#[repr(C)]
pub(crate) struct Timing {
    pub(crate) s_type: Tag,
    pub(crate) p_next: *mut c_void,
    pub(crate) timing: vk::Bool32,
    pub(crate) absolute: vk::Bool32,
    pub(crate) relative: vk::Bool32,
}

/// # Safety
/// The chain must be valid and acyclic while the iterator is in use.
unsafe fn nodes(head: *const c_void) -> impl Iterator<Item = (Tag, *const Header)> {
    // SAFETY: every node starts with the common header.
    let read = |node: *const Header| unsafe { node.as_ref() }.map(|h| (h.s_type, node, h.p_next));
    successors(read(head.cast()), move |(.., next)| read(*next)).map(|(tag, node, _)| (tag, node))
}

/// Whether the application may set the compression of its swapchain, or left
/// the control for images off. One that enables it only for its own images,
/// like vkd3d-proton always does, leaves the swapchain to the layer.
///
/// # Safety
/// The chain must be a valid, acyclic VkDeviceCreateInfo chain.
pub(crate) unsafe fn controls_compression(head: *const c_void) -> bool {
    // SAFETY: the tag fixes the type.
    unsafe {
        nodes(head).any(|(tag, node)| match tag {
            IMAGES => (*node.cast::<Images>()).image_compression_control != vk::TRUE,
            SWAPCHAIN => true,
            _ => false,
        })
    }
}

/// Whether the application enabled presents at absolute times.
///
/// # Safety
/// The chain must be a valid, acyclic VkDeviceCreateInfo chain.
pub(crate) unsafe fn timed(head: *const c_void) -> bool {
    // SAFETY: the tag fixes the type.
    unsafe {
        nodes(head)
            .find(|(tag, _)| *tag == Tag::from_raw(1_000_208_000))
            .map(|(_, node)| &*node.cast::<Timing>())
            .is_some_and(|node| node.timing == vk::TRUE && node.absolute == vk::TRUE)
    }
}

#[repr(C, align(16))]
struct Block([MaybeUninit<u8>; 16]);

/// What has to be switched on. The device supports all of it.
#[derive(Default, Clone, Copy)]
pub(crate) struct Needs {
    pub timeline: bool,
    pub maintenance: bool,
    /// Only for the timing of copies. It stays off if the chain prevents it.
    pub host_query_reset: bool,
    /// The controls for display images without compression.
    pub uncompressed: bool,
    /// Extended formats for storage images.
    pub storage: bool,
    pub fp16: bool,
    pub sleet: Option<Support>,
}

impl Needs {
    fn has(&self, need: Need) -> bool {
        match need {
            Need::Timeline => self.timeline,
            Need::Maintenance => self.maintenance,
            Need::HostReset => self.host_query_reset,
            Need::Images | Need::Swapchain => self.uncompressed,
            Need::Storage => self.storage,
            Need::Half => self.fp16,
            Need::Model | Need::Scope | Need::Matrix => self.sleet.is_some_and(|s| s.matrices),
            Need::Control => self.sleet.is_some_and(|s| s.lanes == Lanes::Required),
        }
    }
}

/// One feature.
#[derive(Clone, Copy)]
pub(crate) enum Need {
    Timeline,
    Maintenance,
    HostReset,
    Images,
    Swapchain,
    Storage,
    Half,
    Model,
    Scope,
    Matrix,
    Control,
}
const NEEDS: usize = Need::Control as usize + 1;

/// Every node that has one of them, and where in it.
const PLACES: [(Tag, Need, usize); 17] = [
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
        IMAGES,
        Need::Images,
        offset_of!(Images, image_compression_control),
    ),
    (
        SWAPCHAIN,
        Need::Swapchain,
        offset_of!(Swapchain, image_compression_control_swapchain),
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
const IMAGES: Tag = Tag::PHYSICAL_DEVICE_IMAGE_COMPRESSION_CONTROL_FEATURES_EXT;
const SWAPCHAIN: Tag = Tag::PHYSICAL_DEVICE_IMAGE_COMPRESSION_CONTROL_SWAPCHAIN_FEATURES_EXT;

/// What the chain says about one of them.
#[derive(Clone, Copy, Default)]
struct Bit {
    needed: bool,
    seen: bool,
    enabled: bool,
    /// Where the copy has to switch it on, in bytes.
    edit: Option<usize>,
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

/// How to switch on what is needed for one device creation.
pub(crate) struct Changes {
    bits: [Bit; NEEDS],
    /// How many blocks of the chain have to be copied for the edits.
    length: usize,
}

impl Changes {
    /// None if the request cannot be changed: a needed feature is there twice,
    /// or it is off behind a node of unknown size, which cannot be copied.
    ///
    /// # Safety
    /// The chain must be valid and acyclic.
    pub(crate) unsafe fn find(info: &vk::DeviceCreateInfo<'_>, needs: Needs) -> Option<Self> {
        let mut bits = [Bit::default(); NEEDS];
        for (_, need, _) in PLACES {
            bits[need as usize].needed = needs.has(need);
        }
        let mut copied = 0;
        // None after a node of unknown size.
        let mut length = Some(0usize);
        // SAFETY: the tag fixes the type that has the feature.
        for (tag, node) in unsafe { nodes(info.p_next) } {
            let start = length;
            length = length.and_then(|n| n.checked_add(device_sizes::size(tag)?.div_ceil(16)));
            for (_, need, offset) in PLACES.iter().filter(|(place, ..)| *place == tag) {
                let bit = &mut bits[*need as usize];
                // We report these two features even when the game alone
                // enabled them. Conflicting nodes cannot give one answer.
                if !needs.has(*need) && !matches!(need, Need::Timeline | Need::Maintenance) {
                    continue;
                }
                if bit.seen {
                    return None;
                }
                bit.seen = true;
                // SAFETY: as above.
                let value = unsafe { node.cast::<u8>().add(*offset).cast::<vk::Bool32>().read() };
                bit.enabled = value == vk::TRUE;
                if bit.needed && !bit.enabled {
                    if matches!(need, Need::HostReset) && length.is_none() {
                        bit.needed = false;
                        continue;
                    }
                    copied = length?;
                    bit.edit = Some(start? * 16 + offset);
                }
            }
        }
        // VUID-VkDeviceCreateInfo-pNext-00373 forbids specifying both.
        let storage = bits[Need::Storage as usize];
        if storage.needed && storage.seen && !info.p_enabled_features.is_null() {
            return None;
        }
        Some(Self {
            bits,
            length: copied,
        })
    }

    /// Whether the device has the feature with these changes.
    pub(crate) fn enabled(&self, need: Need) -> bool {
        let bit = self.bits[need as usize];
        bit.enabled || bit.needed
    }

    /// Hand on the request with the changes.
    ///
    /// # Safety
    /// This must be the request of `find`, apart from the queues and extension
    /// names. The loader link must already be advanced. The callback must not
    /// retain pointers to the temporary copies.
    pub(crate) unsafe fn apply(
        &self,
        info: &vk::DeviceCreateInfo<'_>,
        lower: impl FnOnce(&vk::DeviceCreateInfo<'_>) -> Status,
    ) -> Status {
        let mut info = *info;
        // Lives until the callback has returned.
        let mut storage;
        if self.length > 0 {
            // SAFETY: the same chain and its length.
            match unsafe { copy(info.p_next.cast(), self.length) } {
                Some(copied) => storage = copied,
                None => return Status::ERROR_OUT_OF_HOST_MEMORY,
            }
            let base = storage.as_mut_ptr().cast::<u8>();
            for edit in self.bits.iter().filter_map(|b| b.edit) {
                // SAFETY: `find` placed every edit inside of the copied nodes.
                unsafe { base.add(edit).cast::<vk::Bool32>().write(vk::TRUE) };
            }
            info.p_next = base.cast_const().cast();
        }
        // Never add a standalone node for what a promoted one already has.
        let missing = |need: Need| {
            let bit = self.bits[need as usize];
            bit.needed && !bit.seen
        };
        let mut timeline = Timeline::default().timeline_semaphore(true);
        let mut maintenance = Maintenance::default().swapchain_maintenance1(true);
        let mut host_reset = HostReset::default().host_query_reset(true);
        let mut images = Images::default().image_compression_control(true);
        let mut swapchain = Swapchain::default().image_compression_control_swapchain(true);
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
            (Need::Images, ptr::from_mut(&mut images).cast()),
            (Need::Swapchain, ptr::from_mut(&mut swapchain).cast()),
            (Need::Half, ptr::from_mut(&mut half).cast()),
            (Need::Model, ptr::from_mut(&mut memory).cast()),
            (Need::Matrix, ptr::from_mut(&mut matrix).cast()),
            (Need::Control, ptr::from_mut(&mut sizes).cast()),
        ] {
            if missing(need) {
                // SAFETY: the node is a local of this call and starts with the
                // common header.
                unsafe { (*node).p_next = info.p_next.cast() };
                info.p_next = node.cast_const().cast();
            }
        }
        // SAFETY: the application's features are readable through creation.
        let game = unsafe { info.p_enabled_features.as_ref() };
        let features = game
            .copied()
            .unwrap_or_default()
            .shader_storage_image_extended_formats(true);
        if missing(Need::Storage) {
            info.p_enabled_features = &features;
        }
        lower(&info)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One creation. The callback gets the lower request.
    unsafe fn change(
        info: &vk::DeviceCreateInfo<'_>,
        needs: Needs,
        lower: impl FnOnce(&vk::DeviceCreateInfo<'_>, &Changes) -> Status,
    ) -> Status {
        // SAFETY: the tests keep their nodes alive.
        unsafe {
            match Changes::find(info, needs) {
                Some(changes) => changes.apply(info, |copy| lower(copy, &changes)),
                None => Status::ERROR_INITIALIZATION_FAILED,
            }
        }
    }

    /// What the renderer needs on every device.
    fn renderer(fp16: bool, sleet: Option<Support>) -> Needs {
        Needs {
            storage: true,
            fp16,
            sleet,
            ..Needs::default()
        }
    }

    #[test]
    fn only_control_over_the_swapchain_belongs_to_the_game() {
        for (image, swapchain, expected) in [
            (None, false, false),
            (Some(true), false, false),
            (Some(false), false, true),
            (None, true, true),
            (Some(true), true, true),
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
            assert_eq!(unsafe { controls_compression(app.p_next) }, expected);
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
                let result = change(
                    &request,
                    renderer(false, support(lanes, false)),
                    |copy, _| {
                        let node = copy.p_next.cast::<Header>();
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
                    },
                );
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
            change(
                &request,
                renderer(true, support(Lanes::Native, true)),
                |copy, _| {
                    let m = &*copy.p_next.cast::<Matrix>();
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
                },
            )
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
        let needs = Needs {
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
                let request = vk::DeviceCreateInfo {
                    p_next: input.cast(),
                    ..Default::default()
                };
                let result = change(&request, needs, |copy, changes| {
                    assert!(changes.enabled(Need::HostReset));
                    assert!(copy.p_enabled_features.is_null());
                    let node = copy.p_next.cast::<Header>();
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
            let request = vk::DeviceCreateInfo {
                p_next: ptr::from_ref(&blocked).cast(),
                ..Default::default()
            };
            let result = change(&request, needs, |copy, changes| {
                assert_eq!(copy.p_next, request.p_next);
                assert!(!changes.enabled(Need::HostReset));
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
                let result = change(&request, renderer(true, None), |prepared, _| {
                    let node = prepared.p_next.cast::<Header>();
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
                change(&request, renderer(false, None), |copy, _| {
                    assert!(!ptr::eq(copy, &request));
                    assert_eq!(copy.p_next, request.p_next);
                    let enabled = copy.p_enabled_features;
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
            change(&request, renderer(false, None), |copy, _| {
                assert!(copy.p_enabled_features.is_null());
                assert_ne!(copy.p_next, request.p_next);
                let prefix = &*copy.p_next.cast::<Timeline>();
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
                change(&request, renderer(false, None), |copy, _| {
                    assert!(enabled);
                    assert_eq!(copy.p_next, request.p_next);
                    assert!(copy.p_enabled_features.is_null());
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
                change(&request, renderer(false, None), |_, _| {
                    panic!("unexpected creation")
                })
            };
            assert_eq!(result, Status::ERROR_INITIALIZATION_FAILED);
        }
    }
}
