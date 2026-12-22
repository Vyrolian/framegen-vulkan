// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Guest connection with a private event queue. Only dispatch events already
//! read by the application or WSI. Never roundtrip, read or commit a surface.
use super::{vk, Arc, Record, Sink, Tag};
use wayland_client::{
    backend::{Backend, ObjectId},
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
struct State {
    sink: Arc<Sink>,
    presentation: Option<(u32, WpPresentation)>,
    clock: Option<u32>,
    pending: u32,
    missed: u64,
}

impl Observer {
    pub(super) unsafe fn new(
        info: &vk::WaylandSurfaceCreateInfoKHR<'_>,
        sink: Arc<Sink>,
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
                presentation: None,
                clock: None,
                pending: 0,
                missed: 0,
            },
        })
    }

    pub(super) fn request(&mut self, tag: Tag) -> bool {
        if self.queue.dispatch_pending(&mut self.state).is_ok() && self.state.pending < 128 {
            if let Some((_, presentation)) = &self.state.presentation {
                presentation.feedback(&self.surface, &self.queue.handle(), tag);
                self.state.pending += 1;
                return true;
            }
        }
        self.state.missed += 1;
        false
    }
}

impl Drop for Observer {
    fn drop(&mut self) {
        let _ = self.queue.dispatch_pending(&mut self.state);
        if let Some((_, p)) = self.state.presentation.take() {
            p.destroy();
        }
        self.state
            .sink
            .send(Record::End(self.state.pending, self.state.missed));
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

impl Dispatch<WpPresentationFeedback, Tag> for State {
    fn event(
        state: &mut Self,
        _: &WpPresentationFeedback,
        event: wp_presentation_feedback::Event,
        tag: &Tag,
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
                Record::Presented(
                    *tag,
                    ns,
                    state.clock.unwrap_or(u32::MAX),
                    refresh,
                    flags.into(),
                    sequence,
                )
            }
            wp_presentation_feedback::Event::Discarded => Record::Discarded(*tag),
            _ => return,
        };
        state.pending = state.pending.saturating_sub(1);
        state.sink.send(record);
    }
}
