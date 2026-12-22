// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! DXVK and VKD3D-Proton ask for optional presentation timing when they create
//! a swapchain. With VSync they then attach a timing request to every present
//! and read it back by present ID. Such a present has to reach the driver
//! before the call returns, so the game would wait for the real output that
//! frame generation holds back. Report no timing. They pace themselves by
//! waits on present IDs instead.
use super::{contain, dispatch_key, mem, vk, Handle, Status, FAILED, INSTANCES};
use ash::vk::StructureType as Tag;
use fgvk_policy::profile::Output;
use std::{
    io::Write,
    sync::{Once, OnceLock},
};

const TIMING: Tag = Tag::from_raw(1_000_208_008);

/// VkPresentTimingSurfaceCapabilitiesEXT, newer than the bindings.
#[repr(C)]
pub(in crate::layer) struct Timing {
    s_type: Tag,
    p_next: *mut std::ffi::c_void,
    supported: vk::Bool32,
    absolute: vk::Bool32,
    relative: vk::Bool32,
    stages: vk::Flags,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            s_type: TIMING,
            p_next: std::ptr::null_mut(),
            supported: vk::FALSE,
            absolute: vk::FALSE,
            relative: vk::FALSE,
            stages: 0,
        }
    }
}

impl Timing {
    /// The first pixel leaving for the display, or else becoming visible.
    pub(in crate::layer) fn stage(&self) -> Option<vk::Flags> {
        [4, 8]
            .into_iter()
            .find(|stage| self.stages & stage != 0)
            .filter(|_| self.supported == vk::TRUE && self.absolute == vk::TRUE)
    }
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

/// Report no presentation timing.
///
/// # Safety
/// The output chain is valid for vkGetPhysicalDeviceSurfaceCapabilities2KHR.
unsafe fn withhold(caps: &mut vk::SurfaceCapabilities2KHR<'_>) -> bool {
    // SAFETY: every node starts with the common header, and its tag fixes
    // the type.
    unsafe {
        let mut next = caps.p_next.cast::<vk::BaseOutStructure<'_>>();
        while let Some(node) = next.as_mut() {
            if node.s_type == TIMING {
                let timing = &mut *next.cast::<Timing>();
                let offered = timing.supported != vk::FALSE;
                timing.supported = vk::FALSE;
                timing.absolute = vk::FALSE;
                timing.relative = vk::FALSE;
                timing.stages = 0;
                return offered;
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
            if status == Status::SUCCESS && withhold(&mut *caps) {
                static REPORTED: Once = Once::new();
                REPORTED.call_once(|| {
                    let _ = writeln!(
                        std::io::stderr(),
                        "framegen-vulkan: optional present timing withheld from the game"
                    );
                });
            }
            status
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timing_is_withheld_behind_other_nodes() {
        for offered in [1, 0] {
            let mut timing = Timing {
                s_type: TIMING,
                p_next: std::ptr::null_mut(),
                supported: offered,
                absolute: offered,
                relative: offered,
                stages: 7 * offered,
            };
            let mut first = vk::SurfacePresentScalingCapabilitiesEXT {
                p_next: std::ptr::from_mut(&mut timing).cast(),
                ..Default::default()
            };
            let mut caps = vk::SurfaceCapabilities2KHR {
                p_next: std::ptr::from_mut(&mut first).cast(),
                ..Default::default()
            };
            // SAFETY: the chain is live and correctly tagged.
            assert_eq!(unsafe { withhold(&mut caps) }, offered == 1);
            assert_eq!([timing.supported, timing.absolute, timing.relative], [0; 3]);
            assert_eq!(timing.stages, 0);
        }
        let stage = |absolute, stages| {
            let supported = vk::TRUE;
            Timing {
                supported,
                absolute,
                stages,
                ..Default::default()
            }
            .stage()
        };
        assert_eq!(
            [stage(1, 5), stage(1, 8), stage(1, 3), stage(0, 5)],
            [Some(4), Some(8), None, None]
        );
        // SAFETY: an empty chain is valid.
        assert!(!unsafe { withhold(&mut Default::default()) });
    }
}
