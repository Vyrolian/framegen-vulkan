// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! What the compositor announces and answers, on the layer's own event queue.
use super::{
    vk, wl_callback, wl_registry, wp_presentation, wp_presentation_feedback,
    zwp_linux_buffer_params_v1, zwp_linux_dmabuf_v1, Arc, AtomicBool, Connection, Dispatch,
    QueueHandle, Sender, SeqCst, Settled, WlBuffer, WlCallback, WlCompositor, WlSurface,
    WpCommitTimerV1, WpCommitTimingManagerV1, WpFifoManagerV1, WpFifoV1,
    WpLinuxDrmSyncobjManagerV1, WpLinuxDrmSyncobjSurfaceV1, WpLinuxDrmSyncobjTimelineV1,
    WpPresentation, WpPresentationFeedback, WpTearingControlManagerV1, WpTearingControlV1,
    ZwpLinuxBufferParamsV1, ZwpLinuxDmabufV1,
};
use wayland_client::{delegate_noop, event_created_child};

// Opaque formats, because the swapchain requires opaque composition.
const XBGR8888: u32 = u32::from_le_bytes(*b"XB24");
const XRGB8888: u32 = u32::from_le_bytes(*b"XR24");

pub(super) fn fourcc(format: vk::Format) -> Option<u32> {
    match format {
        vk::Format::R8G8B8A8_UNORM => Some(XBGR8888),
        vk::Format::B8G8R8A8_UNORM => Some(XRGB8888),
        _ => None,
    }
}

#[derive(Default)]
pub struct Events {
    pub compositor: Option<WlCompositor>,
    pub dmabuf: Option<ZwpLinuxDmabufV1>,
    pub sync: Option<WpLinuxDrmSyncobjManagerV1>,
    pub tearing: Option<WpTearingControlManagerV1>,
    pub presentation: Option<WpPresentation>,
    pub fifo: Option<WpFifoManagerV1>,
    pub timing: Option<WpCommitTimingManagerV1>,
    /// The clock of display times.
    pub clock: Option<u32>,
    /// Each format with a layout that the compositor imports.
    pub formats: Vec<(u32, u64)>,
}

delegate_noop!(Events: ignore WlCompositor);
delegate_noop!(Events: ignore WlSurface);
delegate_noop!(Events: WpLinuxDrmSyncobjManagerV1);
delegate_noop!(Events: WpLinuxDrmSyncobjSurfaceV1);
delegate_noop!(Events: WpLinuxDrmSyncobjTimelineV1);
delegate_noop!(Events: WpTearingControlManagerV1);
delegate_noop!(Events: WpTearingControlV1);
delegate_noop!(Events: WpFifoManagerV1);
delegate_noop!(Events: WpFifoV1);
delegate_noop!(Events: WpCommitTimingManagerV1);
delegate_noop!(Events: WpCommitTimerV1);
// Explicit points replace the implicit release events.
delegate_noop!(Events: ignore WlBuffer);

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
            "wp_fifo_manager_v1" => {
                state
                    .fifo
                    .get_or_insert_with(|| registry.bind(name, 1, q, ()));
            }
            "wp_commit_timing_manager_v1" => {
                state
                    .timing
                    .get_or_insert_with(|| registry.bind(name, 1, q, ()));
            }
            _ => {}
        }
    }
}

impl Dispatch<WpPresentation, ()> for Events {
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

impl Dispatch<WlCallback, Arc<AtomicBool>> for Events {
    fn event(
        _: &mut Self,
        _: &WlCallback,
        _: wl_callback::Event,
        queued: &Arc<AtomicBool>,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        queued.store(false, SeqCst);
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

impl Dispatch<ZwpLinuxBufferParamsV1, Sender<Option<WlBuffer>>> for Events {
    fn event(
        _: &mut Self,
        _: &ZwpLinuxBufferParamsV1,
        event: zwp_linux_buffer_params_v1::Event,
        answer: &Sender<Option<WlBuffer>>,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let _ = answer.send(match event {
            zwp_linux_buffer_params_v1::Event::Created { buffer } => Some(buffer),
            _ => None,
        });
    }

    event_created_child!(Events, ZwpLinuxBufferParamsV1, [
        zwp_linux_buffer_params_v1::EVT_CREATED_OPCODE => (WlBuffer, ()),
    ]);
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
