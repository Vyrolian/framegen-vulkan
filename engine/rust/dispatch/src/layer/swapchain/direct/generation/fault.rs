// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Only the single-device private test client installs this resolver. The
//! caller arms it for one synchronous provider call on the worker thread.
use super::{loader, Result, FAILED};
use ash::vk;
use std::{
    cell::Cell,
    ffi::{c_char, CStr},
    mem,
    sync::OnceLock,
};

static LOWER: OnceLock<(vk::PFN_vkGetDeviceProcAddr, vk::PFN_vkQueueSubmit)> = OnceLock::new();
thread_local! {
    static REMAINING: Cell<u32> = const {Cell::new(0)};
}

pub(super) unsafe fn install(device: &loader::Device) -> Result<vk::PFN_vkGetDeviceProcAddr> {
    // SAFETY: use only this probe device's live downstream resolver.
    unsafe {
        let raw = (device.get_proc)(device.handle, c"vkQueueSubmit".as_ptr()).ok_or(FAILED)?;
        let submit = mem::transmute::<unsafe extern "system" fn(), vk::PFN_vkQueueSubmit>(raw);
        LOWER.set((device.get_proc, submit)).map_err(|_| FAILED)?;
    }
    Ok(resolve)
}

unsafe extern "system" fn resolve(
    device: vk::Device,
    name: *const c_char,
) -> vk::PFN_vkVoidFunction {
    // SAFETY: the adapter restores the ABI identified by the borrowed name.
    unsafe {
        if CStr::from_ptr(name) == c"vkQueueSubmit" {
            Some(mem::transmute::<
                vk::PFN_vkQueueSubmit,
                unsafe extern "system" fn(),
            >(submit))
        } else {
            (LOWER.get()?.0)(device, name)
        }
    }
}

pub(super) fn reject<T>(ordinal: u32, schedule: impl FnOnce() -> T) -> T {
    REMAINING.set(ordinal);
    let result = schedule();
    REMAINING.set(0);
    result
}

unsafe extern "system" fn submit(
    queue: vk::Queue,
    count: u32,
    infos: *const vk::SubmitInfo<'_>,
    fence: vk::Fence,
) -> vk::Result {
    let left = REMAINING.get();
    if left != 0 {
        REMAINING.set(left - 1);
        if left == 1 {
            return vk::Result::ERROR_OUT_OF_DEVICE_MEMORY;
        }
    }
    let Some((_, lower)) = LOWER.get() else {
        return FAILED;
    };
    // SAFETY: all arguments pass through unchanged on the private queue.
    unsafe { lower(queue, count, infos, fence) }
}
