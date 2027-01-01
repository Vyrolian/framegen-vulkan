// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
use super::{
    dmabuf, factory::Families, vk, Arc, Factory, Private, Result, State, Status, MUTABLE,
    PRESENT_ID2, PRESENT_WAIT2,
};
use crate::layer::surface;
use std::ffi::OsString;

#[derive(PartialEq, Debug)]
enum Route {
    /// `advertised` is false on NVIDIA, whose driver only does not say so.
    Compute {
        advertised: bool,
    },
    Direct,
    Graphics,
    /// The driver keeps the swapchain, without generated frames.
    Native,
}

/// Routes left to try. Creation drops one after the driver or the
/// compositor rejects it.
#[derive(Clone, Copy)]
pub(in crate::layer::swapchain) struct Allow {
    pub compute: bool,
    pub direct: bool,
    pub separate_copy: bool,
}

impl Allow {
    pub fn new(output: fgvk_policy::profile::Output) -> Self {
        Self {
            compute: surface::compute_output(output),
            direct: surface::direct_output(output),
            separate_copy: true,
        }
    }
}

/// The first route that is possible. `remains` says whether compute output,
/// which the user did not want, can still save a game that leaves no graphics
/// queue free.
fn choose(
    support: Option<bool>,
    exception: bool,
    direct: bool,
    graphics: bool,
    remains: impl FnOnce() -> bool,
) -> Route {
    match support {
        Some(true) => Route::Compute { advertised: true },
        Some(false) if exception => Route::Compute { advertised: false },
        _ if direct => Route::Direct,
        _ if graphics => Route::Graphics,
        _ if remains() => Route::Compute { advertised: true },
        _ => Route::Native,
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
/// X11 windows only have one pixel order.
fn eligible(app: &vk::SwapchainCreateInfoKHR<'_>, wayland: bool) -> bool {
    let format = match app.image_format {
        vk::Format::R8G8B8A8_UNORM => wayland,
        vk::Format::B8G8R8A8_UNORM => true,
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
        && matches!(
            app.present_mode,
            vk::PresentModeKHR::IMMEDIATE | vk::PresentModeKHR::FIFO
        )
}

fn wsi_enabled(env: impl Fn(&str) -> Option<OsString>) -> bool {
    let flag = |key| env(key).is_some_and(|v| v == "1");
    flag("ENABLE_GAMESCOPE_WSI") && !flag("DISABLE_GAMESCOPE_WSI")
}

/// An X11 game can present through Gamescope's private Wayland display.
/// A nested session alone does not mean the WSI layer is enabled.
pub(super) fn gamescope_wsi(env: impl Fn(&str) -> Option<OsString>) -> bool {
    wsi_enabled(&env) && env("GAMESCOPE_WAYLAND_DISPLAY").is_some_and(|s| !s.is_empty())
}

fn nvidia_surface(wayland: bool, env: impl Fn(&str) -> Option<OsString>) -> bool {
    if in_gamescope(&env) {
        wsi_enabled(&env) && env("FGVK_GAMESCOPE_NV_COMPUTE").is_none_or(|v| v != "0")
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
        let (graphics, compute) = (self.graphics, self.compute);
        let format = app.image_format;
        let binding = state.origins.binding(app.surface);
        let factory = match self.route(state, app, allow, binding.as_deref()) {
            Route::Direct => match self.claim(binding.as_deref(), app) {
                Ok(factory) => factory,
                Err(error @ Status::ERROR_NATIVE_WINDOW_IN_USE_KHR) => return Err(error),
                Err(error) => {
                    log!("framegen-vulkan: DMA-BUF unavailable ({error:?}), using Vulkan presentation");
                    let allow = Allow {
                        direct: false,
                        ..allow
                    };
                    return self.for_surface(state, app, allow);
                }
            },
            Route::Compute { advertised } => {
                let private = if allow.separate_copy {
                    self.private.compute_wsi()
                } else {
                    self.private.compute_output()
                }
                .ok_or(super::UNSUPPORTED)?;
                if !advertised {
                    log!("framegen-vulkan: NVIDIA compute presentation without advertised support (VUID-vkQueuePresentKHR-pSwapchains-01292), set FGVK_COMPUTE_PRESENT=0 to disable");
                }
                let mut output = self.output(private, compute);
                if let Some(family) = self.wsi_copy.filter(|_| allow.separate_copy) {
                    output.families = output.families.copying_on(family);
                }
                let copy = output.families.copy();
                log!("framegen-vulkan: Rust output route=compute-wsi generation_family={graphics} copy_family={copy} present_family={compute} format={format:?}");
                Self {
                    unadvertised: !advertised,
                    ..output
                }
            }
            Route::Graphics => {
                log!("framegen-vulkan: Rust output route=graphics-wsi generation_family={graphics} copy_family={graphics} present_family={graphics} format={format:?}");
                self.output(self.private.graphics_output(), graphics)
            }
            Route::Native => {
                log!("framegen-vulkan: Rust native swapchain, no free graphics queue and no compute output for format={format:?}");
                return Ok(None);
            }
        };
        Ok(Some(Arc::new(factory)))
    }

    fn route(
        &self,
        state: &State,
        app: &vk::SwapchainCreateInfoKHR<'_>,
        allow: Allow,
        binding: Option<&dmabuf::Binding>,
    ) -> Route {
        let separate = self.graphics != self.compute;
        let copyable = separate && crate::copy::buffered(app.image_format);
        let supported = || self.support.presentation(app.surface, self.compute);
        let direct = self.dma_buf
            && allow.direct
            && !gamescope()
            && separate
            && binding.is_some_and(|b| eligible(app, b.wayland()) && b.available());
        // A surface that the layer already owns stays with it if it can.
        let keep = direct && binding.is_some_and(dmabuf::Binding::active);
        let support = if copyable && allow.compute && !keep {
            supported()
        } else {
            None
        };
        let exception = support == Some(false)
            && (self.graphics, self.compute) == (0, 2)
            && nvidia_surface(state.origins.wayland(app.surface), |key| {
                std::env::var_os(key)
            })
            && self.support.proprietary_nvidia();
        choose(support, exception, direct, self.private_graphics, || {
            copyable && surface::compute_remains() && supported() == Some(true)
        })
    }

    /// The game's queue generates on every route. A worker that shares the
    /// GPU with a busy game finishes too late.
    fn output(&self, private: Private, copy: u32) -> Self {
        Self {
            private: Arc::new(private),
            families: Families::new(self.graphics, copy, true),
            ..self.clone()
        }
    }

    fn claim(
        &self,
        binding: Option<&dmabuf::Binding>,
        app: &vk::SwapchainCreateInfoKHR<'_>,
    ) -> Result<Self> {
        let binding = binding.ok_or(super::UNSUPPORTED)?;
        let export = self
            .support
            .export(app.image_format, app.image_extent)
            .ok_or(super::UNSUPPORTED)?;
        let private = self.private.compute_output().ok_or(super::UNSUPPORTED)?;
        // SAFETY: the application's surface stays live during creation.
        let claim = unsafe { binding.claim(&export, app.image_format) }?;
        log!("framegen-vulkan: Rust output route=dmabuf generation_family={} copy_family={} format={:?}", self.graphics, self.compute, app.image_format);
        Ok(Self {
            claim: Some(claim),
            ..self.output(private, self.compute)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn gamescope_bypass_requires_a_display_and_an_enabled_wsi_layer() {
        let eligible = |vars: &[(&str, &str)]| {
            gamescope_wsi(|k| vars.iter().find(|(n, _)| *n == k).map(|(_, v)| (*v).into()))
        };
        let display = ("GAMESCOPE_WAYLAND_DISPLAY", "gamescope-0");
        let wsi = ("ENABLE_GAMESCOPE_WSI", "1");
        assert!(eligible(&[display, wsi]));
        assert!(!eligible(&[display]));
        assert!(!eligible(&[wsi]));
        assert!(!eligible(&[display, wsi, ("DISABLE_GAMESCOPE_WSI", "1")]));
    }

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

    fn chosen(support: Option<bool>, exception: bool, direct: bool, graphics: bool) -> Route {
        choose(support, exception, direct, graphics, || false)
    }

    const ADVERTISED: Route = Route::Compute { advertised: true };
    const NVIDIA: Route = Route::Compute { advertised: false };

    #[test]
    fn a_failed_query_cannot_trigger_the_driver_exception() {
        assert_eq!(chosen(None, true, false, true), Route::Graphics);
        assert_eq!(chosen(Some(false), true, false, true), NVIDIA);
        assert_eq!(chosen(Some(true), false, false, true), ADVERTISED);
        assert_eq!(chosen(Some(false), false, false, true), Route::Graphics);
    }

    #[test]
    fn direct_output_follows_compute_and_precedes_graphics() {
        assert_eq!(chosen(Some(true), false, true, true), ADVERTISED);
        assert_eq!(chosen(Some(false), true, true, true), NVIDIA);
        assert_eq!(chosen(Some(false), false, true, true), Route::Direct);
        assert_eq!(chosen(None, false, true, false), Route::Direct);
    }

    #[test]
    fn without_a_graphics_queue_compute_remains_or_the_driver_presents() {
        assert_eq!(chosen(None, false, false, false), Route::Native);
        assert_eq!(choose(None, false, false, false, || true), ADVERTISED);
        let unasked = || panic!("a query that the choice does not need");
        assert_eq!(choose(None, false, false, true, unasked), Route::Graphics);
    }

    #[test]
    fn image_sharing_includes_each_output_family_once() {
        let of = |generate, copy, caller| Families::new(generate, copy, caller);
        assert_eq!(of(0, 2, true).distinct(), Some(&[0, 2][..]));
        for copy in [1, 4] {
            let separate = of(0, 2, true).copying_on(copy);
            assert_eq!(separate.distinct(), Some(&[0, 2, copy][..]));
            assert_eq!(
                [separate.generate(), separate.copy(), separate.source()],
                [0, copy, 0]
            );
            assert!(separate.separate_copy());
        }
        assert!(!of(0, 2, true).separate_copy());
        assert_eq!(of(0, 0, true).distinct(), None);
        // The game's images are read where it draws them.
        assert_eq!([of(0, 2, true).source(), of(2, 0, false).source()], [0, 0]);
    }

    #[test]
    fn a_commit_cannot_replace_late_tearing_alpha_or_timing() {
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
        assert!(eligible(&good, true));
        let flags = |raw| good.flags(vk::SwapchainCreateFlagsKHR::from_raw(raw));
        assert!(eligible(&flags(PRESENT_ID2 | PRESENT_WAIT2), true));
        assert!(eligible(&flags(MUTABLE), true));
        assert!(!eligible(&flags(super::super::PRESENT_TIMING), true));
        for bad in [
            good.present_mode(vk::PresentModeKHR::FIFO_RELAXED),
            good.present_mode(vk::PresentModeKHR::MAILBOX),
            good.composite_alpha(vk::CompositeAlphaFlagsKHR::PRE_MULTIPLIED),
            good.image_color_space(vk::ColorSpaceKHR::HDR10_ST2084_EXT),
            good.image_format(vk::Format::R8G8B8A8_SRGB),
        ] {
            assert!(!eligible(&bad, true));
        }
    }

    #[test]
    fn x11_windows_have_one_pixel_order() {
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
        assert!(eligible(&rgba, true) && eligible(&bgra, true));
        assert!(!eligible(&rgba, false) && eligible(&bgra, false));
    }
}
