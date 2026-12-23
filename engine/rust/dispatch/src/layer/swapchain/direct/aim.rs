// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! Show FIFO outputs at chosen refreshes with VK_EXT_present_timing. The
//! compositor holds each output until its time, so a late wake-up or a slow
//! copy before that does not move it. Without a fixed refresh, as with VRR,
//! outputs carry no time and follow the worker's own pacing, unless
//! FGVK_VRR_DISPLAY_TIMES=1 asks for their slot plus one output step.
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
    /// When the first output of the last batch was due on the display.
    first_ns: Option<u64>,
    /// Outputs carry a time without a fixed refresh too.
    unfixed: bool,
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
                first_ns: None,
                unfixed: std::env::var_os("FGVK_VRR_DISPLAY_TIMES").is_some_and(|v| v == "1"),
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
            "framegen-vulkan: commit timing available, FIFO outputs carry their display time{}",
            if aim.unfixed { ", with VRR too" } else { "" }
        );
        Ok(aim)
    }

    /// A clock of this swapchain: the one with this ID, or else the best one.
    /// They can change with the display.
    fn domain(&self, id: Option<u64>) -> Option<(i32, u64)> {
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
            .filter(|(_, known)| id.is_none_or(|id| id == *known))
            .min_by_key(|(d, _)| *d)
    }

    /// Refreshes for a batch whose last output is due at this time.
    pub(super) fn assign(
        &mut self,
        due: Instant,
        span: Duration,
        outputs: usize,
        floor_ns: Option<u64>,
    ) -> Option<Shown> {
        let Some(grid) = self.refresh.grid() else {
            self.refreshes.reset();
            return None;
        };
        // An Instant is a time of this clock, but does not reveal it.
        let ahead = due.saturating_duration_since(Instant::now());
        let due = surface::monotonic() + ahead.as_nanos() as u64;
        Some(
            self.refreshes
                .assign(grid, due, span.as_nanos() as u64, outputs, floor_ns),
        )
    }

    /// The first output of a batch was sent. It is due then, or right away.
    pub(super) fn sent(&mut self, due_ns: Option<u64>) {
        self.first_ns = Some(due_ns.unwrap_or_else(surface::monotonic));
    }

    /// How long after its slot an output is due where there is no fixed
    /// refresh to choose.
    pub(super) fn lead(&self, step: Duration) -> Option<Duration> {
        self.unfixed.then_some(step)
    }

    /// This time on CLOCK_MONOTONIC.
    pub(super) fn time(at: Instant) -> u64 {
        let (clock, now) = (surface::monotonic(), Instant::now());
        match at.checked_duration_since(now) {
            Some(ahead) => clock + ahead.as_nanos() as u64,
            None => clock.saturating_sub(now.duration_since(at).as_nanos() as u64),
        }
    }

    /// How far this clock is ahead of CLOCK_MONOTONIC.
    fn ahead(&self, (domain, id): (i32, u64), stage: u32) -> Option<u64> {
        if domain == vk::TimeDomainKHR::CLOCK_MONOTONIC.as_raw() {
            return Some(0);
        }
        let node = Calibration {
            s_type: CALIBRATION,
            p_next: ptr::null(),
            swapchain: self.handle,
            stage,
            domain: id,
        };
        let mut clocks = [
            vk::CalibratedTimestampInfoKHR::default()
                .time_domain(vk::TimeDomainKHR::CLOCK_MONOTONIC),
            vk::CalibratedTimestampInfoKHR::default()
                .time_domain(vk::TimeDomainKHR::from_raw(domain)),
        ];
        clocks[1].p_next = ptr::from_ref(&node).cast();
        let (mut now, mut deviation) = ([0_u64; 2], 0);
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
        (status == Status::SUCCESS).then(|| now[1].wrapping_sub(now[0]))
    }

    /// The time of CLOCK_MONOTONIC before which the application does not want
    /// its frame shown.
    pub(super) fn floor(&self, asked: Timing) -> Option<u64> {
        if asked.target == 0 {
            return None;
        }
        let at = if asked.relative() {
            self.first_ns? + asked.target
        } else {
            self.access.with(|| {
                let domain = self.domain(Some(asked.domain))?;
                let ahead = self.ahead(domain, asked.target_stage)?;
                Some(asked.target.wrapping_sub(ahead))
            })?
        };
        let early = self.refresh.grid().filter(|_| asked.nearest());
        Some(at - early.map_or(0, |grid| grid.period_ns / 2).min(at))
    }

    /// Show the next present from this time of CLOCK_MONOTONIC on. A report
    /// for the application stays in the clock it chose.
    pub(super) fn at(&self, target: u64, asked: Option<Timing>) -> Option<Timing> {
        let asked = asked.filter(|asked| asked.stages != 0);
        self.access.with(|| {
            let domain = self.domain(asked.map(|asked| asked.domain))?;
            let target = target.wrapping_add(self.ahead(domain, self.stage)?);
            let mut timing = Timing::absolute(target, domain.1, self.stage);
            timing.stages = asked.map_or(0, |asked| asked.stages);
            Some(timing)
        })
    }
}
