// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! Images for one application window through DRI3 and Present, on a connection
//! of our own. The application must not see events or errors of requests that
//! it never made.
use super::{
    wire::{Feedback, Plane, Show},
    Result, FAILED,
};
use ash::vk::{self, Result as Status};
use std::{
    collections::VecDeque,
    io::Write,
    os::fd::OwnedFd,
    sync::{
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::SeqCst},
        Arc, Mutex, PoisonError,
    },
    thread::JoinHandle,
};
use x11rb::{
    connection::{Connection as _, RequestConnection as _},
    errors::{ConnectionError, ReplyError},
    protocol::{
        dri3::ConnectionExt as _,
        present::{self, Capability, CompleteKind, ConnectionExt as _},
        xproto::{self, ClientMessageEvent, ConnectionExt as _},
        Event,
    },
    rust_connection::RustConnection,
};

/// The only depth without an alpha channel that desktops use, in 32 bits.
const DEPTH: u8 = 24;
const BITS: u8 = 32;
/// PresentConfigureNotify: the window is gone.
const DESTROYED: u32 = 1;

impl From<ConnectionError> for super::Failure {
    fn from(_: ConnectionError) -> Self {
        Self(Status::ERROR_SURFACE_LOST_KHR)
    }
}
impl From<ReplyError> for super::Failure {
    fn from(_: ReplyError) -> Self {
        Self(Status::ERROR_SURFACE_LOST_KHR)
    }
}

/// Presents that something waits for.
#[derive(Default)]
struct Pending {
    /// For the application, oldest first.
    feedback: VecDeque<(u32, Feedback)>,
    /// The last ordered one, for the next.
    ordered: Option<u32>,
}

/// Serials wrap around.
fn covers(serial: u32, earlier: u32) -> bool {
    serial.wrapping_sub(earlier) <= u32::MAX / 2
}

impl Pending {
    /// A completion also covers every earlier present of the window.
    fn complete(&mut self, serial: u32) {
        self.ordered = self.ordered.filter(|&last| !covers(serial, last));
        while let Some((oldest, _)) = self.feedback.front() {
            if !covers(serial, *oldest) {
                return;
            }
            if let Some((_, (settled, id))) = self.feedback.pop_front() {
                settled.reach(id);
            }
        }
    }
}

struct Link {
    connection: RustConnection,
    alive: AtomicBool,
    /// Width and height of the window, in the halves of one word.
    size: AtomicU64,
    pending: Mutex<Pending>,
}

fn pack(extent: vk::Extent2D) -> u64 {
    (u64::from(extent.width) << 32) | u64::from(extent.height)
}

impl Link {
    fn pending(&self) -> std::sync::MutexGuard<'_, Pending> {
        self.pending.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn resize(&self, width: u16, height: u16) {
        let (width, height) = (width.into(), height.into());
        self.size
            .store(pack(vk::Extent2D { width, height }), SeqCst);
    }

    /// Runs until the owner sends a message to the private window.
    fn read(&self, private: u32) {
        loop {
            match self.connection.wait_for_event() {
                Ok(Event::PresentCompleteNotify(event)) if event.kind == CompleteKind::PIXMAP => {
                    self.pending().complete(event.serial);
                }
                Ok(Event::PresentConfigureNotify(event)) => {
                    if event.pixmap_flags & DESTROYED != 0 {
                        self.alive.store(false, SeqCst);
                    }
                    self.resize(event.width, event.height);
                }
                Ok(Event::ClientMessage(event)) if event.window == private => return,
                // Setup waits for its own errors, so this is a lost present.
                Ok(Event::Error(error)) => {
                    if self.alive.swap(false, SeqCst) {
                        let _ = writeln!(
                            std::io::stderr(),
                            "framegen-vulkan: DMA-BUF window lost, X11 error {:?}",
                            error.error_kind
                        );
                    }
                }
                Ok(_) => {}
                Err(_) => {
                    self.alive.store(false, SeqCst);
                    return;
                }
            }
        }
    }
}

#[derive(Clone, Copy)]
enum Kind {
    Pixmap,
    Syncobj,
}

/// A name for an imported image or timeline.
pub(super) struct Object {
    link: Arc<Link>,
    id: u32,
    kind: Kind,
}

impl Drop for Object {
    fn drop(&mut self) {
        let c = &self.link.connection;
        let request = match self.kind {
            Kind::Pixmap => c.free_pixmap(self.id),
            Kind::Syncobj => c.dri3_free_syncobj(self.id),
        };
        // A lost connection has freed it already.
        if let Ok(cookie) = request {
            cookie.ignore_error();
        }
        let _ = c.flush();
    }
}

pub(super) struct Wire {
    link: Arc<Link>,
    window: u32,
    /// Unmapped, for the driver's own swapchain, which has a single pixel.
    private: u32,
    event: u32,
    modifiers: Vec<u64>,
    /// Present options of a tearing output.
    options: u32,
    serial: AtomicU32,
    reader: Option<JoinHandle<()>>,
}

impl Wire {
    pub fn open(window: u32) -> std::result::Result<Self, super::Failure> {
        const MISSING: Status = Status::ERROR_FEATURE_NOT_PRESENT;
        let (connection, screen) = RustConnection::connect(None).map_err(|_| FAILED)?;
        let c = &connection;
        for extension in [
            x11rb::protocol::dri3::X11_EXTENSION_NAME,
            present::X11_EXTENSION_NAME,
        ] {
            c.extension_information(extension)?.ok_or(MISSING)?;
        }
        let images = c.dri3_query_version(1, 4)?;
        let presents = c.present_query_version(1, 4)?;
        let (images, presents) = (images.reply()?, presents.reply()?);
        let versions = [
            (images.major_version, images.minor_version),
            (presents.major_version, presents.minor_version),
        ];
        if versions.iter().any(|&version| version < (1, 4)) {
            return Err(MISSING.into());
        }
        let event = c.generate_id().map_err(|_| FAILED)?;
        let mask = present::EventMask::COMPLETE_NOTIFY | present::EventMask::CONFIGURE_NOTIFY;
        // Follow the size first, so that no change is missed after the query.
        c.present_select_input(event, window, mask)?.check()?;
        let capabilities = c.present_query_capabilities(window)?;
        let geometry = c.get_geometry(window)?;
        let layouts = c.dri3_get_supported_modifiers(window, DEPTH, BITS)?;
        let capabilities = capabilities.reply()?.capabilities;
        let has = |c: Capability| capabilities & u32::from(u8::from(c)) != 0;
        let geometry = geometry.reply()?;
        let layouts = layouts.reply()?;
        let root = &c.setup().roots[screen];
        if !has(Capability::SYNCOBJ) || !has(Capability::ASYNC) {
            return Err(MISSING.into());
        }
        if geometry.depth != DEPTH || root.root_depth != DEPTH || geometry.root != root.root {
            return Err(Status::ERROR_FORMAT_NOT_SUPPORTED.into());
        }
        let mut options = present::Option::ASYNC;
        if has(Capability::ASYNC_MAY_TEAR) {
            options |= present::Option::ASYNC_MAY_TEAR;
        }
        let private = c.generate_id().map_err(|_| FAILED)?;
        c.create_window(
            x11rb::COPY_DEPTH_FROM_PARENT,
            private,
            root.root,
            0,
            0,
            1,
            1,
            0,
            xproto::WindowClass::INPUT_OUTPUT,
            x11rb::COPY_FROM_PARENT,
            &Default::default(),
        )?
        .check()?;
        let mut modifiers = layouts.window_modifiers;
        modifiers.extend(layouts.screen_modifiers);
        let link = Arc::new(Link {
            connection,
            alive: AtomicBool::new(true),
            size: AtomicU64::new(0),
            pending: Mutex::default(),
        });
        link.resize(geometry.width, geometry.height);
        let events = link.clone();
        let reader = std::thread::Builder::new()
            .name("fgvk-x11".into())
            .spawn(move || events.read(private))
            .map_err(|_| Status::ERROR_OUT_OF_HOST_MEMORY)?;
        Ok(Self {
            link,
            window,
            private,
            event,
            modifiers,
            options: u8::from(options).into(),
            serial: AtomicU32::new(0),
            reader: Some(reader),
        })
    }

    pub fn private(&self) -> u32 {
        self.private
    }

    /// A present of another size would leave a border or lose an edge.
    pub fn fits(&self, extent: vk::Extent2D) -> bool {
        self.link.size.load(SeqCst) == pack(extent)
    }

    pub fn supports(&self, format: vk::Format, modifier: u64) -> bool {
        format == vk::Format::B8G8R8A8_UNORM && self.modifiers.contains(&modifier)
    }

    pub fn alive(&self) -> bool {
        self.link.alive.load(SeqCst)
    }

    /// Without a target, the server shows an image at the next refresh and
    /// drops an earlier one that waits for the same.
    pub fn queued(&self) -> bool {
        self.link.pending().ordered.is_some()
    }

    pub fn deactivate(&self) {
        let c = &self.link.connection;
        let none = present::EventMask::NO_EVENT;
        if let Ok(cookie) = c.present_select_input(self.event, self.window, none) {
            cookie.ignore_error();
        }
        let _ = c.flush();
    }

    fn object(&self, id: u32, kind: Kind) -> Object {
        Object {
            link: self.link.clone(),
            id,
            kind,
        }
    }

    pub fn timeline(&self, file: OwnedFd) -> std::result::Result<Object, super::Failure> {
        let c = &self.link.connection;
        let id = c.generate_id().map_err(|_| FAILED)?;
        c.dri3_import_syncobj(id, self.window, file)?.check()?;
        Ok(self.object(id, Kind::Syncobj))
    }

    pub fn buffer(&self, plane: Plane) -> std::result::Result<Object, super::Failure> {
        let c = &self.link.connection;
        let id = c.generate_id().map_err(|_| FAILED)?;
        let (width, height) = pixels(plane.extent)?;
        c.dri3_pixmap_from_buffers(
            id,
            self.window,
            width,
            height,
            plane.pitch,
            plane.offset,
            0,
            0,
            0,
            0,
            0,
            0,
            DEPTH,
            BITS,
            plane.modifier,
            vec![plane.file],
        )?
        .check()?;
        Ok(self.object(id, Kind::Pixmap))
    }

    pub fn commit(
        &self,
        buffer: &Object,
        [ready, release]: [&Object; 2],
        point: u64,
        show: Show,
        feedback: Option<Feedback>,
    ) -> bool {
        let serial = self.serial.fetch_add(1, SeqCst);
        {
            let mut pending = self.link.pending();
            if let Some(feedback) = feedback {
                pending.feedback.push_back((serial, feedback));
            }
            if matches!(show, Show::Ordered(_)) {
                pending.ordered = Some(serial);
            }
        }
        let c = &self.link.connection;
        // An error arrives at the reader, so nothing here waits for a reply.
        let sent = c.present_pixmap_synced(
            self.window,
            buffer.id,
            serial,
            x11rb::NONE,
            x11rb::NONE,
            0,
            0,
            x11rb::NONE,
            ready.id,
            release.id,
            point,
            point,
            if show == Show::Tearing {
                self.options
            } else {
                0
            },
            0,
            0,
            0,
            &[],
        );
        sent.is_ok() && c.flush().is_ok() && self.alive()
    }
}

fn pixels(extent: vk::Extent2D) -> Result<(u16, u16)> {
    let side = |n: u32| u16::try_from(n).map_err(|_| FAILED);
    Ok((side(extent.width)?, side(extent.height)?))
}

impl Drop for Wire {
    fn drop(&mut self) {
        self.deactivate();
        let c = &self.link.connection;
        // Without an event mask it goes to the client that made the window.
        let stop = ClientMessageEvent::new(32, self.private, xproto::AtomEnum::NONE, [0u32; 5]);
        let mask = xproto::EventMask::NO_EVENT;
        if let Ok(cookie) = c.send_event(false, self.private, mask, stop) {
            cookie.ignore_error();
        }
        let _ = c.flush();
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
        if let Ok(cookie) = c.destroy_window(self.private) {
            cookie.ignore_error();
        }
        let _ = c.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::{super::wire::Settled, *};
    use std::time::Duration;

    #[test]
    fn a_completion_settles_its_present_and_all_before_it() {
        let settled = Arc::<Settled>::default();
        let mut pending = Pending::default();
        for (serial, id) in [(u32::MAX - 1, 10), (u32::MAX, 11), (0, 12), (1, 13)] {
            pending.feedback.push_back((serial, (settled.clone(), id)));
        }
        let shown = |id| settled.wait(id, Duration::ZERO, || true) == Status::SUCCESS;
        assert!(!shown(10));
        pending.complete(u32::MAX);
        assert!(shown(11) && !shown(12));
        // A late event of an older present changes nothing.
        pending.complete(u32::MAX - 1);
        assert_eq!(pending.feedback.len(), 2);
        pending.complete(1);
        assert!(shown(13) && pending.feedback.is_empty());
    }

    #[test]
    fn an_ordered_present_holds_the_next_one_until_its_own_completion() {
        let mut pending = Pending {
            ordered: Some(0),
            ..Pending::default()
        };
        pending.complete(u32::MAX);
        assert_eq!(pending.ordered, Some(0));
        pending.complete(0);
        assert_eq!(pending.ordered, None);
    }
}
