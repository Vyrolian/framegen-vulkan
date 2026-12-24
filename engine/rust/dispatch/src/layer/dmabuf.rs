// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Direct output, after dma_output.cpp. The driver's swapchain sits on a
//! private surface or window that is never shown, so its handle and extension
//! commands stay valid. The layer shows its own exported images on the real
//! one. On Wayland the two must never both own the synchronization object.
mod drm;
mod output;
mod wayland;
mod wire;
mod x11;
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
use wire::Wire;

pub(super) use output::{Frame, Output, Setup};
pub(super) use wire::Show;

type Result<T> = std::result::Result<T, Status>;
const FAILED: Status = Status::ERROR_INITIALIZATION_FAILED;

/// Lets `?` turn the errors of an X11 request into a status.
struct Failure(Status);

impl From<Status> for Failure {
    fn from(status: Status) -> Self {
        Self(status)
    }
}
impl From<Failure> for Status {
    fn from(failure: Failure) -> Self {
        failure.0
    }
}

/// The application's window, as it gave it to Vulkan.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Window {
    Wayland(*mut vk::wl_display, *mut vk::wl_surface),
    Xcb(*mut vk::xcb_connection_t, vk::xcb_window_t),
    Xlib(*mut vk::Display, vk::Window),
}

impl Window {
    /// # Safety
    /// Both proxies of a Wayland surface are live.
    unsafe fn open(self) -> Result<Wire> {
        Ok(match self {
            Self::Wayland(display, surface) => {
                // SAFETY: guaranteed by the caller.
                let wire = unsafe { wayland::Wire::open(display.cast(), surface.cast()) }?;
                Wire::Wayland(Box::new(wire))
            }
            Self::Xcb(_, window) => Wire::X11(x11::Wire::open(window)?),
            // An XID has at most 29 significant bits.
            #[allow(clippy::unnecessary_cast)]
            Self::Xlib(_, window) => Wire::X11(x11::Wire::open(window as u32)?),
        })
    }

    /// A Vulkan surface of the same kind for the private window.
    ///
    /// # Safety
    /// The application's connection and the instance are live.
    unsafe fn shadow(self, wire: &Wire, surfaces: &Surfaces) -> Result<vk::SurfaceKHR> {
        let mut shadow = vk::SurfaceKHR::null();
        let (instance, none) = (surfaces.instance, std::ptr::null());
        // SAFETY: the application made its surface with the same command, and
        // the kind of surface fixes the command's type.
        unsafe {
            match (self, wire) {
                (Self::Wayland(display, _), Wire::Wayland(wire)) => {
                    let create = std::mem::transmute::<Create, vk::PFN_vkCreateWaylandSurfaceKHR>(
                        surfaces.create,
                    );
                    let info = vk::WaylandSurfaceCreateInfoKHR::default()
                        .display(display)
                        .surface(wire.dummy().cast());
                    create(instance, &info, none, &mut shadow)
                }
                (Self::Xcb(connection, _), Wire::X11(wire)) => {
                    let create = std::mem::transmute::<Create, vk::PFN_vkCreateXcbSurfaceKHR>(
                        surfaces.create,
                    );
                    let info = vk::XcbSurfaceCreateInfoKHR::default()
                        .connection(connection)
                        .window(wire.private());
                    create(instance, &info, none, &mut shadow)
                }
                (Self::Xlib(display, _), Wire::X11(wire)) => {
                    let create = std::mem::transmute::<Create, vk::PFN_vkCreateXlibSurfaceKHR>(
                        surfaces.create,
                    );
                    // An Xlib window has 64 bits in a 64-bit process and 32 in a 32-bit one.
                    #[allow(clippy::useless_conversion)]
                    let info = vk::XlibSurfaceCreateInfoKHR::default()
                        .dpy(display)
                        .window(wire.private().into());
                    create(instance, &info, none, &mut shadow)
                }
                _ => FAILED,
            }
        }
        .result()?;
        Ok(shadow)
    }
}

/// The uncompressed NVIDIA block-linear layout for images of screen size.
const NVIDIA_BLOCKS: u64 = 0x0300_0000_0060_6015;
/// Rows of pixels, all that a compositor on another GPU can import. It reads
/// them so slowly that it drops images, while the driver makes a copy for it.
const LINEAR: u64 = 0;

/// The layouts that a driver may choose from, out of those that it exports
/// and the compositor imports. Empty if they have only linear in common.
fn shared(exported: &[u64], imported: impl Fn(u64) -> bool) -> Vec<u64> {
    let both: Vec<_> = exported
        .iter()
        .copied()
        .filter(|&m| m != LINEAR && imported(m))
        .collect();
    if both.contains(&NVIDIA_BLOCKS) {
        return vec![NVIDIA_BLOCKS];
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

type Create = unsafe extern "system" fn();

/// The lower instance commands that manage the private Vulkan surface.
#[derive(Clone, Copy)]
pub(super) struct Surfaces {
    pub instance: vk::Instance,
    /// The command that made the application's surface.
    pub create: Create,
    pub destroy: vk::PFN_vkDestroySurfaceKHR,
}

/// One application window with the private surface that replaces it.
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

    /// The desktop can hold an image until its time.
    pub fn timed(&self) -> bool {
        self.wire.timed()
    }

    /// The application wants a mode that a commit cannot implement.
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

/// A window that one swapchain presents on.
#[derive(Clone)]
pub(super) struct Claim {
    pub transport: Arc<Transport>,
    /// The layouts that both sides support.
    pub modifiers: Vec<u64>,
}

/// Which transport owns an application's window.
pub(super) struct Binding {
    window: Window,
    surfaces: Surfaces,
    owner: Mutex<Owner>,
}

// SAFETY: libwayland and libxcb synchronize their objects. The application
// keeps them alive for longer than the Vulkan surface that owns this record.
unsafe impl Send for Binding {}
// SAFETY: as above.
unsafe impl Sync for Binding {}

impl Binding {
    pub fn new(window: Window, surfaces: Surfaces) -> Self {
        Self {
            window,
            surfaces,
            owner: Mutex::default(),
        }
    }

    pub fn same(&self, window: Window) -> bool {
        self.window == window
    }

    pub fn wayland(&self) -> bool {
        matches!(self.window, Window::Wayland(..))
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
    pub unsafe fn claim(&self, export: &Export, format: vk::Format) -> Result<Claim> {
        let mut owner = self.owner();
        let transport = match &*owner {
            Owner::Driver => return Err(Status::ERROR_NATIVE_WINDOW_IN_USE_KHR),
            // Vulkan allows one swapchain that is not retired per surface.
            Owner::Layer(transport) if transport.committing.load(SeqCst) != 0 => {
                return Err(Status::ERROR_NATIVE_WINDOW_IN_USE_KHR);
            }
            Owner::Layer(transport) => transport.clone(),
            Owner::Unclaimed => {
                let node = Arc::new(drm::Node::open(export.node).ok_or(FAILED)?);
                // SAFETY: the window is live, as the caller guarantees.
                let wire = unsafe { self.window.open() }?;
                // SAFETY: the private window belongs to the same desktop and
                // outlives the Vulkan surface, which Transport destroys first.
                let shadow = unsafe { self.window.shadow(&wire, &self.surfaces) }?;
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
        Ok(Claim {
            transport,
            modifiers,
        })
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
    fn a_layout_is_shared_by_both_sides_and_is_never_linear() {
        const TILED: [u64; 2] = [0x0200_0000_1040_1b04, 0x0200_0000_0000_0a04];
        let common =
            |exported: &[u64], imported: &[u64]| shared(exported, |m| imported.contains(&m));
        let radeon = [TILED[0], TILED[1], LINEAR];
        assert_eq!(common(&radeon, &radeon), TILED);
        assert_eq!(common(&radeon, &[LINEAR, TILED[1]]), [TILED[1]]);
        // A compositor on another GPU.
        assert!(common(&radeon, &[NVIDIA_BLOCKS, LINEAR]).is_empty());
        // The choice stays the same however many layouts NVIDIA adds.
        let nvidia = [NVIDIA_BLOCKS - 1, NVIDIA_BLOCKS, LINEAR];
        assert_eq!(common(&nvidia, &nvidia), [NVIDIA_BLOCKS]);
        assert_eq!(common(&nvidia, &nvidia[..1]), nvidia[..1]);
    }
}
