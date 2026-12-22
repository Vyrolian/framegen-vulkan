// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Guest connection with a private event queue. Presents only dispatch events
//! already read by the application or WSI. The FIFO wait also reads, by the
//! protocol that lets several threads share the socket. Never roundtrip or
//! commit a surface.
//! Never bind wl_output here. The compositor names every output object of the
//! client in wl_surface.enter, and Wine writes through the user data of each
//! one as if it were its own.
use super::{super::Refresh, clock, live, now, vk, Arc, Event, Live, Record, Sink, Tag};
use std::{
    io,
    os::fd::AsRawFd,
    sync::atomic::{AtomicU64, Ordering::Relaxed},
    time::Instant,
};

/// Identifies feedback requests across the process.
static NEXT: AtomicU64 = AtomicU64::new(1);
use wayland_client::{
    backend::{Backend, ObjectId, ReadEventsGuard, WaylandError},
    protocol::{wl_registry, wl_surface::WlSurface},
    Connection, Dispatch, EventQueue, Proxy, QueueHandle,
};
use wayland_protocols::wp::presentation_time::client::{
    wp_presentation::{self, WpPresentation},
    wp_presentation_feedback::{self, WpPresentationFeedback},
};

pub(in crate::layer::surface) struct Observer {
    queue: EventQueue<State>,
    surface: WlSurface,
    state: State,
}
/// One feedback request. A refresh sample has no tag and no record.
struct Request {
    tag: Option<Tag>,
    live: live::Request,
}

struct State {
    sink: Option<Arc<Sink>>,
    live: Option<Arc<Live>>,
    refresh: Arc<Refresh>,
    presentation: Option<(u32, WpPresentation)>,
    clock: Option<u32>,
    pending: u32,
    missed: u64,
}

impl Observer {
    pub(super) unsafe fn new(
        info: &vk::WaylandSurfaceCreateInfoKHR<'_>,
        sink: Option<Arc<Sink>>,
        live: Option<Arc<Live>>,
        refresh: Arc<Refresh>,
    ) -> Option<Self> {
        if info.display.is_null() || info.surface.is_null() {
            return None;
        }
        // SAFETY: the caller owns the display and surface through Vulkan
        // surface destruction. No ownership of either proxy is transferred.
        let (backend, id) = unsafe {
            (
                Backend::from_foreign_display(info.display.cast()),
                ObjectId::from_ptr(WlSurface::interface(), info.surface.cast()).ok()?,
            )
        };
        let conn = Connection::from_backend(backend);
        let surface = WlSurface::from_id(&conn, id).ok()?;
        let queue = conn.new_event_queue();
        conn.display().get_registry(&queue.handle(), ());
        Some(Self {
            queue,
            surface,
            state: State {
                sink,
                live,
                refresh,
                presentation: None,
                clock: None,
                pending: 0,
                missed: 0,
            },
        })
    }

    /// More than `left` outputs are not shown yet. Returns the read that
    /// waits for the next event.
    pub(in crate::layer::surface) fn above(&mut self, left: u32) -> Option<Pending> {
        loop {
            self.queue.dispatch_pending(&mut self.state).ok()?;
            if self.state.pending <= left {
                return None;
            }
            self.queue.flush().ok()?;
            // None means that events arrived since the dispatch.
            if let Some(guard) = self.queue.prepare_read() {
                return Some(Pending(guard));
            }
        }
    }

    /// Requests feedback that only updates the refresh.
    pub(in crate::layer::surface) fn sample(&mut self) {
        self.request(None);
    }

    pub(super) fn request(&mut self, tag: Option<Tag>) -> bool {
        if self.queue.dispatch_pending(&mut self.state).is_ok() && self.state.pending < 128 {
            if let Some((_, presentation)) = &self.state.presentation {
                let live = self.state.reading(tag);
                presentation.feedback(&self.surface, &self.queue.handle(), Request { tag, live });
                self.state.pending += 1;
                return true;
            }
        }
        self.state.missed += 1;
        false
    }
}

/// One announced read of the shared socket. Dropping it cancels the read.
pub(in crate::layer::surface) struct Pending(ReadEventsGuard);

impl Pending {
    /// False once `end` has passed or the connection failed. Another thread's
    /// read also ends the sleep.
    pub(in crate::layer::surface) fn read(self, end: Instant) -> bool {
        let left = end.saturating_duration_since(Instant::now());
        let mut wait = libc::pollfd {
            fd: self.0.connection_fd().as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: the descriptor and the struct live through the call.
        match unsafe { libc::poll(&mut wait, 1, left.as_millis() as i32) } {
            0 => false,
            1.. => match self.0.read() {
                Err(WaylandError::Io(error)) => error.kind() == io::ErrorKind::WouldBlock,
                result => result.is_ok(),
            },
            _ => io::Error::last_os_error().raw_os_error() == Some(libc::EINTR),
        }
    }
}

impl Drop for Observer {
    fn drop(&mut self) {
        let _ = self.queue.dispatch_pending(&mut self.state);
        if let Some((_, p)) = self.state.presentation.take() {
            p.destroy();
        }
        if let Some(sink) = &self.state.sink {
            sink.send(Record::End(self.state.pending, self.state.missed));
        }
    }
}

impl State {
    /// Sample both clocks for the Live panel, just before the request.
    fn reading(&self, tag: Option<Tag>) -> live::Request {
        let (Some(live), Some(tag)) = (&self.live, tag) else {
            return Default::default();
        };
        let mut request = live::Request {
            id: NEXT.fetch_add(1, Relaxed),
            at: now(),
            ..Default::default()
        };
        if let Some(id) = self.clock {
            request.clock = clock(id as _);
            request.span = now() - request.at;
        }
        live.send(Event::Requested(tag, request.id));
        request
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for State {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        q: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name, interface, ..
            } if interface == "wp_presentation" && state.presentation.is_none() => {
                state.presentation = Some((name, registry.bind(name, 1, q, ())));
            }
            wl_registry::Event::GlobalRemove { name }
                if state.presentation.as_ref().is_some_and(|(n, _)| *n == name) =>
            {
                if let Some((_, p)) = state.presentation.take() {
                    p.destroy();
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<WpPresentation, ()> for State {
    fn event(
        state: &mut Self,
        _: &WpPresentation,
        event: wp_presentation::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wp_presentation::Event::ClockId { clk_id } = event {
            state.clock = Some(clk_id);
        }
    }
}

impl Dispatch<WpPresentationFeedback, Request> for State {
    fn event(
        state: &mut Self,
        _: &WpPresentationFeedback,
        event: wp_presentation_feedback::Event,
        request: &Request,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let record = match event {
            wp_presentation_feedback::Event::Presented {
                tv_sec_hi,
                tv_sec_lo,
                tv_nsec,
                refresh,
                seq_hi,
                seq_lo,
                flags,
            } => {
                let seconds = (u64::from(tv_sec_hi) << 32) | u64::from(tv_sec_lo);
                let sequence = (u64::from(seq_hi) << 32) | u64::from(seq_lo);
                let ns = seconds
                    .saturating_mul(1_000_000_000)
                    .saturating_add(tv_nsec.into());
                state.refresh.presented(refresh);
                if let (Some(live), Some(tag)) = (&state.live, request.tag) {
                    live.send(Event::Presented {
                        tag,
                        request: request.live,
                        at: ns,
                        refresh,
                        flags: flags.into(),
                    });
                }
                request.tag.map(|tag| {
                    Record::Presented(
                        tag,
                        ns,
                        state.clock.unwrap_or(u32::MAX),
                        refresh,
                        flags.into(),
                        sequence,
                    )
                })
            }
            wp_presentation_feedback::Event::Discarded => {
                if let (Some(live), Some(_)) = (&state.live, request.tag) {
                    live.send(Event::Discarded(request.live.id));
                }
                request.tag.map(Record::Discarded)
            }
            _ => return,
        };
        state.pending = state.pending.saturating_sub(1);
        if let (Some(sink), Some(record)) = (&state.sink, record) {
            sink.send(record);
        }
    }
}
