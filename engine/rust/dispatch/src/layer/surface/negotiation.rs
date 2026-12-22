// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! DXVK queries optional presentation timing before it chooses a swapchain
//! mode, and a swapchain that uses it needs the driver. Report none when
//! direct output will be preferred, as negotiateDmabufTiming does.
use super::{contain, dispatch_key, mem, vk, Handle, Origins, Status, FAILED, INSTANCES};
use ash::vk::StructureType as Tag;
use fgvk_policy::profile::Output;
use std::{io::Write, sync::OnceLock};

const TIMING: Tag = Tag::from_raw(1_000_208_008);

/// VkPresentTimingSurfaceCapabilitiesEXT, newer than the bindings.
#[repr(C)]
struct Timing {
    s_type: Tag,
    p_next: *mut std::ffi::c_void,
    supported: vk::Bool32,
    absolute: vk::Bool32,
    relative: vk::Bool32,
    stages: vk::Flags,
}

/// The startup profile's choice. Every device of the process shares it.
static CHOSEN: OnceLock<Output> = OnceLock::new();

pub(in crate::layer) fn choose_output(output: Output) {
    let _ = CHOSEN.set(output);
}

fn chosen() -> Output {
    CHOSEN.get().copied().unwrap_or_default()
}

fn switch(name: &str) -> Option<bool> {
    std::env::var_os(name).map(|value| value != "0")
}

/// The user has not turned direct output off. Published builds are 64-bit.
pub(in crate::layer) fn direct_output() -> bool {
    cfg!(target_pointer_width = "64") && chosen().direct(switch("FGVK_DMABUF"))
}

/// Vulkan presentation from the compute queue comes before direct output.
pub(in crate::layer) fn compute_output() -> bool {
    chosen().compute(switch("FGVK_COMPUTE_PRESENT"))
}

impl Origins {
    fn prefers_direct(&self, physical: vk::PhysicalDevice, surface: vk::SurfaceKHR) -> bool {
        self.direct.lock().unwrap().contains(&physical)
            && self
                .binding(surface)
                .is_some_and(|b| b.active() || !compute_output() && b.unclaimed())
    }
}

/// Clear the timing node unless the query names another present mode.
///
/// # Safety
/// Both chains are valid for vkGetPhysicalDeviceSurfaceCapabilities2KHR.
unsafe fn withhold(
    info: &vk::PhysicalDeviceSurfaceInfo2KHR<'_>,
    caps: &mut vk::SurfaceCapabilities2KHR<'_>,
) -> bool {
    // SAFETY: every node starts with the common header, and its tag fixes
    // the type.
    unsafe {
        let mut next = info.p_next.cast::<vk::BaseInStructure<'_>>();
        while let Some(node) = next.as_ref() {
            if node.s_type == Tag::SURFACE_PRESENT_MODE_EXT {
                let scope = &*next.cast::<vk::SurfacePresentModeEXT<'_>>();
                if scope.present_mode != vk::PresentModeKHR::IMMEDIATE {
                    return false;
                }
            }
            next = node.p_next;
        }
        let mut next = caps.p_next.cast::<vk::BaseOutStructure<'_>>();
        while let Some(node) = next.as_mut() {
            if node.s_type == TIMING {
                let timing = &mut *next.cast::<Timing>();
                timing.supported = vk::FALSE;
                timing.absolute = vk::FALSE;
                timing.relative = vk::FALSE;
                timing.stages = 0;
                return true;
            }
            next = node.p_next;
        }
    }
    false
}

pub(super) unsafe extern "system" fn capabilities(
    physical: vk::PhysicalDevice,
    info: *const vk::PhysicalDeviceSurfaceInfo2KHR<'_>,
    caps: *mut vk::SurfaceCapabilities2KHR<'_>,
) -> Status {
    contain(FAILED, || {
        // SAFETY: the arguments are forwarded unchanged. Only a successful
        // query's own output chain is edited.
        unsafe {
            let Some(state) = INSTANCES.get(dispatch_key(physical.as_raw())) else {
                return FAILED;
            };
            let Some(lower) = (state.lower.get_proc)(
                state.lower.handle,
                c"vkGetPhysicalDeviceSurfaceCapabilities2KHR".as_ptr(),
            ) else {
                return FAILED;
            };
            let lower = mem::transmute::<
                unsafe extern "system" fn(),
                vk::PFN_vkGetPhysicalDeviceSurfaceCapabilities2KHR,
            >(lower);
            let status = lower(physical, info, caps);
            if status == Status::SUCCESS
                && !(*caps).p_next.is_null()
                && state.origins.prefers_direct(physical, (*info).surface)
                && withhold(&*info, &mut *caps)
            {
                let _ = writeln!(
                    std::io::stderr(),
                    "framegen-vulkan: DMA-BUF negotiation: DXVK optional present timing disabled"
                );
            }
            status
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timing_is_withheld_except_for_another_present_mode() {
        let query = |mode: Option<vk::PresentModeKHR>| {
            let mut scope = vk::SurfacePresentModeEXT::default();
            let mut info = vk::PhysicalDeviceSurfaceInfo2KHR::default();
            if let Some(mode) = mode {
                scope.present_mode = mode;
                info = info.push_next(&mut scope);
            }
            let mut timing = Timing {
                s_type: TIMING,
                p_next: std::ptr::null_mut(),
                supported: 1,
                absolute: 1,
                relative: 1,
                stages: 7,
            };
            let mut caps = vk::SurfaceCapabilities2KHR {
                p_next: std::ptr::from_mut(&mut timing).cast(),
                ..Default::default()
            };
            // SAFETY: both chains are live and correctly tagged.
            let changed = unsafe { withhold(&info, &mut caps) };
            assert_eq!(changed, timing.supported == 0 && timing.stages == 0);
            changed
        };
        assert!(query(None));
        assert!(query(Some(vk::PresentModeKHR::IMMEDIATE)));
        assert!(!query(Some(vk::PresentModeKHR::FIFO)));
    }
}
