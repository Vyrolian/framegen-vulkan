// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! Show FIFO outputs at chosen refreshes with VK_EXT_present_timing. The
//! compositor holds each output until its time, so a late wake-up or a slow
//! copy before that does not move it. Without a fixed refresh, as with VRR,
//! outputs carry no time and follow the worker's own pacing.
use super::{output::id::Timing, vk, Result, Status, Write, FAILED};
use crate::{
    host::Host,
    layer::surface::{self, Refresh},
};
use fgvk_policy::vblank::{Refreshes, Shown};
use std::{
    ffi::c_void,
    mem, ptr,
    sync::Arc,
    time::{Duration, Instant},
};

const DOMAINS: vk::StructureType = vk::StructureType::from_raw(1_000_208_002);
const CALIBRATION: vk::StructureType = vk::StructureType::from_raw(1_000_208_009);
const STAGE_LOCAL: i32 = 1_000_208_000;
const SWAPCHAIN_LOCAL: i32 = 1_000_208_001;

#[repr(C)]
struct Domains {
    s_type: vk::StructureType,
    p_next: *mut c_void,
    count: u32,
    domains: *mut vk::TimeDomainKHR,
    ids: *mut u64,
}

#[repr(C)]
struct Calibration {
    s_type: vk::StructureType,
    p_next: *const c_void,
    swapchain: vk::SwapchainKHR,
    stage: u32,
    domain: u64,
}

type GetDomains =
    unsafe extern "system" fn(vk::Device, vk::SwapchainKHR, *mut Domains, *mut u64) -> Status;

pub(super) struct Aim {
    device: vk::Device,
    handle: vk::SwapchainKHR,
    access: Arc<Host>,
    /// The stage whose time the targets set.
    stage: u32,
    domains: GetDomains,
    calibrate: vk::PFN_vkGetCalibratedTimestampsKHR,
    refresh: Arc<Refresh>,
    refreshes: Refreshes,
}

impl Aim {
    /// # Safety
    /// The device enabled VK_EXT_present_timing with absolute times, and the
    /// live swapchain was created for them.
    pub(super) unsafe fn new(
        get_proc: vk::PFN_vkGetDeviceProcAddr,
        device: vk::Device,
        handle: vk::SwapchainKHR,
        access: Arc<Host>,
        stage: u32,
        refresh: Arc<Refresh>,
    ) -> Result<Self> {
        // SAFETY: the exact command names fix the signatures.
        let aim = unsafe {
            Self {
                device,
                handle,
                access,
                stage,
                refresh,
                refreshes: Refreshes::default(),
                domains: mem::transmute::<unsafe extern "system" fn(), GetDomains>(
                    get_proc(device, c"vkGetSwapchainTimeDomainPropertiesEXT".as_ptr())
                        .ok_or(FAILED)?,
                ),
                calibrate: mem::transmute::<
                    unsafe extern "system" fn(),
                    vk::PFN_vkGetCalibratedTimestampsKHR,
                >(
                    get_proc(device, c"vkGetCalibratedTimestampsKHR".as_ptr()).ok_or(FAILED)?,
                ),
            }
        };
        let _ = writeln!(
            std::io::stderr(),
            "framegen-vulkan: commit timing available, FIFO outputs carry their display time"
        );
        Ok(aim)
    }

    /// The driver's clock for this swapchain. It can change with the display.
    fn domain(&self) -> Option<(i32, u64)> {
        let (mut domains, mut ids, mut counter) = ([vk::TimeDomainKHR::DEVICE; 8], [0; 8], 0);
        let mut list = Domains {
            s_type: DOMAINS,
            p_next: ptr::null_mut(),
            count: 8,
            domains: domains.as_mut_ptr(),
            ids: ids.as_mut_ptr(),
        };
        // SAFETY: both arrays hold the given count.
        let status = unsafe { (self.domains)(self.device, self.handle, &mut list, &mut counter) };
        if !matches!(status, Status::SUCCESS | Status::INCOMPLETE) {
            return None;
        }
        let known = domains.map(vk::TimeDomainKHR::as_raw).into_iter().zip(ids);
        let known = known.take(list.count.min(8) as usize);
        let monotonic = vk::TimeDomainKHR::CLOCK_MONOTONIC.as_raw();
        known
            .filter(|(d, _)| [monotonic, STAGE_LOCAL, SWAPCHAIN_LOCAL].contains(d))
            .min_by_key(|(d, _)| *d)
    }

    /// Refreshes for a batch whose last output is due at this time.
    pub(super) fn assign(&mut self, due: Instant, span: Duration, outputs: usize) -> Option<Shown> {
        let Some(grid) = self.refresh.grid() else {
            self.refreshes.reset();
            return None;
        };
        // An Instant is a time of this clock, but does not reveal it.
        let ahead = due.saturating_duration_since(Instant::now());
        let due = surface::monotonic() + ahead.as_nanos() as u64;
        Some(
            self.refreshes
                .assign(grid, due, span.as_nanos() as u64, outputs),
        )
    }

    /// Show the next present from this time of CLOCK_MONOTONIC on.
    pub(super) fn at(&self, mut target: u64) -> Option<Timing> {
        self.access.with(|| {
            let (domain, id) = self.domain()?;
            if domain != vk::TimeDomainKHR::CLOCK_MONOTONIC.as_raw() {
                let node = Calibration {
                    s_type: CALIBRATION,
                    p_next: ptr::null(),
                    swapchain: self.handle,
                    stage: self.stage,
                    domain: id,
                };
                let mut clocks = [
                    vk::CalibratedTimestampInfoKHR::default()
                        .time_domain(vk::TimeDomainKHR::CLOCK_MONOTONIC),
                    vk::CalibratedTimestampInfoKHR::default()
                        .time_domain(vk::TimeDomainKHR::from_raw(domain)),
                ];
                clocks[1].p_next = ptr::from_ref(&node).cast();
                let (mut now, mut deviation) = ([0; 2], 0);
                // SAFETY: two clocks, two results, and the node is live.
                let status = unsafe {
                    (self.calibrate)(
                        self.device,
                        2,
                        clocks.as_ptr(),
                        now.as_mut_ptr(),
                        &mut deviation,
                    )
                };
                if status != Status::SUCCESS {
                    return None;
                }
                target = target.wrapping_add(now[1]).wrapping_sub(now[0]);
            }
            Some(Timing::absolute(target, id, self.stage))
        })
    }
}
