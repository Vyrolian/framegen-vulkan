// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Refresh of the monitor under an X11 window. Uses its own connections, on
//! its own thread, because every round trip can block.
use super::{outputs, Refresh};
use fgvk_policy::refresh;
use std::{error::Error, io::Write, sync::Arc};
use x11rb::protocol::{
    randr::{ConnectionExt as _, ModeFlag},
    xproto::ConnectionExt as _,
};

type Failure = Box<dyn Error>;

pub(super) fn start(window: u32) -> Arc<Refresh> {
    let cell = Arc::<Refresh>::default();
    let output = cell.clone();
    outputs::detached(move || {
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
