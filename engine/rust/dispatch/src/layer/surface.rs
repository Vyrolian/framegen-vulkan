// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Wine uses PASS_THROUGH for HDR on native Wayland. Track the actual
//! surface, since the same process can also create X11 surfaces.
use super::{contain, dispatch_key, Alloc, Proc, FAILED, INSTANCES};
use ash::vk::{self, Handle, Result as Status};
use std::{
    collections::HashSet,
    mem,
    path::Path,
    sync::{Arc, Mutex},
};

#[derive(Clone, Default)]
pub(super) struct Origins(Option<Arc<Mutex<HashSet<vk::SurfaceKHR>>>>);

impl Origins {
    pub fn new(independent: bool) -> Self {
        let wine = independent
            && fgvk_config::Identity::read(Path::new("/proc/self"))
                .wine
                .is_some_and(|name| !name.is_empty());
        Self(wine.then(Default::default))
    }

    pub fn wine_wayland(&self, surface: vk::SurfaceKHR) -> bool {
        self.0
            .as_ref()
            .is_some_and(|set| set.lock().unwrap().contains(&surface))
    }

    fn insert(&self, surface: vk::SurfaceKHR) -> Result<(), Status> {
        let mut set = self.0.as_ref().ok_or(FAILED)?.lock().unwrap();
        set.try_reserve(1)
            .map_err(|_| Status::ERROR_OUT_OF_HOST_MEMORY)?;
        set.insert(surface);
        Ok(())
    }

    fn remove(&self, surface: vk::SurfaceKHR) {
        if let Some(set) = &self.0 {
            set.lock().unwrap().remove(&surface);
        }
    }

    pub fn wrap(&self, name: &[u8], lower: Proc) -> Proc {
        if self.0.is_none() || lower.is_none() {
            return lower;
        }
        match name {
            b"vkCreateWaylandSurfaceKHR" => {
                proc_address!(create, vk::PFN_vkCreateWaylandSurfaceKHR)
            }
            b"vkDestroySurfaceKHR" => proc_address!(destroy, vk::PFN_vkDestroySurfaceKHR),
            _ => lower,
        }
    }
}

unsafe extern "system" fn create(
    instance: vk::Instance,
    info: *const vk::WaylandSurfaceCreateInfoKHR<'_>,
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
                resolve(instance, c"vkCreateWaylandSurfaceKHR".as_ptr()),
                resolve(instance, c"vkDestroySurfaceKHR".as_ptr()),
            ) else {
                return FAILED;
            };
            let open = mem::transmute::<
                unsafe extern "system" fn(),
                vk::PFN_vkCreateWaylandSurfaceKHR,
            >(open);
            let status = open(instance, info, alloc, output);
            if status == Status::SUCCESS {
                if let Err(error) = state.origins.insert(*output) {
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
        let first = Origins(Some(Default::default()));
        let device = first.clone();
        let second = Origins(Some(Default::default()));
        let surface = vk::SurfaceKHR::from_raw(7);
        first.insert(surface).unwrap();
        assert!(device.wine_wayland(surface));
        assert!(!second.wine_wayland(surface));
        assert!(!Origins::default().wine_wayland(surface));
        first.remove(surface);
        assert!(!device.wine_wayland(surface));
    }
}
