// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Guest connection with a private event queue. Only dispatch events already
//! read by the application or WSI. Never roundtrip, read or commit a surface.
use super::{super::Refresh, vk, Arc, Record, Sink, Tag};
use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
use wayland_client::{
    backend::{Backend, ObjectId},
    protocol::{
        wl_output::{self, WlOutput},
        wl_registry,
        wl_surface::WlSurface,
    },
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum,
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
struct Output {
    name: u32,
    proxy: WlOutput,
    millihertz: u32,
}

/// One feedback request. A refresh sample has no tag and no record.
struct Request {
    tag: Option<Tag>,
    synced: AtomicU32,
}

struct State {
    sink: Option<Arc<Sink>>,
    refresh: Arc<Refresh>,
    outputs: Vec<Output>,
    presentation: Option<(u32, WpPresentation)>,
    clock: Option<u32>,
    pending: u32,
    missed: u64,
}

impl Observer {
    pub(super) unsafe fn new(
        info: &vk::WaylandSurfaceCreateInfoKHR<'_>,
        sink: Option<Arc<Sink>>,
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
                refresh,
                outputs: Vec::new(),
                presentation: None,
                clock: None,
                pending: 0,
                missed: 0,
            },
        })
    }

    /// Requests feedback that only updates the refresh.
    pub(in crate::layer::surface) fn sample(&mut self) {
        self.request(None);
    }

    pub(super) fn request(&mut self, tag: Option<Tag>) -> bool {
        if self.queue.dispatch_pending(&mut self.state).is_ok() && self.state.pending < 128 {
            if let Some((_, presentation)) = &self.state.presentation {
                presentation.feedback(
                    &self.surface,
                    &self.queue.handle(),
                    Request {
                        tag,
                        synced: AtomicU32::new(0),
                    },
                );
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
        for output in self.state.outputs.drain(..) {
            output.retire();
        }
        if let Some(sink) = &self.state.sink {
            sink.send(Record::End(self.state.pending, self.state.missed));
        }
    }
}

impl Output {
    fn retire(self) {
        // The release request arrived in version 3.
        if self.proxy.version() >= 3 {
            self.proxy.release();
        }
    }
}

impl State {
    // The rate of the only bound output, or zero.
    fn only(&self) -> u32 {
        match self.outputs.as_slice() {
            [output] => output.millihertz,
            _ => 0,
        }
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
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } if interface == "wl_output" && state.outputs.len() < 8 => {
                state.outputs.push(Output {
                    name,
                    proxy: registry.bind(name, version.min(3), q, ()),
                    millihertz: 0,
                });
            }
            wl_registry::Event::GlobalRemove { name }
                if state.presentation.as_ref().is_some_and(|(n, _)| *n == name) =>
            {
                if let Some((_, p)) = state.presentation.take() {
                    p.destroy();
                }
            }
            wl_registry::Event::GlobalRemove { name } => {
                if let Some(index) = state.outputs.iter().position(|o| o.name == name) {
                    state.outputs.swap_remove(index).retire();
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<WlOutput, ()> for State {
    fn event(
        state: &mut Self,
        proxy: &WlOutput,
        event: wl_output::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_output::Event::Mode {
            flags: WEnum::Value(flags),
            refresh,
            ..
        } = event
        {
            if flags.contains(wl_output::Mode::Current) && refresh > 0 {
                if let Some(output) = state.outputs.iter_mut().find(|o| o.proxy == *proxy) {
                    output.millihertz = refresh as u32;
                }
            }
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
            wp_presentation_feedback::Event::SyncOutput { output } => {
                if let Some(output) = state.outputs.iter().find(|o| o.proxy == output) {
                    request.synced.store(output.millihertz, Relaxed);
                }
                return;
            }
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
                state
                    .refresh
                    .presented(refresh, request.synced.load(Relaxed), state.only());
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
            wp_presentation_feedback::Event::Discarded => request.tag.map(Record::Discarded),
            _ => return,
        };
        state.pending = state.pending.saturating_sub(1);
        if let (Some(sink), Some(record)) = (&state.sink, record) {
            sink.send(record);
        }
    }
}
