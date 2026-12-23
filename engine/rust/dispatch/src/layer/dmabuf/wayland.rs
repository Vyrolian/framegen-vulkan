// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Protocol objects of one application surface, on a private event queue.
//! A reader thread keeps the socket moving, because the driver no longer
//! presents here and the application may not dispatch often.
use super::{Result, FAILED};
use ash::vk::{self, Result as Status};
use std::{
    ffi::c_void,
    os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd},
    sync::{
        atomic::{AtomicBool, Ordering::SeqCst},
        Arc, Condvar, Mutex, PoisonError,
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};
use wayland_client::{
    backend::{Backend, ObjectId},
    delegate_noop, event_created_child,
    protocol::{
        wl_buffer::WlBuffer, wl_compositor::WlCompositor, wl_registry, wl_surface::WlSurface,
    },
    Connection, Dispatch, EventQueue, Proxy, QueueHandle,
};
use wayland_protocols::wp::{
    linux_dmabuf::zv1::client::{
        zwp_linux_buffer_params_v1::{self, ZwpLinuxBufferParamsV1},
        zwp_linux_dmabuf_v1::{self, ZwpLinuxDmabufV1},
    },
    linux_drm_syncobj::v1::client::{
        wp_linux_drm_syncobj_manager_v1::WpLinuxDrmSyncobjManagerV1,
        wp_linux_drm_syncobj_surface_v1::WpLinuxDrmSyncobjSurfaceV1,
        wp_linux_drm_syncobj_timeline_v1::WpLinuxDrmSyncobjTimelineV1,
    },
    presentation_time::client::{
        wp_presentation::WpPresentation,
        wp_presentation_feedback::{self, WpPresentationFeedback},
    },
    tearing_control::v1::client::{
        wp_tearing_control_manager_v1::WpTearingControlManagerV1,
        wp_tearing_control_v1::{PresentationHint, WpTearingControlV1},
    },
};

// Opaque formats, because the swapchain requires opaque composition.
const XBGR8888: u32 = u32::from_le_bytes(*b"XB24");
const XRGB8888: u32 = u32::from_le_bytes(*b"XR24");

fn fourcc(format: vk::Format) -> Option<u32> {
    match format {
        vk::Format::R8G8B8A8_UNORM => Some(XBGR8888),
        vk::Format::B8G8R8A8_UNORM => Some(XRGB8888),
        _ => None,
    }
}

#[derive(Default)]
pub(super) struct Events {
    compositor: Option<WlCompositor>,
    dmabuf: Option<ZwpLinuxDmabufV1>,
    sync: Option<WpLinuxDrmSyncobjManagerV1>,
    tearing: Option<WpTearingControlManagerV1>,
    presentation: Option<WpPresentation>,
    /// Each format with a layout that the compositor imports.
    formats: Vec<(u32, u64)>,
}

delegate_noop!(Events: ignore WlCompositor);
delegate_noop!(Events: ignore WlSurface);
delegate_noop!(Events: ignore WpPresentation);
delegate_noop!(Events: WpLinuxDrmSyncobjManagerV1);
delegate_noop!(Events: WpLinuxDrmSyncobjSurfaceV1);
delegate_noop!(Events: WpLinuxDrmSyncobjTimelineV1);
delegate_noop!(Events: WpTearingControlManagerV1);
delegate_noop!(Events: WpTearingControlV1);

impl Dispatch<wl_registry::WlRegistry, ()> for Events {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        q: &QueueHandle<Self>,
    ) {
        let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        else {
            return;
        };
        match interface.as_str() {
            "wl_compositor" if version >= 4 => {
                state
                    .compositor
                    .get_or_insert_with(|| registry.bind(name, 4, q, ()));
            }
            // Version 3 lists the modifiers without a feedback table.
            "zwp_linux_dmabuf_v1" if version >= 3 => {
                state
                    .dmabuf
                    .get_or_insert_with(|| registry.bind(name, 3, q, ()));
            }
            "wp_linux_drm_syncobj_manager_v1" => {
                state
                    .sync
                    .get_or_insert_with(|| registry.bind(name, 1, q, ()));
            }
            "wp_tearing_control_manager_v1" => {
                state
                    .tearing
                    .get_or_insert_with(|| registry.bind(name, 1, q, ()));
            }
            "wp_presentation" => {
                state
                    .presentation
                    .get_or_insert_with(|| registry.bind(name, 1, q, ()));
            }
            _ => {}
        }
    }
}

impl Dispatch<ZwpLinuxDmabufV1, ()> for Events {
    fn event(
        state: &mut Self,
        _: &ZwpLinuxDmabufV1,
        event: zwp_linux_dmabuf_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwp_linux_dmabuf_v1::Event::Modifier {
            format,
            modifier_hi,
            modifier_lo,
        } = event
        {
            let modifier = (u64::from(modifier_hi) << 32) | u64::from(modifier_lo);
            if format == XBGR8888 || format == XRGB8888 {
                state.formats.push((format, modifier));
            }
        }
    }
}

/// The newest present ID that the compositor has shown or replaced.
#[derive(Default)]
pub(super) struct Settled {
    latest: Mutex<u64>,
    changed: Condvar,
}

impl Settled {
    fn reach(&self, id: u64) {
        let mut latest = self.latest.lock().unwrap_or_else(PoisonError::into_inner);
        *latest = id.max(*latest);
        self.changed.notify_all();
    }

    pub fn wait(&self, id: u64, timeout: Duration, alive: impl Fn() -> bool) -> Status {
        // Notice a lost connection between two notifications.
        const SLICE: Duration = Duration::from_millis(50);
        let started = Instant::now();
        let mut latest = self.latest.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            if *latest >= id {
                return Status::SUCCESS;
            }
            if !alive() {
                return Status::ERROR_OUT_OF_DATE_KHR;
            }
            let left = timeout.saturating_sub(started.elapsed());
            if left.is_zero() {
                return Status::TIMEOUT;
            }
            latest = self
                .changed
                .wait_timeout(latest, left.min(SLICE))
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }
}

impl Dispatch<WpPresentationFeedback, (Arc<Settled>, u64)> for Events {
    fn event(
        _: &mut Self,
        _: &WpPresentationFeedback,
        event: wp_presentation_feedback::Event,
        (settled, id): &(Arc<Settled>, u64),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if !matches!(event, wp_presentation_feedback::Event::SyncOutput { .. }) {
            settled.reach(*id);
        }
    }
}

struct Owned {
    sync: WpLinuxDrmSyncobjSurfaceV1,
    tearing: WpTearingControlV1,
    hint: Option<PresentationHint>,
}

struct Globals {
    dmabuf: ZwpLinuxDmabufV1,
    sync: WpLinuxDrmSyncobjManagerV1,
    tearing: WpTearingControlManagerV1,
    presentation: WpPresentation,
}

pub(super) struct Wire {
    connection: Connection,
    queue: QueueHandle<Events>,
    target: WlSurface,
    dummy: WlSurface,
    globals: Globals,
    formats: Vec<(u32, u64)>,
    owned: Mutex<Option<Owned>>,
    alive: Arc<AtomicBool>,
    stop: OwnedFd,
    reader: Option<JoinHandle<()>>,
}

/// One attached image with its two synchronization points.
pub(super) struct Commit<'a> {
    pub buffer: &'a WlBuffer,
    pub ready: &'a WpLinuxDrmSyncobjTimelineV1,
    pub release: &'a WpLinuxDrmSyncobjTimelineV1,
    pub point: u64,
    /// Asynchronous page flips, as for VK_PRESENT_MODE_IMMEDIATE_KHR.
    pub tearing: bool,
    pub feedback: Option<(Arc<Settled>, u64)>,
}

fn halves(value: u64) -> (u32, u32) {
    ((value >> 32) as u32, value as u32)
}

impl Wire {
    /// # Safety
    /// The display and the surface are live wl_proxy objects that outlive
    /// the result.
    pub unsafe fn open(display: *mut c_void, surface: *mut c_void) -> Result<Self> {
        if display.is_null() || surface.is_null() {
            return Err(FAILED);
        }
        // SAFETY: borrowed as in Observer::new, without taking ownership.
        let (backend, id) = unsafe {
            (
                Backend::from_foreign_display(display.cast()),
                ObjectId::from_ptr(WlSurface::interface(), surface.cast()).map_err(|_| FAILED)?,
            )
        };
        let connection = Connection::from_backend(backend);
        let target = WlSurface::from_id(&connection, id).map_err(|_| FAILED)?;
        // wl_surface.damage_buffer arrived in version 4.
        if target.version() < 4 {
            return Err(Status::ERROR_FEATURE_NOT_PRESENT);
        }
        let mut queue = connection.new_event_queue::<Events>();
        let handle = queue.handle();
        let mut events = Events::default();
        connection.display().get_registry(&handle, ());
        for _ in 0..2 {
            queue.roundtrip(&mut events).map_err(|_| FAILED)?;
        }
        let (Some(compositor), Some(dmabuf), Some(sync), Some(tearing), Some(presentation)) = (
            events.compositor.take(),
            events.dmabuf.take(),
            events.sync.take(),
            events.tearing.take(),
            events.presentation.take(),
        ) else {
            return Err(Status::ERROR_FEATURE_NOT_PRESENT);
        };
        // SAFETY: eventfd takes no pointers and returns a new descriptor.
        let stop = unsafe {
            let fd = libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK);
            if fd < 0 {
                return Err(FAILED);
            }
            OwnedFd::from_raw_fd(fd)
        };
        let alive = Arc::new(AtomicBool::new(true));
        let (running, wake) = (alive.clone(), stop.try_clone().map_err(|_| FAILED)?);
        let dummy = compositor.create_surface(&handle, ());
        let formats = std::mem::take(&mut events.formats);
        let reader = std::thread::Builder::new()
            .name("fgvk-wayland".into())
            .spawn(move || {
                read(&mut queue, &mut events, &wake);
                running.store(false, SeqCst);
            })
            .map_err(|_| Status::ERROR_OUT_OF_HOST_MEMORY)?;
        Ok(Self {
            connection,
            queue: handle,
            target,
            dummy,
            globals: Globals {
                dmabuf,
                sync,
                tearing,
                presentation,
            },
            formats,
            owned: Mutex::default(),
            alive,
            stop,
            reader: Some(reader),
        })
    }

    pub fn dummy(&self) -> *mut c_void {
        self.dummy.id().as_ptr().cast()
    }

    pub fn supports(&self, format: vk::Format, modifier: u64) -> bool {
        fourcc(format).is_some_and(|f| self.formats.contains(&(f, modifier)))
    }

    pub fn alive(&self) -> bool {
        self.alive.load(SeqCst) && self.connection.backend().last_error().is_none()
    }

    fn owned(&self) -> std::sync::MutexGuard<'_, Option<Owned>> {
        self.owned.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Take the surface's explicit synchronization. Only one object can hold
    /// it, so the driver must not present on this surface.
    pub fn activate(&self) {
        self.owned().get_or_insert_with(|| Owned {
            sync: self.globals.sync.get_surface(&self.target, &self.queue, ()),
            tearing: self
                .globals
                .tearing
                .get_tearing_control(&self.target, &self.queue, ()),
            hint: None,
        });
    }

    pub fn deactivate(&self) {
        if let Some(owned) = self.owned().take() {
            owned.sync.destroy();
            owned.tearing.destroy();
            let _ = self.connection.flush();
        }
    }

    pub fn timeline(&self, object: &OwnedFd) -> WpLinuxDrmSyncobjTimelineV1 {
        self.globals
            .sync
            .import_timeline(object.as_fd(), &self.queue, ())
    }

    pub fn import(&self) -> Import {
        let queue = self.connection.new_event_queue();
        Import {
            queue,
            state: Imported::default(),
        }
    }

    pub fn commit(&self, commit: Commit<'_>) -> bool {
        let mut owned = self.owned();
        let Some(owned) = owned.as_mut() else {
            return false;
        };
        let hint = if commit.tearing {
            PresentationHint::Async
        } else {
            PresentationHint::Vsync
        };
        if owned.hint != Some(hint) {
            owned.tearing.set_presentation_hint(hint);
            owned.hint = Some(hint);
        }
        let (high, low) = halves(commit.point);
        self.target.attach(Some(commit.buffer), 0, 0);
        self.target.damage_buffer(0, 0, i32::MAX, i32::MAX);
        owned.sync.set_acquire_point(commit.ready, high, low);
        owned.sync.set_release_point(commit.release, high, low);
        if let Some(data) = commit.feedback {
            self.globals
                .presentation
                .feedback(&self.target, &self.queue, data);
        }
        self.target.commit();
        // A full socket is not an error. The reader or the next commit
        // flushes the rest.
        let _ = self.connection.flush();
        self.alive()
    }
}

impl Drop for Wire {
    fn drop(&mut self) {
        self.deactivate();
        // SAFETY: eight readable bytes for a live eventfd.
        unsafe { libc::write(self.stop.as_raw_fd(), std::ptr::from_ref(&1u64).cast(), 8) };
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
        self.dummy.destroy();
        self.globals.dmabuf.destroy();
        self.globals.sync.destroy();
        self.globals.tearing.destroy();
        self.globals.presentation.destroy();
        let _ = self.connection.flush();
    }
}

fn read(queue: &mut EventQueue<Events>, events: &mut Events, stop: &OwnedFd) {
    loop {
        if queue.dispatch_pending(events).is_err() {
            return;
        }
        let _ = queue.flush();
        let Some(guard) = queue.prepare_read() else {
            continue;
        };
        let mut waits =
            [guard.connection_fd().as_raw_fd(), stop.as_raw_fd()].map(|fd| libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            });
        // SAFETY: both descriptors and the array live through the call. Other
        // threads may read the socket first, which wakes every reader.
        let ready = unsafe { libc::poll(waits.as_mut_ptr(), 2, -1) };
        if waits[1].revents != 0 {
            return;
        }
        if ready < 0 {
            if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return;
        }
        match guard.read() {
            Ok(_) => {}
            Err(wayland_client::backend::WaylandError::Io(error))
                if error.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(_) => return,
        }
    }
}

/// Buffers of one swapchain. Their queue lives as long as they do.
pub(super) struct Import {
    queue: EventQueue<Imported>,
    state: Imported,
}

#[derive(Default)]
struct Imported {
    buffer: Option<WlBuffer>,
}

delegate_noop!(Imported: ignore WlBuffer);

impl Dispatch<ZwpLinuxBufferParamsV1, ()> for Imported {
    fn event(
        state: &mut Self,
        _: &ZwpLinuxBufferParamsV1,
        event: zwp_linux_buffer_params_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwp_linux_buffer_params_v1::Event::Created { buffer } = event {
            state.buffer = Some(buffer);
        }
    }

    event_created_child!(Imported, ZwpLinuxBufferParamsV1, [
        zwp_linux_buffer_params_v1::EVT_CREATED_OPCODE => (WlBuffer, ()),
    ]);
}

/// The memory plane of an exported image.
pub(super) struct Plane {
    pub file: OwnedFd,
    pub offset: u32,
    pub pitch: u32,
    pub extent: vk::Extent2D,
    pub format: vk::Format,
    pub modifier: u64,
}

impl Import {
    /// The compositor can refuse the buffer without a protocol error.
    pub fn buffer(&mut self, wire: &Wire, plane: Plane) -> Result<WlBuffer> {
        let format = fourcc(plane.format).ok_or(Status::ERROR_FORMAT_NOT_SUPPORTED)?;
        let params = wire.globals.dmabuf.create_params(&self.queue.handle(), ());
        let (high, low) = halves(plane.modifier);
        params.add(plane.file.as_fd(), 0, plane.offset, plane.pitch, high, low);
        params.create(
            plane.extent.width as i32,
            plane.extent.height as i32,
            format,
            zwp_linux_buffer_params_v1::Flags::empty(),
        );
        let answered = self.queue.roundtrip(&mut self.state);
        params.destroy();
        answered.map_err(|_| Status::ERROR_SURFACE_LOST_KHR)?;
        self.state.buffer.take().ok_or(FAILED)
    }

    /// Discard the implicit release events, which explicit points replace.
    pub fn discard(&mut self) {
        let _ = self.queue.dispatch_pending(&mut self.state);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wait_ends_at_a_newer_present_a_lost_connection_or_its_timeout() {
        let settled = Settled::default();
        let poll = |id, alive: bool| settled.wait(id, Duration::ZERO, || alive);
        assert_eq!(poll(3, true), Status::TIMEOUT);
        assert_eq!(poll(3, false), Status::ERROR_OUT_OF_DATE_KHR);
        settled.reach(5);
        settled.reach(4);
        assert_eq!(poll(3, false), Status::SUCCESS);
        assert_eq!(poll(5, true), Status::SUCCESS);
        assert_eq!(poll(6, true), Status::TIMEOUT);
    }
}
