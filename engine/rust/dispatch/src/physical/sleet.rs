// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Device-side contract of the prebuilt Sleet provider.
use super::{vk, Commands, Instance, Physical};
use ash::vk::{ShaderStageFlags as Stages, SubgroupFeatureFlags as Ops};

fn group_ok(group: &vk::PhysicalDeviceSubgroupProperties<'_>) -> bool {
    group.subgroup_size == 32
        && group.supported_stages.contains(Stages::COMPUTE)
        && group
            .supported_operations
            .contains(Ops::BASIC | Ops::ARITHMETIC | Ops::SHUFFLE | Ops::SHUFFLE_RELATIVE)
}

fn shape_ok(shape: &vk::CooperativeMatrixPropertiesKHR<'_>) -> bool {
    [shape.m_size, shape.n_size, shape.k_size] == [16; 3]
        && shape.saturating_accumulation == vk::FALSE
        && shape.scope == vk::ScopeKHR::SUBGROUP
        && [shape.a_type, shape.b_type, shape.c_type, shape.result_type]
            == [vk::ComponentTypeKHR::FLOAT16; 4]
}

impl Commands {
    /// # Safety
    /// The instance must own this device and request Vulkan 1.3. The caller
    /// checked shaderFloat16 support when the profile requests half precision.
    pub(crate) unsafe fn sleet_supported(
        &self,
        instance: &Instance,
        caps: &Physical,
        half: bool,
    ) -> bool {
        if caps.vendor != 0x10de || caps.api_version < vk::API_VERSION_1_3 {
            return false;
        }
        let (Some(props), Some(features)) = (self.properties, self.features) else {
            return false;
        };
        let mut group = vk::PhysicalDeviceSubgroupProperties::default();
        // SAFETY: all chains belong to the physical device's instance and are
        // valid until the corresponding synchronous query returns.
        unsafe {
            props(
                caps.handle,
                &mut vk::PhysicalDeviceProperties2::default().push_next(&mut group),
            );
            if !group_ok(&group) {
                return false;
            }
            if !half {
                return true;
            }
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
    fn subgroup_and_matrix_must_match_the_provider() {
        let mut group = vk::PhysicalDeviceSubgroupProperties::default()
            .subgroup_size(32)
            .supported_stages(Stages::COMPUTE)
            .supported_operations(
                Ops::BASIC | Ops::ARITHMETIC | Ops::SHUFFLE | Ops::SHUFFLE_RELATIVE,
            );
        assert!(group_ok(&group));
        group.subgroup_size = 64;
        assert!(!group_ok(&group));
        group.subgroup_size = 32;
        group.supported_operations &= !Ops::SHUFFLE_RELATIVE;
        assert!(!group_ok(&group));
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
