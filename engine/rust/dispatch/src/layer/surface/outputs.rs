// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Output modes, read over a connection of our own. An output object on the
//! application's connection reaches Wine, which writes through the user data
//! of every output that its surface enters.
use fgvk_policy::refresh;
use std::{ffi::CStr, sync::OnceLock, thread};
use wayland_client::{
    globals::{registry_queue_init, GlobalListContents},
    protocol::{
        wl_output::{self, WlOutput},
        wl_registry,
    },
    Connection, Dispatch, QueueHandle, WEnum,
};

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

/// Round trips can block, so they stay off the application's threads.
/// Returns whether the work was started.
pub(super) fn detached(work: impl FnOnce() + Send + 'static) -> bool {
    // A test is an executable, and that stays mapped by itself.
    (cfg!(test) || pinned())
        && thread::Builder::new()
            .name("fgvk-refresh".into())
            .spawn(move || crate::contain((), work))
            .is_ok()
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

fn query() -> Option<Vec<Named>> {
    let conn = Connection::connect_to_env().ok()?;
    let (globals, mut queue) = registry_queue_init::<Outputs>(&conn).ok()?;
    let mut state = Outputs(Vec::new());
    let found: Vec<_> = globals.contents().with_list(|list| {
        list.iter()
            .filter(|g| g.interface == "wl_output")
            .map(|g| (g.name, g.version.min(4)))
            .collect()
    });
    let mut bound = Vec::new();
    for (global, version) in found {
        let index = state.0.len();
        state.0.push(Named::default());
        bound.push(globals.registry().bind::<WlOutput, _, _>(
            global,
            version,
            &queue.handle(),
            index,
        ));
    }
    queue.roundtrip(&mut state).ok()?;
    // The connection ends here, and its objects with it.
    drop(bound);
    Some(state.0)
}

/// The rate of the output with this name. Names arrived in version 4.
pub(super) fn named(name: &str) -> Option<f64> {
    let output = query()?.into_iter().find(|o| o.name == name)?;
    refresh::from_millihertz(output.millihertz)
}

/// The rate that no output can exceed.
pub(super) fn fastest() -> Option<f64> {
    refresh::from_millihertz(query()?.iter().map(|o| o.millihertz).max()?)
}
