// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! Mesa selects its WSI override below the Vulkan layer. Mirror that choice
//! for the worker without changing the game's swapchain or present chains.
use ash::vk::{self, DriverId, PresentModeKHR as Mode};

#[derive(Clone, Copy)]
pub(super) struct Override {
    requested: Mode,
    modes: vk::PFN_vkGetPhysicalDeviceSurfacePresentModesKHR,
}

impl Override {
    pub(super) fn new(
        value: &str,
        driver: impl FnOnce() -> Option<DriverId>,
        modes: impl FnOnce() -> Option<vk::PFN_vkGetPhysicalDeviceSurfacePresentModesKHR>,
    ) -> Option<Self> {
        let requested = match value {
            "fifo" => Mode::FIFO,
            "relaxed" => Mode::FIFO_RELAXED,
            "mailbox" => Mode::MAILBOX,
            "immediate" => Mode::IMMEDIATE,
            _ => return None,
        };
        match driver()? {
            DriverId::MESA_RADV
            | DriverId::INTEL_OPEN_SOURCE_MESA
            | DriverId::MESA_LLVMPIPE
            | DriverId::MESA_TURNIP
            | DriverId::MESA_V3DV
            | DriverId::MESA_PANVK
            | DriverId::MESA_VENUS
            | DriverId::MESA_DOZEN
            | DriverId::MESA_NVK
            | DriverId::IMAGINATION_OPEN_SOURCE_MESA
            | DriverId::MESA_AGXV => Some(Self {
                requested,
                modes: modes()?,
            }),
            _ => None,
        }
    }

    pub(super) fn resolve(
        self,
        physical: vk::PhysicalDevice,
        app: &vk::SwapchainCreateInfoKHR<'_>,
    ) -> Option<Mode> {
        // Mesa tests the surface, even when the game declared a smaller set
        // of modes for dynamic switching. Leave an inconclusive query alone.
        let supported = supported(self.modes, physical, app.surface, self.requested)?;
        // Mesa suppresses later mode switches for any recognized override.
        // An unsupported one therefore pins the initial application mode.
        Some(if supported {
            self.requested
        } else {
            app.present_mode
        })
    }
}

pub(super) fn supported(
    query: vk::PFN_vkGetPhysicalDeviceSurfacePresentModesKHR,
    physical: vk::PhysicalDevice,
    surface: vk::SurfaceKHR,
    requested: Mode,
) -> Option<bool> {
    let mut modes = [Mode::default(); 16];
    let mut count = modes.len() as u32;
    // SAFETY: the physical device and surface are live during creation.
    // count is the capacity of the initialized output array.
    let status = unsafe { query(physical, surface, &mut count, modes.as_mut_ptr()) };
    if status != vk::Result::SUCCESS || count == 0 {
        return None;
    }
    Some(modes.get(..count as usize)?.contains(&requested))
}

#[cfg(test)]
mod tests {
    use super::*;

    unsafe extern "system" fn surface_modes(
        _: vk::PhysicalDevice,
        _: vk::SurfaceKHR,
        count: *mut u32,
        out: *mut Mode,
    ) -> vk::Result {
        let supported = [Mode::FIFO, Mode::MAILBOX, Mode::IMMEDIATE];
        // SAFETY: resolve provides a writable count and the indicated capacity.
        unsafe {
            if (*count as usize) < supported.len() {
                return vk::Result::INCOMPLETE;
            }
            out.copy_from_nonoverlapping(supported.as_ptr(), supported.len());
            *count = supported.len() as u32;
        }
        vk::Result::SUCCESS
    }

    #[test]
    fn mesa_uses_surface_modes_and_pins_the_initial_mode_on_fallback() {
        let declared = [Mode::MAILBOX];
        let mut group = vk::SwapchainPresentModesCreateInfoEXT::default().present_modes(&declared);
        let app = vk::SwapchainCreateInfoKHR::default()
            .present_mode(Mode::MAILBOX)
            .push_next(&mut group);
        let resolve = |value| {
            Override::new(value, || Some(DriverId::MESA_RADV), || Some(surface_modes))?
                .resolve(vk::PhysicalDevice::null(), &app)
        };
        assert_eq!(resolve("fifo"), Some(Mode::FIFO));
        assert_eq!(resolve("immediate"), Some(Mode::IMMEDIATE));
        assert_eq!(resolve("mailbox"), Some(Mode::MAILBOX));
        assert_eq!(resolve("relaxed"), Some(Mode::MAILBOX));
        assert_eq!(resolve("FIFO"), None);
        assert_eq!(resolve("fifo_relaxed"), None);
        assert_eq!(resolve(""), None);
        assert_eq!(app.present_mode, Mode::MAILBOX);
    }

    #[test]
    fn no_override_on_other_drivers_or_when_queries_are_unavailable() {
        for id in [
            None,
            Some(DriverId::AMD_OPEN_SOURCE),
            Some(DriverId::AMD_PROPRIETARY),
            Some(DriverId::NVIDIA_PROPRIETARY),
        ] {
            assert!(Override::new("fifo", || id, || panic!("not Mesa")).is_none());
        }
        assert!(Override::new("fifo", || Some(DriverId::MESA_NVK), || None).is_none());
    }

    #[test]
    fn incomplete_surface_query_does_not_pin_a_mode() {
        unsafe extern "system" fn incomplete(
            _: vk::PhysicalDevice,
            _: vk::SurfaceKHR,
            _: *mut u32,
            _: *mut Mode,
        ) -> vk::Result {
            vk::Result::INCOMPLETE
        }
        let forced = Override::new(
            "relaxed",
            || Some(DriverId::INTEL_OPEN_SOURCE_MESA),
            || Some(incomplete),
        )
        .unwrap();
        assert_eq!(forced.requested, Mode::FIFO_RELAXED);
        assert_eq!(
            forced.resolve(vk::PhysicalDevice::null(), &Default::default()),
            None
        );
    }
}
