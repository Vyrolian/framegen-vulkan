// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Direct Wayland output, after dma_output.cpp. The driver's swapchain sits
//! on a private surface without a role, so its handle and extension commands
//! stay valid. The layer attaches its own exported images to the real surface.
//! The two must never both own the surface's synchronization object.
mod drm;
mod output;
mod wayland;
use ash::vk::{self, Handle, Result as Status};
use std::{
    collections::HashMap,
    io::Write,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
        Arc, Mutex, PoisonError,
    },
    time::Duration,
};
use wayland::Wire;

pub(super) use output::{Frame, Output, Setup};

type Result<T> = std::result::Result<T, Status>;
const FAILED: Status = Status::ERROR_INITIALIZATION_FAILED;

/// The uncompressed NVIDIA block-linear layout for images of screen size.
const NVIDIA_BLOCKS: u64 = 0x0300_0000_0060_6015;
/// Rows of pixels. Every GPU can write them, but displays read them slowly.
const LINEAR: u64 = 0;

/// The layouts that a driver may choose from, out of those that it exports
/// and the compositor imports. Empty if they have none in common.
fn shared(exported: &[u64], imported: impl Fn(u64) -> bool) -> Vec<u64> {
    let mut both: Vec<_> = exported.iter().copied().filter(|&m| imported(m)).collect();
    if both.contains(&NVIDIA_BLOCKS) {
        return vec![NVIDIA_BLOCKS];
    }
    if both.iter().any(|&m| m != LINEAR) {
        both.retain(|&m| m != LINEAR);
    }
    both
}

/// The GPU's side of direct output for one kind of image.
pub(super) struct Export {
    /// Major and minor number of the render node.
    pub node: (u32, u32),
    /// Layouts with one memory plane that can leave this GPU.
    pub modifiers: Vec<u64>,
}

/// The lower instance commands that manage the private Vulkan surface.
#[derive(Clone, Copy)]
pub(super) struct Surfaces {
    pub instance: vk::Instance,
    pub create: Option<vk::PFN_vkCreateWaylandSurfaceKHR>,
    pub destroy: vk::PFN_vkDestroySurfaceKHR,
}

/// One application wl_surface with the private surface that replaces it.
pub(super) struct Transport {
    wire: Wire,
    node: Arc<drm::Node>,
    surfaces: Surfaces,
    shadow: vk::SurfaceKHR,
    committing: AtomicUsize,
    declined: AtomicBool,
}

impl Transport {
    pub fn shadow(&self) -> vk::SurfaceKHR {
        self.shadow
    }

    /// The application wants a mode that a plain commit cannot implement.
    /// Its next swapchain on this surface returns to the driver.
    pub fn decline(&self) {
        self.declined.store(true, SeqCst);
    }
}

impl Drop for Transport {
    fn drop(&mut self) {
        // SAFETY: every swapchain on the private surface is gone, and the
        // instance outlives the application's surfaces.
        unsafe {
            (self.surfaces.destroy)(self.surfaces.instance, self.shadow, std::ptr::null());
        }
    }
}

#[derive(Default)]
enum Owner {
    #[default]
    Unclaimed,
    /// The driver may own the surface's synchronization. It never returns.
    Driver,
    Layer(Arc<Transport>),
}

/// Which transport owns an application's wl_surface.
pub(super) struct Binding {
    display: *mut vk::wl_display,
    surface: *mut vk::wl_surface,
    surfaces: Surfaces,
    owner: Mutex<Owner>,
}

// SAFETY: libwayland synchronizes both proxies. The application keeps them
// alive for longer than the Vulkan surface that owns this record.
unsafe impl Send for Binding {}
// SAFETY: as above.
unsafe impl Sync for Binding {}

impl Binding {
    pub fn new(info: &vk::WaylandSurfaceCreateInfoKHR<'_>, surfaces: Surfaces) -> Self {
        Self {
            display: info.display,
            surface: info.surface,
            surfaces,
            owner: Mutex::default(),
        }
    }

    pub fn same(&self, info: &vk::WaylandSurfaceCreateInfoKHR<'_>) -> bool {
        self.display == info.display && self.surface == info.surface
    }

    fn owner(&self) -> std::sync::MutexGuard<'_, Owner> {
        self.owner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The layer already presents on this surface.
    pub fn active(&self) -> bool {
        matches!(&*self.owner(), Owner::Layer(t) if !t.declined.load(SeqCst))
    }

    pub fn unclaimed(&self) -> bool {
        matches!(&*self.owner(), Owner::Unclaimed)
    }

    /// Direct output remains possible for a new swapchain.
    pub fn available(&self) -> bool {
        self.unclaimed() || self.active()
    }

    /// Give the surface to the driver. Fails while a swapchain of the layer
    /// can still commit to it.
    pub fn release(&self) -> Result<()> {
        let mut owner = self.owner();
        if let Owner::Layer(transport) = &*owner {
            if transport.committing.load(SeqCst) != 0 {
                return Err(Status::ERROR_NATIVE_WINDOW_IN_USE_KHR);
            }
            transport.wire.deactivate();
            let _ = writeln!(
                std::io::stderr(),
                "framegen-vulkan: DMA-BUF surface returned to Vulkan presentation"
            );
        }
        *owner = Owner::Driver;
        Ok(())
    }

    /// Open the transport on the render node that owns the images.
    ///
    /// # Safety
    /// The application's display and surface are live, as is the instance.
    pub unsafe fn claim(
        &self,
        export: &Export,
        format: vk::Format,
    ) -> Result<(Arc<Transport>, Vec<u64>)> {
        let mut owner = self.owner();
        let transport = match &*owner {
            Owner::Driver => return Err(Status::ERROR_NATIVE_WINDOW_IN_USE_KHR),
            // Vulkan allows one swapchain that is not retired per surface.
            Owner::Layer(transport) if transport.committing.load(SeqCst) != 0 => {
                return Err(Status::ERROR_NATIVE_WINDOW_IN_USE_KHR);
            }
            Owner::Layer(transport) => transport.clone(),
            Owner::Unclaimed => {
                let create = self.surfaces.create.ok_or(FAILED)?;
                let node = Arc::new(drm::Node::open(export.node).ok_or(FAILED)?);
                // SAFETY: both proxies are live, as the caller guarantees.
                let wire = unsafe { Wire::open(self.display.cast(), self.surface.cast()) }?;
                let info = vk::WaylandSurfaceCreateInfoKHR::default()
                    .display(self.display)
                    .surface(wire.dummy().cast());
                let mut shadow = vk::SurfaceKHR::null();
                // SAFETY: the private surface belongs to the same display and
                // outlives the Vulkan surface, which Transport destroys first.
                unsafe { create(self.surfaces.instance, &info, std::ptr::null(), &mut shadow) }
                    .result()?;
                let transport = Arc::new(Transport {
                    wire,
                    node,
                    surfaces: self.surfaces,
                    shadow,
                    committing: AtomicUsize::new(0),
                    declined: AtomicBool::new(false),
                });
                *owner = Owner::Layer(transport.clone());
                transport
            }
        };
        let modifiers = shared(&export.modifiers, |m| transport.wire.supports(format, m));
        if modifiers.is_empty() {
            return Err(Status::ERROR_FORMAT_NOT_SUPPORTED);
        }
        Ok((transport, modifiers))
    }
}

/// Completes the application's present waits from compositor feedback. The
/// driver never sees a present on the private surface.
#[derive(Clone, Default)]
pub(super) struct Outputs(Arc<Mutex<HashMap<vk::SwapchainKHR, Arc<Output>>>>);

impl Outputs {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<vk::SwapchainKHR, Arc<Output>>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn insert(&self, handle: vk::SwapchainKHR, output: Arc<Output>) {
        self.lock().insert(handle, output);
    }

    /// Keep the returned transport until the lower swapchain is destroyed.
    /// It owns the private surface that swapchain was created for.
    pub fn remove(&self, handle: vk::SwapchainKHR) -> Option<Arc<Transport>> {
        // Drop the output outside the lock.
        let output = self.lock().remove(&handle)?;
        Some(output.transport().clone())
    }

    pub fn contains(&self, handle: vk::SwapchainKHR) -> bool {
        !handle.is_null() && self.lock().contains_key(&handle)
    }

    /// The result of vkWaitForPresentKHR, or None for a driver swapchain.
    pub fn wait(&self, handle: vk::SwapchainKHR, id: u64, timeout: u64) -> Option<Status> {
        let output = self.lock().get(&handle).cloned()?;
        Some(output.wait(id, Duration::from_nanos(timeout)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_layout_is_shared_by_both_sides_and_linear_is_the_last_choice() {
        const TILED: [u64; 2] = [0x0200_0000_1040_1b04, 0x0200_0000_0000_0a04];
        let common =
            |exported: &[u64], imported: &[u64]| shared(exported, |m| imported.contains(&m));
        let radeon = [TILED[0], TILED[1], LINEAR];
        assert_eq!(common(&radeon, &radeon), TILED);
        assert_eq!(common(&radeon, &[LINEAR, TILED[1]]), [TILED[1]]);
        // A compositor on another GPU.
        assert_eq!(common(&radeon, &[NVIDIA_BLOCKS, LINEAR]), [LINEAR]);
        assert!(common(&radeon, &[NVIDIA_BLOCKS]).is_empty());
        // The choice stays the same however many layouts NVIDIA adds.
        let nvidia = [NVIDIA_BLOCKS - 1, NVIDIA_BLOCKS, LINEAR];
        assert_eq!(common(&nvidia, &nvidia), [NVIDIA_BLOCKS]);
        assert_eq!(common(&nvidia, &nvidia[..1]), nvidia[..1]);
    }
}
