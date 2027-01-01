// SPDX-License-Identifier: GPL-3.0-only
//! A private surface. Feedback, when available, only measures delivery.
use super::Result;
use ash::{khr, vk};
use wayland_client::{
    delegate_noop,
    globals::{registry_queue_init, GlobalListContents},
    protocol::{wl_compositor::WlCompositor, wl_registry, wl_surface::WlSurface},
    Connection, Dispatch, EventQueue, Proxy, QueueHandle,
};
use wayland_protocols::wp::presentation_time::client::{wp_presentation, wp_presentation_feedback};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};

#[derive(Default)]
struct State {
    configured: bool,
    closed: bool,
    delivered: Vec<(usize, u64, u32)>,
}
impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}
delegate_noop!(State: ignore WlCompositor);
delegate_noop!(State: ignore WlSurface);
delegate_noop!(State: ignore wp_presentation::WpPresentation);
impl Dispatch<xdg_wm_base::XdgWmBase, ()> for State {
    fn event(
        _: &mut Self,
        p: &xdg_wm_base::XdgWmBase,
        e: xdg_wm_base::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_wm_base::Event::Ping { serial } = e {
            p.pong(serial);
        }
    }
}
impl Dispatch<xdg_surface::XdgSurface, ()> for State {
    fn event(
        s: &mut Self,
        p: &xdg_surface::XdgSurface,
        e: xdg_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial } = e {
            p.ack_configure(serial);
            s.configured = true;
        }
    }
}
impl Dispatch<xdg_toplevel::XdgToplevel, ()> for State {
    fn event(
        s: &mut Self,
        _: &xdg_toplevel::XdgToplevel,
        e: xdg_toplevel::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_toplevel::Event::Close = e {
            s.closed = true;
        }
    }
}
impl Dispatch<wp_presentation_feedback::WpPresentationFeedback, usize> for State {
    fn event(
        s: &mut Self,
        _: &wp_presentation_feedback::WpPresentationFeedback,
        e: wp_presentation_feedback::Event,
        k: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use wp_presentation_feedback::Event;
        match e {
            Event::Presented {
                tv_sec_hi,
                tv_sec_lo,
                tv_nsec,
                flags,
                ..
            } => {
                let sec = (u64::from(tv_sec_hi) << 32) | u64::from(tv_sec_lo);
                s.delivered
                    .push((*k, sec * 1_000_000_000 + u64::from(tv_nsec), flags.into()));
            }
            Event::Discarded => s.delivered.push((*k, 0, 0)),
            _ => {}
        }
    }
}

pub struct Window {
    conn: Connection,
    queue: EventQueue<State>,
    state: State,
    surface: WlSurface,
    feedback: Option<wp_presentation::WpPresentation>,
    pub vk: vk::SurfaceKHR,
}
impl Window {
    pub fn new(entry: &ash::Entry, instance: &ash::Instance) -> Result<Self> {
        let conn = Connection::connect_to_env()?;
        let (globals, mut queue) = registry_queue_init::<State>(&conn)?;
        let qh = queue.handle();
        let compositor: WlCompositor = globals.bind(&qh, 1..=4, ())?;
        let surface = compositor.create_surface(&qh, ());
        let feedback = globals.bind(&qh, 1..=1, ()).ok();
        let mut state = State::default();
        // Our private refresh simulator has no shell.
        if let Ok(wm) = globals.bind::<xdg_wm_base::XdgWmBase, _, _>(&qh, 1..=1, ()) {
            let xdg = wm.get_xdg_surface(&surface, &qh, ());
            let top = xdg.get_toplevel(&qh, ());
            top.set_app_id("fgvk.isolated".into());
            top.set_fullscreen(None);
            surface.commit();
            queue.roundtrip(&mut state)?;
            if !state.configured || state.closed {
                return Err("no initial shell configure".into());
            }
        }
        let info = vk::WaylandSurfaceCreateInfoKHR::default()
            .display(conn.backend().display_ptr().cast())
            .surface(surface.id().as_ptr().cast());
        // SAFETY: the display and surface remain live until Vulkan teardown.
        let vk = unsafe {
            khr::wayland_surface::Instance::new(entry, instance)
                .create_wayland_surface(&info, None)?
        };
        Ok(Self {
            conn,
            queue,
            state,
            surface,
            feedback,
            vk,
        })
    }
    pub fn before_present(&mut self, ordinal: usize) -> Result<()> {
        self.queue.dispatch_pending(&mut self.state)?;
        if self.state.closed {
            return Err("surface closed".into());
        }
        if let Some(p) = &self.feedback {
            p.feedback(&self.surface, &self.queue.handle(), ordinal);
        }
        self.conn.flush()?;
        Ok(())
    }
    pub fn finish(&mut self) -> Result<()> {
        self.queue.roundtrip(&mut self.state)?;
        for (k, t, flags) in self.state.delivered.drain(..) {
            println!("feedback {k} {t} {flags}");
        }
        Ok(())
    }
}
