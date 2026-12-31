// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Guest connection with a private event queue. Only dispatch events already
//! read by the application or WSI. Never roundtrip, read or commit a surface.
//! Never bind wl_output here. The compositor names every output object of the
//! client in wl_surface.enter, and Wine writes through the user data of each
//! one as if it were its own.
use super::{super::Refresh, clock, live, now, vk, Arc, Event, Live, Record, Sink, Tag};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering::Relaxed};

/// Identifies feedback requests across the process.
static NEXT: AtomicU64 = AtomicU64::new(1);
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
/// One feedback request. A refresh sample has no tag and no record.
struct Request {
    tag: Option<Tag>,
    live: live::Request,
    output: AtomicU32,
}

/// v2 can tell us this surface's rate under VRR, but cannot distinguish it
/// from a fixed clock. Keep all timing and diagnostic events on v1.
struct Ceiling(u64);

#[cfg_attr(test, derive(Default))]
struct State {
    sink: Option<Arc<Sink>>,
    live: Option<Arc<Live>>,
    refresh: Arc<Refresh>,
    presentation: Option<(u32, WpPresentation)>,
    rates: Option<WpPresentation>,
    variable: bool,
    rate_pending: bool,
    next_rate: u64,
    outputs: Vec<u32>,
    current_output: u32,
    syncobj: Option<u32>,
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
                rates: None,
                variable: false,
                rate_pending: false,
                next_rate: 0,
                outputs: Vec::new(),
                current_output: 0,
                syncobj: None,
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

    /// Only announcements already read by the application or WSI. The
    /// driver's swapchain owns the syncobj surface, so never bind it here.
    pub(in crate::layer::surface) fn has_syncobj(&mut self) -> bool {
        self.queue.dispatch_pending(&mut self.state).is_ok() && self.state.syncobj.is_some()
    }

    pub(super) fn request(&mut self, tag: Option<Tag>) -> bool {
        if self.queue.dispatch_pending(&mut self.state).is_ok() && self.state.pending < 128 {
            if let Some((_, presentation)) = &self.state.presentation {
                let live = self.state.reading(tag);
                let request = Request {
                    tag,
                    live,
                    output: AtomicU32::new(0),
                };
                presentation.feedback(&self.surface, &self.queue.handle(), request);
                self.state.pending += 1;
                if self.state.variable && !self.state.rate_pending {
                    if let Some(rates) = &self.state.rates {
                        let at = now();
                        if at >= self.state.next_rate {
                            self.state.next_rate = at.saturating_add(1_000_000_000);
                            rates.feedback(
                                &self.surface,
                                &self.queue.handle(),
                                Ceiling(self.state.next_rate),
                            );
                            self.state.rate_pending = true;
                        }
                    }
                }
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
        if let Some(p) = self.state.rates.take() {
            p.destroy();
        }
        if let Some(sink) = &self.state.sink {
            sink.send(Record::End(self.state.pending, self.state.missed));
        }
    }
}

impl State {
    fn sync_output(&mut self, output: u32) {
        if self.current_output != output {
            self.reset_surface_rate(output);
        }
    }

    fn reset_surface_rate(&mut self, output: u32) {
        self.current_output = output;
        self.refresh.clear_surface_rate();
        self.next_rate = 0;
        self.rate_pending = false;
    }

    fn outputs_changed(&mut self) {
        self.refresh.outputs_changed();
        self.next_rate = 0;
        self.rate_pending = false;
    }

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
            } if interface == "wl_output" => {
                state.outputs.push(name);
                state.outputs_changed();
            }
            wl_registry::Event::GlobalRemove { name } if state.outputs.contains(&name) => {
                state.outputs.retain(|n| *n != name);
                state.outputs_changed();
            }
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } if interface == "wp_linux_drm_syncobj_manager_v1" && version >= 1 => {
                state.syncobj = Some(name);
            }
            wl_registry::Event::GlobalRemove { name } if state.syncobj == Some(name) => {
                state.syncobj = None;
            }
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } if interface == "wp_presentation" && state.presentation.is_none() => {
                state.presentation = Some((name, registry.bind(name, 1, q, ())));
                if version >= 2 {
                    state.rates = Some(registry.bind(name, 2, q, ()));
                }
            }
            wl_registry::Event::GlobalRemove { name }
                if state.presentation.as_ref().is_some_and(|(n, _)| *n == name) =>
            {
                if let Some((_, p)) = state.presentation.take() {
                    p.destroy();
                }
                if let Some(p) = state.rates.take() {
                    p.destroy();
                }
                state.reset_surface_rate(0);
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

impl Dispatch<WpPresentationFeedback, Ceiling> for State {
    fn event(
        state: &mut Self,
        _: &WpPresentationFeedback,
        event: wp_presentation_feedback::Event,
        request: &Ceiling,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if request.0 != state.next_rate {
            return;
        }
        match event {
            wp_presentation_feedback::Event::Presented { refresh, .. } => {
                if state.variable && state.rates.is_some() {
                    state.refresh.ceiling(refresh);
                }
            }
            wp_presentation_feedback::Event::Discarded => {}
            _ => return,
        }
        state.rate_pending = false;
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
                // One event for each binding of the same output. Use the
                // lowest existing client ID, regardless of event order.
                let id = output.id().protocol_id();
                let previous = request.output.load(Relaxed);
                if previous == 0 || id < previous {
                    request.output.store(id, Relaxed);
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
                state.sync_output(request.output.load(Relaxed));
                state.variable = refresh == 0;
                state.refresh.presented(refresh);
                let fixed = flags
                    .into_result()
                    .is_ok_and(|f| f.contains(wp_presentation_feedback::Kind::Vsync))
                    && state.clock == Some(libc::CLOCK_MONOTONIC as u32);
                state.refresh.shown(if fixed { ns } else { 0 });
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
                if let (Some(live), Some(tag)) = (&state.live, request.tag) {
                    live.send(Event::Discarded(tag, request.live.id));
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

#[test]
fn moving_the_surface_invalidates_the_old_rate_and_pending_sample() {
    let mut state = State::default();
    state.sync_output(7);
    state.refresh.presented(4_000_000);
    state.refresh.shown(100);
    state.rate_pending = true;
    state.next_rate = 123;
    state.sync_output(7);
    assert_eq!(state.refresh.hz(), Some(250.));
    assert!(state.refresh.grid().is_some());
    assert!(state.rate_pending);
    state.sync_output(9);
    assert_eq!(state.refresh.hz(), None);
    assert!(state.refresh.grid().is_none());
    assert!(!state.rate_pending);
    assert_eq!(state.next_rate, 0);
    state.refresh.ceiling(8_000_000);
    assert_eq!(state.refresh.hz(), Some(125.));
}
