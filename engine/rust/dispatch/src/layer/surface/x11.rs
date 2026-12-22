// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Refresh of the monitor under an X11 window. Uses its own connections, on
//! its own thread, because every round trip can block.
use super::Refresh;
use fgvk_policy::refresh;
use std::{error::Error, ffi::CStr, io::Write, sync::Arc, sync::OnceLock, thread};
use wayland_client::{
    globals::{registry_queue_init, GlobalListContents},
    protocol::{
        wl_output::{self, WlOutput},
        wl_registry,
    },
    Connection, Dispatch, QueueHandle, WEnum,
};
use x11rb::protocol::{
    randr::{ConnectionExt as _, ModeFlag},
    xproto::ConnectionExt as _,
};

type Failure = Box<dyn Error>;

// A detached thread runs this library's code. Keep it mapped.
fn pinned() -> bool {
    static PINNED: OnceLock<bool> = OnceLock::new();
    *PINNED.get_or_init(|| {
        // SAFETY: the address is in this object, and the name outlives both
        // calls. NOLOAD only adds a reference to the mapped object.
        unsafe {
            let mut info: libc::Dl_info = std::mem::zeroed();
            if libc::dladdr(pinned as *const () as *const _, &mut info) == 0
                || info.dli_fname.is_null()
            {
                return false;
            }
            let flags = libc::RTLD_NOW | libc::RTLD_NOLOAD | libc::RTLD_NODELETE;
            !libc::dlopen(CStr::from_ptr(info.dli_fname).as_ptr(), flags).is_null()
        }
    })
}

pub(super) fn start(window: u32) -> Arc<Refresh> {
    let cell = Arc::<Refresh>::default();
    if !pinned() {
        return cell;
    }
    let output = cell.clone();
    let _ = thread::Builder::new()
        .name("fgvk-x11".into())
        .spawn(move || {
            crate::contain((), || {
                let _ = match query(window) {
                    Ok((hz, source)) => {
                        output.set(hz);
                        writeln!(
                            std::io::stderr(),
                            "framegen-vulkan: x11 refresh: hz={hz} source={source}"
                        )
                    }
                    Err(e) => writeln!(
                        std::io::stderr(),
                        "framegen-vulkan: x11 refresh: hz=0 reason={e}"
                    ),
                };
            });
        });
    cell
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
            compositor(std::str::from_utf8(&info.name).ok()?)
        });
    Ok(exact.map_or((hz, "randr"), |hz| (hz, "wayland-output")))
}

#[derive(Default)]
struct Named {
    name: String,
    millihertz: u32,
}
struct Outputs(Vec<Named>);

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Outputs {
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

impl Dispatch<WlOutput, usize> for Outputs {
    fn event(
        state: &mut Self,
        _: &WlOutput,
        event: wl_output::Event,
        &index: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_output::Event::Name { name } => state.0[index].name = name,
            wl_output::Event::Mode {
                flags: WEnum::Value(flags),
                refresh,
                ..
            } if flags.contains(wl_output::Mode::Current) && refresh > 0 => {
                state.0[index].millihertz = refresh as u32;
            }
            _ => {}
        }
    }
}

fn compositor(name: &str) -> Option<f64> {
    let conn = Connection::connect_to_env().ok()?;
    let (globals, mut queue) = registry_queue_init::<Outputs>(&conn).ok()?;
    let mut state = Outputs(Vec::new());
    // Outputs before version 4 have no name to match.
    let found: Vec<_> = globals.contents().with_list(|list| {
        list.iter()
            .filter(|g| g.interface == "wl_output" && g.version >= 4)
            .map(|g| g.name)
            .collect()
    });
    let mut bound = Vec::new();
    for global in found {
        let index = state.0.len();
        state.0.push(Named::default());
        bound.push(
            globals
                .registry()
                .bind::<WlOutput, _, _>(global, 4, &queue.handle(), index),
        );
    }
    queue.roundtrip(&mut state).ok()?;
    for output in bound {
        output.release();
    }
    let _ = conn.flush();
    let output = state.0.iter().find(|o| o.name == name)?;
    refresh::from_millihertz(output.millihertz)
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
