// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Device-side contract of the prebuilt Sleet provider.
use super::{vk, Commands, Instance, Physical};
use crate::backend::{Lanes, Support};
use ash::vk::{ShaderStageFlags as Stages, SubgroupFeatureFlags as Ops};
use fgvk_backend::flow::LANES;

/// How compute pipelines get subgroups of 32 with every operation in use.
/// `control` is the device's subgroupSizeControl feature.
fn lanes(
    group: &vk::PhysicalDeviceSubgroupProperties<'_>,
    sizes: &vk::PhysicalDeviceSubgroupSizeControlProperties<'_>,
    control: bool,
) -> Option<Lanes> {
    let operations = Ops::BASIC | Ops::ARITHMETIC | Ops::SHUFFLE | Ops::SHUFFLE_RELATIVE;
    let range = sizes.min_subgroup_size..=sizes.max_subgroup_size;
    if !group.supported_stages.contains(Stages::COMPUTE)
        || !group.supported_operations.contains(operations)
        || !range.contains(&LANES)
    {
        None
    } else if range == (LANES..=LANES) {
        Some(Lanes::Native)
    } else {
        // The largest workgroups that the model cannot do without have 256
        // invocations.
        (control
            && sizes
                .required_subgroup_size_stages
                .contains(Stages::COMPUTE)
            && sizes.max_compute_workgroup_subgroups >= 256 / LANES)
            .then_some(Lanes::Required)
    }
}

/// Whether the check of the fitted motion can run, with 512 invocations in a
/// workgroup. Every device allows the 8 KB that they share.
fn wide(
    limits: &vk::PhysicalDeviceLimits,
    sizes: &vk::PhysicalDeviceSubgroupSizeControlProperties<'_>,
    lanes: Lanes,
) -> bool {
    limits.max_compute_work_group_invocations >= 512
        && limits.max_compute_work_group_size[0] >= 32
        && limits.max_compute_work_group_size[1] >= 16
        && (lanes == Lanes::Native || sizes.max_compute_workgroup_subgroups >= 512 / LANES)
}

// The HUD inference pass shares two arrays of f32vec4 pairs. Input
// preparation uses 16x16 threads and half_luma writes five storage images.
fn fits(limits: &vk::PhysicalDeviceLimits) -> bool {
    limits.max_compute_shared_memory_size >= (400 + 324) * 4 * 8
        && limits.max_compute_work_group_invocations >= 256
        && limits.max_per_stage_descriptor_storage_images >= 5
}

fn shape_ok(shape: &vk::CooperativeMatrixPropertiesKHR<'_>) -> bool {
    [shape.m_size, shape.n_size, shape.k_size] == [16; 3]
        && shape.saturating_accumulation == vk::FALSE
        && shape.scope == vk::ScopeKHR::SUBGROUP
        && [shape.a_type, shape.b_type, shape.c_type, shape.result_type]
            == [vk::ComponentTypeKHR::FLOAT16; 4]
}

impl Commands {
    /// None if the device cannot run the built-in model.
    ///
    /// # Safety
    /// The instance must own this device and request Vulkan 1.3. The caller
    /// checked shaderFloat16 support when the profile requests half precision.
    pub(crate) unsafe fn sleet_support(
        &self,
        instance: &Instance,
        caps: &Physical,
        half: bool,
    ) -> Option<Support> {
        if caps.api_version < vk::API_VERSION_1_3 {
            return None;
        }
        let (Some(props), Some(features)) = (self.properties, self.features) else {
            return None;
        };
        let mut group = vk::PhysicalDeviceSubgroupProperties::default();
        let mut sizes = vk::PhysicalDeviceSubgroupSizeControlProperties::default();
        let mut control = vk::PhysicalDeviceSubgroupSizeControlFeatures::default();
        // SAFETY: all chains belong to the physical device's instance and are
        // valid until the corresponding synchronous query returns.
        unsafe {
            let mut all = vk::PhysicalDeviceProperties2::default()
                .push_next(&mut group)
                .push_next(&mut sizes);
            props(caps.handle, &mut all);
            let limits = all.properties.limits;
            if !fits(&limits) {
                return None;
            }
            features(
                caps.handle,
                &mut vk::PhysicalDeviceFeatures2::default().push_next(&mut control),
            );
            let lanes = lanes(&group, &sizes, control.subgroup_size_control == vk::TRUE)?;
            let matrices = half && self.matrices(instance, caps, props, features);
            let wide = wide(&limits, &sizes, lanes);
            Some(Support {
                lanes,
                matrices,
                wide,
            })
        }
    }

    /// Whether the device has the matrices of Sleet's 16-bit variants.
    ///
    /// # Safety
    /// As for sleet_support.
    unsafe fn matrices(
        &self,
        instance: &Instance,
        caps: &Physical,
        props: vk::PFN_vkGetPhysicalDeviceProperties2,
        features: vk::PFN_vkGetPhysicalDeviceFeatures2,
    ) -> bool {
        // SAFETY: as in the caller.
        unsafe {
            if !crate::extensions::has(&caps.extensions, ash::khr::cooperative_matrix::NAME) {
                return false;
            }
            let mut stages = vk::PhysicalDeviceCooperativeMatrixPropertiesKHR::default();
            props(
                caps.handle,
                &mut vk::PhysicalDeviceProperties2::default().push_next(&mut stages),
            );
            let mut core = vk::PhysicalDeviceVulkan12Features::default();
            let mut matrix = vk::PhysicalDeviceCooperativeMatrixFeaturesKHR::default();
            features(
                caps.handle,
                &mut vk::PhysicalDeviceFeatures2::default()
                    .push_next(&mut core)
                    .push_next(&mut matrix),
            );
            if !stages
                .cooperative_matrix_supported_stages
                .contains(Stages::COMPUTE)
                || matrix.cooperative_matrix != vk::TRUE
                || core.vulkan_memory_model != vk::TRUE
                || core.vulkan_memory_model_device_scope != vk::TRUE
            {
                return false;
            }
            let Some(raw) = (instance.get_proc)(
                instance.handle,
                c"vkGetPhysicalDeviceCooperativeMatrixPropertiesKHR".as_ptr(),
            ) else {
                return false;
            };
            let enumerate: vk::PFN_vkGetPhysicalDeviceCooperativeMatrixPropertiesKHR =
                std::mem::transmute(raw);
            let mut n = 0;
            if enumerate(caps.handle, &mut n, std::ptr::null_mut()) != vk::Result::SUCCESS
                || !(1..=4096).contains(&n)
            {
                return false;
            }
            let mut shapes = vec![vk::CooperativeMatrixPropertiesKHR::default(); n as usize];
            enumerate(caps.handle, &mut n, shapes.as_mut_ptr()) == vk::Result::SUCCESS
                && shapes
                    .get(..n as usize)
                    .is_some_and(|returned| returned.iter().any(shape_ok))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn the_check_needs_large_workgroups() {
        let limits = |invocations, x, y| vk::PhysicalDeviceLimits {
            max_compute_work_group_invocations: invocations,
            max_compute_work_group_size: [x, y, 64],
            ..Default::default()
        };
        let sizes = |most| {
            vk::PhysicalDeviceSubgroupSizeControlProperties::default()
                .max_compute_workgroup_subgroups(most)
        };
        assert!(wide(&limits(1024, 1024, 1024), &sizes(16), Lanes::Required));
        assert!(!wide(
            &limits(1024, 1024, 1024),
            &sizes(15),
            Lanes::Required
        ));
        // The size is not requested there, so its limit does not apply.
        assert!(wide(&limits(512, 32, 16), &sizes(0), Lanes::Native));
        assert!(!wide(&limits(511, 1024, 1024), &sizes(16), Lanes::Native));
        assert!(!wide(&limits(1024, 31, 1024), &sizes(16), Lanes::Native));
        assert!(!wide(&limits(1024, 1024, 15), &sizes(16), Lanes::Native));
    }

    #[test]
    fn mandatory_resources_are_independent_of_wide_groups() {
        let limits = vk::PhysicalDeviceLimits {
            max_compute_shared_memory_size: 23168,
            max_compute_work_group_invocations: 256,
            max_per_stage_descriptor_storage_images: 5,
            ..Default::default()
        };
        assert!(fits(&limits));
        assert!(!fits(&vk::PhysicalDeviceLimits {
            max_compute_shared_memory_size: 23167,
            ..limits
        }));
        assert!(!fits(&vk::PhysicalDeviceLimits {
            max_compute_work_group_invocations: 255,
            ..limits
        }));
        assert!(!fits(&vk::PhysicalDeviceLimits {
            max_per_stage_descriptor_storage_images: 4,
            ..limits
        }));
    }

    #[test]
    fn subgroup_and_matrix_must_match_the_provider() {
        let mut group = vk::PhysicalDeviceSubgroupProperties::default()
            .supported_stages(Stages::COMPUTE)
            .supported_operations(
                Ops::BASIC | Ops::ARITHMETIC | Ops::SHUFFLE | Ops::SHUFFLE_RELATIVE,
            );
        let sizes = |min, max| {
            vk::PhysicalDeviceSubgroupSizeControlProperties::default()
                .min_subgroup_size(min)
                .max_subgroup_size(max)
                .max_compute_workgroup_subgroups(8)
                .required_subgroup_size_stages(Stages::COMPUTE)
        };
        // NVIDIA, AMD and Intel.
        assert_eq!(lanes(&group, &sizes(32, 32), false), Some(Lanes::Native));
        assert_eq!(lanes(&group, &sizes(32, 64), true), Some(Lanes::Required));
        assert_eq!(lanes(&group, &sizes(8, 32), true), Some(Lanes::Required));
        assert_eq!(lanes(&group, &sizes(32, 64), false), None);
        assert_eq!(lanes(&group, &sizes(4, 16), true), None);
        let fixed = sizes(32, 64).required_subgroup_size_stages(Stages::FRAGMENT);
        assert_eq!(lanes(&group, &fixed, true), None);
        let few = sizes(32, 64).max_compute_workgroup_subgroups(4);
        assert_eq!(lanes(&group, &few, true), None);
        group.supported_operations &= !Ops::SHUFFLE_RELATIVE;
        assert_eq!(lanes(&group, &sizes(32, 32), true), None);
        let f = vk::ComponentTypeKHR::FLOAT16;
        let shape = vk::CooperativeMatrixPropertiesKHR::default()
            .m_size(16)
            .n_size(16)
            .k_size(16)
            .scope(vk::ScopeKHR::SUBGROUP)
            .a_type(f)
            .b_type(f)
            .c_type(f)
            .result_type(f);
        assert!(shape_ok(&shape));
        assert!(!shape_ok(&shape.saturating_accumulation(true)));
        assert!(!shape_ok(&shape.result_type(vk::ComponentTypeKHR::FLOAT32)));
        assert!(!shape_ok(&shape.k_size(8)));
    }
}
