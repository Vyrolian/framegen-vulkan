// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Refresh of the monitor under an X11 window. Uses its own connections, on
//! its own thread, because every round trip can block.
use super::{outputs, Refresh};
use fgvk_policy::refresh;
use std::{
    error::Error,
    sync::{Arc, Condvar, Mutex},
    time::Duration,
};
use x11rb::protocol::{
    dri3::{self, ConnectionExt as _},
    present::{self, ConnectionExt as _},
    randr::{ConnectionExt as _, ModeFlag},
    xproto::ConnectionExt as _,
};

type Failure = Box<dyn Error>;

pub(super) fn start(window: u32) -> Arc<Refresh> {
    let cell = Arc::<Refresh>::default();
    let output = cell.clone();
    outputs::detached(move || match query(window) {
        Ok((hz, source)) => {
            output.set(hz);
            log!("framegen-vulkan: x11 refresh: hz={hz} source={source}");
        }
        Err(e) => log!("framegen-vulkan: x11 refresh: hz=0 reason={e}"),
    });
    cell
}

/// How long the creation of a swapchain waits for the X server.
const LIMIT: Duration = Duration::from_millis(100);

/// Two independent answers from one bounded probe of this window's X server.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub(super) struct Capabilities {
    pub syncobj: bool,
    pub xwayland: bool,
}

/// Do not wait for the X server on every frame.
#[derive(Default)]
pub(super) struct Probe {
    asked: Mutex<Asked>,
    answered: Condvar,
}

#[derive(Default)]
enum Asked {
    #[default]
    No,
    Running,
    Known(Capabilities),
}

impl Probe {
    pub(super) fn get(self: &Arc<Self>, window: u32) -> Capabilities {
        self.ask(LIMIT, move || match capabilities(window) {
            Ok(offered) => Some(offered),
            Err(e) => {
                log!("framegen-vulkan: x11 capabilities unknown: {e}");
                None
            }
        })
        .unwrap_or_default()
    }

    /// The server can be slow, or serve only the thread that creates the
    /// swapchain. Without an answer in time this swapchain does without sync
    /// objects, and the next one finds the answer.
    fn ask(
        self: &Arc<Self>,
        limit: Duration,
        ask: impl FnOnce() -> Option<Capabilities> + Send + 'static,
    ) -> Option<Capabilities> {
        let mut asked = self.asked.lock().ok()?;
        if matches!(*asked, Asked::No) {
            let cell = self.clone();
            let started = outputs::detached(move || {
                let answer = ask().map_or(Asked::No, Asked::Known);
                if let Ok(mut asked) = cell.asked.lock() {
                    *asked = answer;
                }
                cell.answered.notify_all();
            });
            if !started {
                return None;
            }
            *asked = Asked::Running;
        }
        let running = |asked: &mut Asked| matches!(asked, Asked::Running);
        let (asked, _) = self
            .answered
            .wait_timeout_while(asked, limit, running)
            .ok()?;
        match *asked {
            Asked::Known(answer) => Some(answer),
            _ => None,
        }
    }
}

#[cfg(test)]
#[test]
fn a_slow_x_server_never_holds_up_a_swapchain() {
    use std::sync::mpsc;
    let long = Duration::from_secs(60);
    let window = Arc::<Probe>::default();
    let (answer, slow) = mpsc::channel();
    // No answer yet. The next swapchain does not ask a second time.
    let result = Capabilities {
        xwayland: true,
        syncobj: false,
    };
    assert_eq!(window.ask(Duration::ZERO, move || slow.recv().ok()), None);
    assert_eq!(window.ask(Duration::ZERO, || unreachable!()), None);
    answer.send(result).unwrap();
    assert_eq!(window.ask(long, || unreachable!()), Some(result));
    assert_eq!(window.ask(Duration::ZERO, || unreachable!()), Some(result));
    // A failed question can be asked again.
    let window = Arc::<Probe>::default();
    assert_eq!(window.ask(long, || None), None);
    assert_eq!(window.ask(long, move || Some(result)), Some(result));
    let window = Arc::<Probe>::default();
    let native = Capabilities {
        xwayland: false,
        syncobj: true,
    };
    assert_eq!(window.ask(long, move || Some(native)), Some(native));
    assert_eq!(window.ask(long, || unreachable!()), Some(native));
}

fn capabilities(window: u32) -> Result<Capabilities, Failure> {
    let (conn, _) = x11rb::connect(None)?;
    // Check the window on this connection. An inherited WAYLAND_DISPLAY
    // alone says nothing about the X server the application is using.
    let server = conn.query_extension(b"XWAYLAND")?;
    conn.get_geometry(window)?.reply()?;
    Ok(Capabilities {
        xwayland: server.reply()?.present,
        syncobj: syncobj(&conn, window)?,
    })
}

/// Mesa's X11 swapchains synchronize explicitly by the same rule, on drivers
/// that can export timeline semaphores.
fn syncobj(conn: &impl x11rb::connection::Connection, window: u32) -> Result<bool, Failure> {
    for extension in [dri3::X11_EXTENSION_NAME, present::X11_EXTENSION_NAME] {
        if conn.extension_information(extension)?.is_none() {
            return Ok(false);
        }
    }
    let images = conn.dri3_query_version(1, 4)?.reply()?;
    let presents = conn.present_query_version(1, 4)?.reply()?;
    let versions = [
        (images.major_version, images.minor_version),
        (presents.major_version, presents.minor_version),
    ];
    let offered = conn.present_query_capabilities(window)?.reply()?;
    let need = u32::from(u8::from(present::Capability::SYNCOBJ));
    Ok(versions.iter().all(|&version| version >= (1, 4)) && offered.capabilities & need != 0)
}

#[derive(Clone, Copy, Debug)]
struct Rect {
    x: i32,
    y: i32,
    width: u16,
    height: u16,
}

fn overlap(a: Rect, b: Rect) -> i64 {
    let span = |a: i32, an: u16, b: i32, bn: u16| {
        i64::from((a + i32::from(an)).min(b + i32::from(bn)) - a.max(b)).max(0)
    };
    span(a.x, a.width, b.x, b.width) * span(a.y, a.height, b.y, b.height)
}

// The active CRTC under most of the window. The first one wins a tie.
fn largest(crtcs: &[Rect], window: Rect) -> Option<usize> {
    let mut best = None;
    let mut area = 0;
    for (index, &rect) in crtcs.iter().enumerate() {
        let candidate = overlap(rect, window);
        if candidate > area {
            (best, area) = (Some(index), candidate);
        }
    }
    best
}

fn query(window: u32) -> Result<(f64, &'static str), Failure> {
    let (conn, _) = x11rb::connect(None)?;
    conn.randr_query_version(1, 3)?.reply()?;
    let geometry = conn.get_geometry(window)?.reply()?;
    let root = geometry.root;
    let at = conn.translate_coordinates(window, root, 0, 0)?.reply()?;
    let window = Rect {
        x: at.dst_x.into(),
        y: at.dst_y.into(),
        width: geometry.width,
        height: geometry.height,
    };
    let screen = conn.randr_get_screen_resources_current(root)?.reply()?;
    let mut active = Vec::new();
    for &id in &screen.crtcs {
        let info = conn
            .randr_get_crtc_info(id, screen.config_timestamp)?
            .reply()?;
        if info.mode != 0 && !info.outputs.is_empty() {
            active.push((id, info));
        }
    }
    let rects: Vec<_> = active
        .iter()
        .map(|(_, c)| Rect {
            x: c.x.into(),
            y: c.y.into(),
            width: c.width,
            height: c.height,
        })
        .collect();
    let primary = || -> Result<usize, Failure> {
        let output = conn.randr_get_output_primary(root)?.reply()?.output;
        let info = conn
            .randr_get_output_info(output, screen.config_timestamp)?
            .reply()?;
        let index = active.iter().position(|(id, _)| *id == info.crtc);
        index.ok_or_else(|| "no-active-crtc".into())
    };
    let (_, crtc) = &active[largest(&rects, window).map_or_else(primary, Ok)?];
    let mode = screen
        .modes
        .iter()
        .find(|m| m.id == crtc.mode)
        .ok_or("mode-not-found")?;
    let hz = refresh::in_range(refresh::from_mode(
        mode.dot_clock,
        mode.htotal,
        mode.vtotal,
        mode.mode_flags.contains(ModeFlag::INTERLACE),
        mode.mode_flags.contains(ModeFlag::DOUBLE_SCAN),
    ))
    .ok_or("mode-rate-out-of-range")?;
    // Xwayland synthesizes its modes, slightly off the compositor's rate.
    // The output of the same name reports the exact one.
    let exact = std::env::var_os("WAYLAND_DISPLAY")
        .filter(|v| !v.is_empty())
        .and_then(|_| {
            let info = conn
                .randr_get_output_info(crtc.outputs[0], screen.config_timestamp)
                .ok()?
                .reply()
                .ok()?;
            outputs::named(std::str::from_utf8(&info.name).ok()?)
        });
    Ok(exact.map_or((hz, "randr"), |hz| (hz, "wayland-output")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_window_belongs_to_the_monitor_it_covers_most() {
        let rect = |x, y, width, height| Rect {
            x,
            y,
            width,
            height,
        };
        let monitors = [rect(0, 0, 1920, 1080), rect(1920, 0, 2560, 1440)];
        assert_eq!(largest(&monitors, rect(100, 100, 800, 600)), Some(0));
        assert_eq!(largest(&monitors, rect(1800, 0, 1000, 800)), Some(1));
        assert_eq!(largest(&monitors, rect(1420, 0, 1000, 800)), Some(0));
        assert_eq!(largest(&monitors, rect(-900, -900, 100, 100)), None);
        assert_eq!(largest(&[], rect(0, 0, 10, 10)), None);
    }
}
