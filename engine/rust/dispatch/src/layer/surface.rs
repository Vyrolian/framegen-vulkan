// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Wine uses PASS_THROUGH for HDR on native Wayland. Track the actual
//! surface, since the same process can also create X11 surfaces. The surface
//! also identifies the monitor whose refresh bounds the automatic cap.
mod live;
mod negotiation;
mod outputs;
mod refresh;
mod trace;
mod x11;
use super::dmabuf::{Binding, Surfaces as Private, Window};
use super::{contain, dispatch_key, Alloc, Proc, FAILED, INSTANCES};
use ash::vk::{self, Handle, Result as Status};
pub(super) use live::{Frame, Mismatch, Routes, Skip, Wait};
use negotiation::capabilities;
pub(super) use negotiation::{compute_output, compute_remains, direct_output, Timing};
pub(super) use refresh::{Refresh, Sampler};
use std::{
    collections::HashMap,
    mem,
    path::Path,
    sync::{Arc, Mutex},
};
pub(super) use trace::{now as monotonic, ReflexWake, Steps, Trace};

type Observer = Arc<Mutex<trace::Observer>>;
type Surfaces = HashMap<vk::SurfaceKHR, Origin>;

#[derive(Clone)]
enum Origin {
    Wayland(Option<Observer>, Arc<Refresh>, Option<Arc<Binding>>),
    X11(u32, Arc<x11::Probe>, Option<Arc<Binding>>),
}

#[derive(Clone, Default)]
pub(super) struct Origins {
    wine: bool,
    surfaces: Option<Arc<Mutex<Surfaces>>>,
    capture: trace::Capture,
}

impl Origins {
    pub fn new(independent: bool, live_readings: Option<bool>) -> Self {
        let wine = independent
            && fgvk_config::Identity::read(Path::new("/proc/self"))
                .wine
                .is_some_and(|name| !name.is_empty());
        Self {
            wine,
            capture: trace::Capture::new(live_readings),
            surfaces: (wine || independent && super::LAUNCHER.get().is_some())
                .then(Default::default),
        }
    }

    pub(super) fn gpu_enabled(&self) -> bool {
        self.capture.gpu_enabled()
    }

    pub fn wine_wayland(&self, surface: vk::SurfaceKHR) -> bool {
        self.wine && self.wayland(surface)
    }
    pub(super) fn known(&self, surface: vk::SurfaceKHR) -> bool {
        self.origin(surface).is_some()
    }

    /// Whether the X server takes sync objects with the images of this window.
    pub(super) fn x11_syncobj(&self, surface: vk::SurfaceKHR) -> bool {
        matches!(self.origin(surface), Some(Origin::X11(window, sync, _)) if sync.get(window).syncobj)
    }

    pub(super) fn xwayland(&self, surface: vk::SurfaceKHR) -> bool {
        matches!(self.origin(surface), Some(Origin::X11(window, server, _)) if server.get(window).xwayland)
    }

    pub fn wayland(&self, surface: vk::SurfaceKHR) -> bool {
        self.surfaces.as_ref().is_some_and(|set| {
            matches!(set.lock().unwrap().get(&surface), Some(Origin::Wayland(..)))
        })
    }

    fn origin(&self, surface: vk::SurfaceKHR) -> Option<Origin> {
        self.surfaces.as_ref()?.lock().ok()?.get(&surface).cloned()
    }

    /// The refresh of the monitor showing this surface, as far as known.
    /// X11 windows are queried once, on a thread that never blocks creation.
    pub(super) fn refresh(&self, surface: vk::SurfaceKHR) -> Arc<Refresh> {
        match self.origin(surface) {
            Some(Origin::Wayland(_, refresh, _)) => refresh,
            Some(Origin::X11(window, ..)) => x11::start(window),
            None => Default::default(),
        }
    }

    /// Requests occasional presentation feedback without a pacing capture.
    pub(super) fn sampler(&self, surface: vk::SurfaceKHR) -> Option<Sampler> {
        match self.origin(surface)? {
            Origin::Wayland(observer, refresh, _) => Some(Sampler::new(observer?, refresh)),
            Origin::X11(..) => None,
        }
    }

    /// Who may present on this window.
    pub(super) fn binding(&self, surface: vk::SurfaceKHR) -> Option<Arc<Binding>> {
        match self.origin(surface)? {
            Origin::Wayland(_, _, binding) | Origin::X11(_, _, binding) => binding,
        }
    }

    /// Several Vulkan surfaces can share one window.
    fn bind(&self, window: Window, surfaces: Private) -> Option<Arc<Binding>> {
        super::LAUNCHER.get()?;
        let set = self.surfaces.as_ref()?.lock().ok()?;
        let shared = set.values().find_map(|origin| match origin {
            Origin::Wayland(_, _, Some(binding)) | Origin::X11(_, _, Some(binding))
                if binding.same(window) =>
            {
                Some(binding.clone())
            }
            _ => None,
        });
        Some(shared.unwrap_or_else(|| Arc::new(Binding::new(window, surfaces))))
    }

    /// Release what surfaces own before their instance goes away.
    pub(super) fn clear(&self) {
        if let Some(set) = &self.surfaces {
            let old = std::mem::take(&mut *set.lock().unwrap());
            drop(old);
        }
    }

    /// The Live panel's writer, if the user turned the panel on.
    pub(super) fn follows_markers(&self) -> bool {
        self.capture.follows_markers()
    }

    pub(super) fn simulation(&self, swapchain: vk::SwapchainKHR, id: u64) {
        self.capture.simulation(swapchain, id);
    }

    /// Record what Reflex is asked for, and each of its sleeps.
    pub(super) fn reflex(&self, mode: trace::Mode) {
        self.capture.reflex(mode);
    }

    pub(super) fn sleep(&self) -> u64 {
        self.capture.sleep()
    }

    pub(super) fn reflex_wake(&self, wake: ReflexWake) {
        self.capture.reflex_wake(wake);
    }

    pub(super) fn trace(&self, surface: vk::SurfaceKHR) -> Option<Trace> {
        let observer = match self.origin(surface)? {
            Origin::Wayland(observer, ..) => observer,
            Origin::X11(..) => None,
        };
        self.capture.start(observer)
    }

    fn insert(&self, surface: vk::SurfaceKHR, origin: Origin) -> Result<(), Status> {
        let mut set = self.surfaces.as_ref().ok_or(FAILED)?.lock().unwrap();
        set.try_reserve(1)
            .map_err(|_| Status::ERROR_OUT_OF_HOST_MEMORY)?;
        set.insert(surface, origin);
        Ok(())
    }

    fn remove(&self, surface: vk::SurfaceKHR) {
        if let Some(set) = &self.surfaces {
            let old = set.lock().unwrap().remove(&surface);
            drop(old);
        }
    }

    pub fn wrap(&self, name: &[u8], lower: Proc) -> Proc {
        if self.surfaces.is_none() || lower.is_none() {
            return lower;
        }
        match name {
            b"vkCreateWaylandSurfaceKHR" => {
                proc_address!(create_wayland, vk::PFN_vkCreateWaylandSurfaceKHR)
            }
            b"vkCreateXcbSurfaceKHR" => {
                proc_address!(create_xcb, vk::PFN_vkCreateXcbSurfaceKHR)
            }
            b"vkCreateXlibSurfaceKHR" => {
                proc_address!(create_xlib, vk::PFN_vkCreateXlibSurfaceKHR)
            }
            b"vkDestroySurfaceKHR" => proc_address!(destroy, vk::PFN_vkDestroySurfaceKHR),
            b"vkGetPhysicalDeviceSurfaceCapabilities2KHR" if super::LAUNCHER.get().is_some() => {
                proc_address!(
                    capabilities,
                    vk::PFN_vkGetPhysicalDeviceSurfaceCapabilities2KHR
                )
            }
            _ => lower,
        }
    }
}

// The three commands share their signature apart from the create info.
macro_rules! create {
    ($hook:ident, $info:ty, $pfn:ty, $name:literal, $origin:expr) => {
        unsafe extern "system" fn $hook(
            instance: vk::Instance,
            info: *const $info,
            alloc: Alloc<'_>,
            output: *mut vk::SurfaceKHR,
        ) -> Status {
            contain(FAILED, || {
                // SAFETY: the caller supplies a live instance and creation arguments.
                // Resolve both matching lower commands before taking ownership.
                unsafe {
                    let Some(state) = INSTANCES.get(dispatch_key(instance.as_raw())) else {
                        return FAILED;
                    };
                    let resolve = state.lower.get_proc;
                    let (Some(open), Some(close)) = (
                        resolve(instance, $name.as_ptr()),
                        resolve(instance, c"vkDestroySurfaceKHR".as_ptr()),
                    ) else {
                        return FAILED;
                    };
                    let create = open;
                    let open = mem::transmute::<unsafe extern "system" fn(), $pfn>(open);
                    let status = open(instance, info, alloc, output);
                    if status == Status::SUCCESS {
                        let describe: fn(&Origins, &$info, Private) -> Origin = $origin;
                        let private = Private {
                            instance,
                            create,
                            destroy: mem::transmute::<
                                unsafe extern "system" fn(),
                                vk::PFN_vkDestroySurfaceKHR,
                            >(close),
                        };
                        if let Err(error) = state
                            .origins
                            .insert(*output, describe(&state.origins, &*info, private))
                        {
                            let close = mem::transmute::<
                                unsafe extern "system" fn(),
                                vk::PFN_vkDestroySurfaceKHR,
                            >(close);
                            close(instance, *output, alloc);
                            *output = vk::SurfaceKHR::null();
                            return error;
                        }
                    }
                    status
                }
            })
        }
    };
}
create!(
    create_wayland,
    vk::WaylandSurfaceCreateInfoKHR<'_>,
    vk::PFN_vkCreateWaylandSurfaceKHR,
    c"vkCreateWaylandSurfaceKHR",
    |origins, info, private| {
        let refresh = Arc::<Refresh>::default();
        // SAFETY: the display and surface outlive the Vulkan surface.
        let observer = contain(None, || origins.capture.observe(info, &refresh));
        let window = Window::Wayland(info.display, info.surface);
        Origin::Wayland(observer, refresh, origins.bind(window, private))
    }
);
create!(
    create_xcb,
    vk::XcbSurfaceCreateInfoKHR<'_>,
    vk::PFN_vkCreateXcbSurfaceKHR,
    c"vkCreateXcbSurfaceKHR",
    |origins, info, private| {
        let window = Window::Xcb(info.connection, info.window);
        Origin::X11(
            info.window,
            Default::default(),
            origins.bind(window, private),
        )
    }
);
create!(
    create_xlib,
    vk::XlibSurfaceCreateInfoKHR<'_>,
    vk::PFN_vkCreateXlibSurfaceKHR,
    c"vkCreateXlibSurfaceKHR",
    // An XID has at most 29 significant bits. Window is 64 bits wide on 64-bit
    // systems only.
    |origins, info, private| {
        let window = Window::Xlib(info.dpy, info.window);
        #[allow(clippy::unnecessary_cast)]
        Origin::X11(
            info.window as u32,
            Default::default(),
            origins.bind(window, private),
        )
    }
);

unsafe extern "system" fn destroy(
    instance: vk::Instance,
    surface: vk::SurfaceKHR,
    alloc: Alloc<'_>,
) {
    contain((), || {
        // SAFETY: the instance remains live throughout this lower call.
        unsafe {
            let Some(state) = INSTANCES.get(dispatch_key(instance.as_raw())) else {
                return;
            };
            state.origins.remove(surface);
            if let Some(raw) = (state.lower.get_proc)(instance, c"vkDestroySurfaceKHR".as_ptr()) {
                let lower =
                    mem::transmute::<unsafe extern "system" fn(), vk::PFN_vkDestroySurfaceKHR>(raw);
                lower(instance, surface, alloc);
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn origin_is_instance_local_and_dies_before_handle_reuse() {
        let first = Origins {
            wine: true,
            surfaces: Some(Default::default()),
            ..Default::default()
        };
        let device = first.clone();
        let second = Origins {
            wine: true,
            surfaces: Some(Default::default()),
            ..Default::default()
        };
        let surface = vk::SurfaceKHR::from_raw(7);
        first
            .insert(surface, Origin::Wayland(None, Default::default(), None))
            .unwrap();
        assert!(device.wine_wayland(surface));
        assert!(!second.wine_wayland(surface));
        assert!(!Origins::default().wine_wayland(surface));
        second
            .insert(surface, Origin::X11(3, Default::default(), None))
            .unwrap();
        assert!(!second.wine_wayland(surface));
        first.remove(surface);
        assert!(!device.wine_wayland(surface));
    }
}
