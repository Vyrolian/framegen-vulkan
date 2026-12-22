// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
use super::{vk, Arc, Factory, State};
use std::io::Write;

#[derive(PartialEq, Debug)]
enum Route {
    Graphics,
    Compute,
    Handoff,
    Nvidia,
}

fn choose(
    support: Option<bool>,
    exception: bool,
    graphics_present: impl FnOnce() -> bool,
) -> Route {
    match support {
        Some(true) => Route::Compute,
        Some(false) if exception => Route::Nvidia,
        Some(false) if graphics_present() => Route::Handoff,
        _ => Route::Graphics,
    }
}

fn nvidia_surface(wayland: bool, env: impl Fn(&str) -> Option<std::ffi::OsString>) -> bool {
    let flag = |key| env(key).is_some_and(|v| v == "1");
    let wsi = flag("ENABLE_GAMESCOPE_WSI");
    let gamescope = wsi
        || flag("STEAM_GAMESCOPE_HDR_SUPPORTED")
        || env("GAMESCOPE_WAYLAND_DISPLAY").is_some_and(|s| !s.is_empty());
    if gamescope {
        wsi && !flag("DISABLE_GAMESCOPE_WSI")
            && env("FGVK_GAMESCOPE_NV_COMPUTE").is_none_or(|v| v != "0")
    } else {
        wayland
    }
}

impl Factory {
    pub(in crate::layer::swapchain) fn for_surface(
        self: &Arc<Self>,
        state: &State,
        app: &vk::SwapchainCreateInfoKHR<'_>,
    ) -> Arc<Self> {
        if crate::layer::ADAPTER.get().is_none() {
            return self.clone();
        }
        let (graphics, compute) = (self.family, self.provider_family);
        let copies = matches!(
            app.image_format,
            vk::Format::R8G8B8A8_UNORM | vk::Format::R16G16B16A16_SFLOAT
        );
        let support = if copies
            && graphics != compute
            && std::env::var("FGVK_COMPUTE_PRESENT").as_deref() != Ok("0")
        {
            self.support.presentation(app.surface, compute)
        } else {
            None
        };
        let exception = support == Some(false)
            && cfg!(target_pointer_width = "64")
            && (graphics, compute) == (0, 2)
            && nvidia_surface(state.origins.wayland(app.surface), |key| {
                std::env::var_os(key)
            })
            && self.support.proprietary_nvidia();
        let route = choose(support, exception, || {
            self.support.presentation(app.surface, graphics) == Some(true)
        });
        if route == Route::Graphics {
            let _ = writeln!(std::io::stderr(), "framegen-vulkan: Rust output route=graphics-wsi generation_family={compute} copy_family={graphics} present_family={graphics} format={:?}", app.image_format);
            return self.clone();
        }
        let compute_wsi = route != Route::Handoff;
        let Some(private) = self.private.compute_output(compute_wsi) else {
            return self.clone();
        };
        if route == Route::Nvidia {
            let _ = writeln!(std::io::stderr(), "framegen-vulkan: NVIDIA compute presentation without advertised support (VUID-vkQueuePresentKHR-pSwapchains-01292), set FGVK_COMPUTE_PRESENT=0 to disable");
        }
        let _ = writeln!(std::io::stderr(), "framegen-vulkan: Rust output route={} generation_family={graphics} copy_family={compute} present_family={} format={:?}",
            if compute_wsi {"compute-wsi"} else {"compute-copy-graphics-wsi"}, if compute_wsi {compute} else {graphics}, app.image_format);
        Arc::new(Self {
            private: Arc::new(private),
            family: compute,
            provider_family: graphics,
            sharing: Some([graphics, compute]),
            ..(**self).clone()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn native_wayland_and_gamescope_are_separate_exceptions() {
        let allowed = |wayland, vars: &[(&str, &str)]| {
            nvidia_surface(wayland, |key| {
                vars.iter()
                    .find(|(name, _)| *name == key)
                    .map(|(_, v)| (*v).into())
            })
        };
        let wsi = ("ENABLE_GAMESCOPE_WSI", "1");
        let skip = ("FGVK_GAMESCOPE_NV_COMPUTE", "0");
        assert!(!allowed(false, &[]));
        assert!(allowed(true, &[skip]));
        assert!(allowed(false, &[wsi]));
        assert!(!allowed(true, &[wsi, skip]));
        assert!(!allowed(true, &[wsi, ("DISABLE_GAMESCOPE_WSI", "1")]));
        assert!(!allowed(true, &[("GAMESCOPE_WAYLAND_DISPLAY", "nested")]));
        assert!(!allowed(true, &[("STEAM_GAMESCOPE_HDR_SUPPORTED", "1")]));
    }

    #[test]
    fn a_failed_query_cannot_trigger_the_driver_exception() {
        assert_eq!(choose(None, true, || panic!()), Route::Graphics);
        assert_eq!(choose(Some(false), true, || panic!()), Route::Nvidia);
        assert_eq!(choose(Some(true), false, || panic!()), Route::Compute);
        assert_eq!(choose(Some(false), false, || true), Route::Handoff);
        assert_eq!(choose(Some(false), false, || false), Route::Graphics);
    }
}
