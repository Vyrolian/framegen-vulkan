// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
use super::{dmabuf, vk, Arc, Factory, Result, State, Status, MUTABLE, PRESENT_ID2, PRESENT_WAIT2};
use crate::layer::surface;
use std::{ffi::OsString, io::Write};

#[derive(PartialEq, Debug)]
enum Route {
    Graphics,
    Compute,
    Handoff,
    Nvidia,
    Direct,
}

/// Routes left to try. Creation drops one after the driver or the
/// compositor rejects it.
#[derive(Clone, Copy)]
pub(in crate::layer::swapchain) struct Allow {
    pub compute: bool,
    pub direct: bool,
}

impl Allow {
    pub fn new() -> Self {
        Self {
            compute: surface::compute_output(),
            direct: surface::direct_output(),
        }
    }
}

fn choose(
    support: Option<bool>,
    exception: bool,
    direct: bool,
    graphics_present: impl FnOnce() -> bool,
) -> Route {
    match support {
        Some(true) => Route::Compute,
        Some(false) if exception => Route::Nvidia,
        _ if direct => Route::Direct,
        Some(false) if graphics_present() => Route::Handoff,
        _ => Route::Graphics,
    }
}

fn in_gamescope(env: impl Fn(&str) -> Option<OsString>) -> bool {
    let flag = |key| env(key).is_some_and(|v| v == "1");
    flag("ENABLE_GAMESCOPE_WSI")
        || flag("STEAM_GAMESCOPE_HDR_SUPPORTED")
        || env("GAMESCOPE_WAYLAND_DISPLAY").is_some_and(|s| !s.is_empty())
}

pub(in crate::layer) fn gamescope() -> bool {
    in_gamescope(|key| std::env::var_os(key))
}

/// Whether a plain commit can carry this swapchain, as in dmabufEligible.
/// X11, and the pixel order that it needs, are only for users who ask.
fn eligible(app: &vk::SwapchainCreateInfoKHR<'_>, wayland: bool, chosen: bool) -> bool {
    let format = match app.image_format {
        vk::Format::R8G8B8A8_UNORM => wayland,
        vk::Format::B8G8R8A8_UNORM => chosen,
        _ => false,
    };
    format
        && app.image_color_space == vk::ColorSpaceKHR::SRGB_NONLINEAR
        && app.flags.as_raw() & !(PRESENT_ID2 | PRESENT_WAIT2 | MUTABLE) == 0
        && app.image_array_layers == 1
        && app.image_extent.width != 0
        && app.image_extent.height != 0
        && app.image_sharing_mode == vk::SharingMode::EXCLUSIVE
        && app.pre_transform == vk::SurfaceTransformFlagsKHR::IDENTITY
        && app.composite_alpha == vk::CompositeAlphaFlagsKHR::OPAQUE
        && app.present_mode == vk::PresentModeKHR::IMMEDIATE
}

fn nvidia_surface(wayland: bool, env: impl Fn(&str) -> Option<OsString>) -> bool {
    let flag = |key| env(key).is_some_and(|v| v == "1");
    let wsi = flag("ENABLE_GAMESCOPE_WSI");
    if in_gamescope(&env) {
        wsi && !flag("DISABLE_GAMESCOPE_WSI")
            && env("FGVK_GAMESCOPE_NV_COMPUTE").is_none_or(|v| v != "0")
    } else {
        wayland
    }
}

impl Factory {
    /// None keeps the swapchain native, because it needs a graphics queue that
    /// the application does not leave free.
    pub(in crate::layer::swapchain) fn for_surface(
        self: &Arc<Self>,
        state: &State,
        app: &vk::SwapchainCreateInfoKHR<'_>,
        allow: Allow,
    ) -> Result<Option<Arc<Self>>> {
        if crate::layer::LAUNCHER.get().is_none() {
            return Ok(Some(self.clone()));
        }
        let (graphics, compute) = (self.family, self.provider_family);
        let copies = matches!(
            app.image_format,
            vk::Format::R8G8B8A8_UNORM | vk::Format::R16G16B16A16_SFLOAT
        );
        let support = if copies && graphics != compute && allow.compute {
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
        let binding = state.origins.binding(app.surface);
        let active = binding.as_ref().is_some_and(|b| b.active());
        let possible = self.dma_buf
            && allow.direct
            && !gamescope()
            && graphics != compute
            && binding.as_ref().is_some_and(|b| {
                eligible(app, b.wayland(), surface::direct_chosen()) && b.available()
            });
        // A surface that the layer already owns stays with it if it can.
        let (support, exception) = if active && possible {
            (None, false)
        } else {
            (support, exception)
        };
        let mut route = choose(support, exception, possible, || {
            self.support.presentation(app.surface, graphics) == Some(true)
        });
        if !self.private_graphics
            && matches!(route, Route::Graphics | Route::Handoff)
            && crate::copy::buffered(app.image_format)
            && graphics != compute
            && surface::compute_remains()
            && self.support.presentation(app.surface, compute) == Some(true)
        {
            route = Route::Compute;
        }
        if route == Route::Direct {
            match self.claim(binding.as_deref(), app) {
                Ok(factory) => return Ok(Some(factory)),
                Err(error @ Status::ERROR_NATIVE_WINDOW_IN_USE_KHR) => return Err(error),
                Err(error) => {
                    let _ = writeln!(std::io::stderr(), "framegen-vulkan: DMA-BUF unavailable ({error:?}), using Vulkan presentation");
                    let allow = Allow {
                        direct: false,
                        ..allow
                    };
                    return self.for_surface(state, app, allow);
                }
            }
        }
        if !self.private_graphics && matches!(route, Route::Graphics | Route::Handoff) {
            let _ = writeln!(std::io::stderr(), "framegen-vulkan: Rust native swapchain, no free graphics queue and no compute output for format={:?}", app.image_format);
            return Ok(None);
        }
        if route == Route::Graphics {
            let _ = writeln!(std::io::stderr(), "framegen-vulkan: Rust output route=graphics-wsi generation_family={compute} copy_family={graphics} present_family={graphics} format={:?}", app.image_format);
            return Ok(Some(self.clone()));
        }
        let compute_wsi = route != Route::Handoff;
        let Some(private) = self.private.compute_output(compute_wsi) else {
            return Ok(Some(self.clone()));
        };
        if route == Route::Nvidia {
            let _ = writeln!(std::io::stderr(), "framegen-vulkan: NVIDIA compute presentation without advertised support (VUID-vkQueuePresentKHR-pSwapchains-01292), set FGVK_COMPUTE_PRESENT=0 to disable");
        }
        let _ = writeln!(std::io::stderr(), "framegen-vulkan: Rust output route={} generation_family={graphics} copy_family={compute} present_family={} format={:?}",
            if compute_wsi {"compute-wsi"} else {"compute-copy-graphics-wsi"}, if compute_wsi {compute} else {graphics}, app.image_format);
        Ok(Some(Arc::new(Self {
            private: Arc::new(private),
            family: compute,
            provider_family: graphics,
            sharing: Some([graphics, compute]),
            unadvertised: route == Route::Nvidia,
            ..(**self).clone()
        })))
    }

    fn claim(
        &self,
        binding: Option<&dmabuf::Binding>,
        app: &vk::SwapchainCreateInfoKHR<'_>,
    ) -> Result<Arc<Self>> {
        let binding = binding.ok_or(super::UNSUPPORTED)?;
        let export = self
            .support
            .export(app.image_format, app.image_extent)
            .ok_or(super::UNSUPPORTED)?;
        let (graphics, compute) = (self.family, self.provider_family);
        let private = self
            .private
            .compute_output(true)
            .ok_or(super::UNSUPPORTED)?;
        // SAFETY: the application's surface stays live during creation.
        let (transport, modifiers) = unsafe { binding.claim(&export, app.image_format) }?;
        let _ = writeln!(std::io::stderr(), "framegen-vulkan: Rust output route=dmabuf generation_family={graphics} copy_family={compute} format={:?}", app.image_format);
        Ok(Arc::new(Self {
            private: Arc::new(private),
            family: compute,
            provider_family: graphics,
            sharing: Some([graphics, compute]),
            transport: Some(transport),
            modifiers,
            ..self.clone()
        }))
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
        let choose = |support, exception, graphics: fn() -> bool| {
            super::choose(support, exception, false, graphics)
        };
        assert_eq!(choose(None, true, || panic!()), Route::Graphics);
        assert_eq!(choose(Some(false), true, || panic!()), Route::Nvidia);
        assert_eq!(choose(Some(true), false, || panic!()), Route::Compute);
        assert_eq!(choose(Some(false), false, || true), Route::Handoff);
        assert_eq!(choose(Some(false), false, || false), Route::Graphics);
    }

    #[test]
    fn direct_output_follows_compute_and_precedes_graphics() {
        let choose = |support, exception| choose(support, exception, true, || panic!());
        assert_eq!(choose(Some(true), false), Route::Compute);
        assert_eq!(choose(Some(false), true), Route::Nvidia);
        assert_eq!(choose(Some(false), false), Route::Direct);
        assert_eq!(choose(None, false), Route::Direct);
    }

    #[test]
    fn a_commit_cannot_replace_fifo_alpha_or_timing() {
        let good = vk::SwapchainCreateInfoKHR::default()
            .image_format(vk::Format::R8G8B8A8_UNORM)
            .image_extent(vk::Extent2D {
                width: 1,
                height: 1,
            })
            .image_array_layers(1)
            .pre_transform(vk::SurfaceTransformFlagsKHR::IDENTITY)
            .composite_alpha(vk::CompositeAlphaFlagsKHR::OPAQUE)
            .present_mode(vk::PresentModeKHR::IMMEDIATE);
        assert!(eligible(&good, true, false));
        let flags = |raw| good.flags(vk::SwapchainCreateFlagsKHR::from_raw(raw));
        assert!(eligible(&flags(PRESENT_ID2 | PRESENT_WAIT2), true, false));
        assert!(eligible(&flags(MUTABLE), true, false));
        assert!(!eligible(&flags(super::super::PRESENT_TIMING), true, false));
        for bad in [
            good.present_mode(vk::PresentModeKHR::FIFO),
            good.present_mode(vk::PresentModeKHR::MAILBOX),
            good.composite_alpha(vk::CompositeAlphaFlagsKHR::PRE_MULTIPLIED),
            good.image_color_space(vk::ColorSpaceKHR::HDR10_ST2084_EXT),
            good.image_format(vk::Format::R8G8B8A8_SRGB),
        ] {
            assert!(!eligible(&bad, true, false));
        }
    }

    #[test]
    fn x11_and_its_pixel_order_are_only_for_users_who_ask() {
        let of = |format| {
            vk::SwapchainCreateInfoKHR::default()
                .image_format(format)
                .image_extent(vk::Extent2D {
                    width: 1,
                    height: 1,
                })
                .image_array_layers(1)
                .pre_transform(vk::SurfaceTransformFlagsKHR::IDENTITY)
                .composite_alpha(vk::CompositeAlphaFlagsKHR::OPAQUE)
                .present_mode(vk::PresentModeKHR::IMMEDIATE)
        };
        let (rgba, bgra) = (
            of(vk::Format::R8G8B8A8_UNORM),
            of(vk::Format::B8G8R8A8_UNORM),
        );
        for chosen in [false, true] {
            assert!(eligible(&rgba, true, chosen));
            assert!(!eligible(&rgba, false, chosen));
            assert_eq!(eligible(&bgra, true, chosen), chosen);
            assert_eq!(eligible(&bgra, false, chosen), chosen);
        }
    }
}
