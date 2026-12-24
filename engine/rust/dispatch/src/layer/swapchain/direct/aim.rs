// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! Show FIFO outputs at chosen refreshes with VK_EXT_present_timing, or on the
//! DMA-BUF route with the same Wayland protocol that drivers use for it. The
//! compositor holds each output until its time, so a late wake-up or a slow
//! copy before that does not move it. Without a fixed refresh, as with VRR,
//! outputs carry no time and follow the worker's own pacing, unless
//! FGVK_VRR_DISPLAY_TIMES=1 asks for their slot plus one output step.
use super::{output::id::Timing, slots::Slots, vk, Result, Status, Write, FAILED};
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

/// How the outputs of one batch get their display times.
pub(super) enum Due {
    /// Each output has its own refresh.
    Refreshes(Shown),
    /// Without a fixed refresh, this long after the output's slot.
    AfterSlot(Duration),
}

/// The clocks of a driver's swapchain.
struct Clocks {
    device: vk::Device,
    handle: vk::SwapchainKHR,
    access: Arc<Host>,
    /// The stage whose time the targets set.
    stage: u32,
    domains: GetDomains,
    calibrate: vk::PFN_vkGetCalibratedTimestampsKHR,
}

pub(super) struct Aim {
    /// None where the layer commits by itself, with times of CLOCK_MONOTONIC.
    clocks: Option<Clocks>,
    refresh: Arc<Refresh>,
    refreshes: Refreshes,
    /// When the first output of the last batch was due on the display.
    first_ns: Option<u64>,
    /// Outputs carry a time without a fixed refresh too.
    unfixed: bool,
}

impl Clocks {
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
        let clocks = unsafe {
            Clocks {
                device,
                handle,
                access,
                stage,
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
        Ok(Self::over(Some(clocks), refresh))
    }

    /// The layer's own commits carry their display time.
    pub(super) fn direct(refresh: Arc<Refresh>) -> Self {
        Self::over(None, refresh)
    }

    fn over(clocks: Option<Clocks>, refresh: Arc<Refresh>) -> Self {
        let aim = Self {
            clocks,
            refresh,
            refreshes: Refreshes::default(),
            first_ns: None,
            unfixed: std::env::var_os("FGVK_VRR_DISPLAY_TIMES").is_some_and(|v| v == "1"),
        };
        let _ = writeln!(
            std::io::stderr(),
            "framegen-vulkan: commit timing available, FIFO outputs carry their display time{}",
            if aim.unfixed { ", with VRR too" } else { "" }
        );
        aim
    }

    /// Choose the display times of one batch. None leaves its outputs to the
    /// worker's own pacing. `pace` is the step between two outputs and the
    /// time that the whole batch covers. An output has that one step for its
    /// way from its slot to the display. The batch does not come before the
    /// time that the application asked for.
    pub(super) fn plan(
        &mut self,
        slots: &mut Slots,
        pace: Option<(Duration, Duration)>,
        outputs: usize,
        asked: Option<Timing>,
    ) -> Option<Due> {
        let floor = asked.and_then(|asked| self.floor(asked));
        if let Some(ns) = floor {
            let ahead = Duration::from_nanos(ns.saturating_sub(surface::monotonic()));
            let way = pace.map_or(Duration::ZERO, |(step, _)| step);
            slots.hold(Instant::now() + ahead.saturating_sub(way));
        }
        let (step, span) = pace?;
        match self.assign(slots.last(outputs) + step, span, outputs, floor) {
            Some(shown) => Some(Due::Refreshes(shown)),
            None => self.unfixed.then_some(Due::AfterSlot(step)),
        }
    }

    /// The time from which one output may be shown, zero for none, and the
    /// request that carries it. The first output also carries the report that
    /// the application asked for.
    pub(super) fn stamp(
        &mut self,
        due: Option<&Due>,
        index: usize,
        slot: Option<Instant>,
        asked: Option<Timing>,
    ) -> (u64, Option<Timing>) {
        let first = index == 0;
        let times = match (due, slot) {
            (Some(Due::Refreshes(shown)), _) => Some((shown.from_ns(index), shown.at_ns(index))),
            (Some(Due::AfterSlot(way)), Some(slot)) => {
                let at = Self::time(slot + *way);
                Some((at, at))
            }
            _ => None,
        };
        let request = times.and_then(|(from, _)| self.at(from, asked.filter(|_| first)));
        if first {
            // Without a time it goes out right away.
            self.first_ns = Some(times.map_or_else(surface::monotonic, |(_, at)| at));
        }
        (times.map_or(0, |(from, _)| from), request)
    }

    /// Refreshes for a batch whose last output is due at this time.
    fn assign(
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

    /// This time on CLOCK_MONOTONIC.
    fn time(at: Instant) -> u64 {
        let (clock, now) = (surface::monotonic(), Instant::now());
        match at.checked_duration_since(now) {
            Some(ahead) => clock + ahead.as_nanos() as u64,
            None => clock.saturating_sub(now.duration_since(at).as_nanos() as u64),
        }
    }

    /// The time of CLOCK_MONOTONIC before which the application does not want
    /// its frame shown.
    fn floor(&self, asked: Timing) -> Option<u64> {
        if asked.target == 0 {
            return None;
        }
        let at = if asked.relative() {
            self.first_ns? + asked.target
        } else {
            let clocks = self.clocks.as_ref()?;
            clocks.access.with(|| {
                let domain = clocks.domain(Some(asked.domain))?;
                let ahead = clocks.ahead(domain, asked.target_stage)?;
                Some(asked.target.wrapping_sub(ahead))
            })?
        };
        let early = self.refresh.grid().filter(|_| asked.nearest());
        Some(at - early.map_or(0, |grid| grid.period_ns / 2).min(at))
    }

    /// Show the next present from this time of CLOCK_MONOTONIC on. A report
    /// for the application stays in the clock it chose.
    fn at(&self, target: u64, asked: Option<Timing>) -> Option<Timing> {
        let asked = asked.filter(|asked| asked.stages != 0);
        let clocks = self.clocks.as_ref()?;
        clocks.access.with(|| {
            let domain = clocks.domain(asked.map(|asked| asked.domain))?;
            let target = target.wrapping_add(clocks.ahead(domain, clocks.stage)?);
            let mut timing = Timing::absolute(target, domain.1, clocks.stage);
            timing.stages = asked.map_or(0, |asked| asked.stages);
            Some(timing)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::super::slots::MAX;
    use super::*;

    const STEP: Duration = Duration::from_millis(100);
    const STEP_NS: u64 = 100 * MS;
    /// Between two reads of the clock on a busy machine.
    const SLACK: u64 = 20 * MS;
    const MS: u64 = 1_000_000;
    const CLOCK: u64 = 9;

    unsafe extern "system" fn one_domain(
        _: vk::Device,
        _: vk::SwapchainKHR,
        list: *mut Domains,
        _: *mut u64,
    ) -> Status {
        // SAFETY: the caller supplies room for eight entries.
        unsafe {
            (*list).count = 1;
            *(*list).domains = vk::TimeDomainKHR::CLOCK_MONOTONIC;
            *(*list).ids = CLOCK;
        }
        Status::SUCCESS
    }

    unsafe extern "system" fn no_calibration(
        _: vk::Device,
        _: u32,
        _: *const vk::CalibratedTimestampInfoKHR<'_>,
        _: *mut u64,
        _: *mut u64,
    ) -> Status {
        Status::ERROR_UNKNOWN
    }

    fn aim(refresh: Refresh, unfixed: bool) -> Aim {
        Aim {
            clocks: Some(Clocks {
                device: vk::Device::null(),
                handle: vk::SwapchainKHR::null(),
                access: Arc::default(),
                stage: 1,
                domains: one_domain,
                calibrate: no_calibration,
            }),
            refresh: Arc::new(refresh),
            refreshes: Refreshes::default(),
            first_ns: None,
            unfixed,
        }
    }

    /// A batch whose first slot is a while from now.
    fn slots() -> (Instant, Slots) {
        let first = Instant::now() + Duration::from_millis(500);
        let times = std::array::from_fn::<_, MAX, _>(|i| first + STEP * i as u32);
        (first, Slots::exact(times))
    }

    const PACE: Option<(Duration, Duration)> = Some((STEP, Duration::from_millis(200)));

    #[test]
    fn a_fixed_refresh_gives_each_output_its_own() {
        let mut aim = aim(Refresh::fixed(7 * MS, STEP_NS as u32), false);
        let (_, mut slots) = slots();
        let due = aim.plan(&mut slots, PACE, 2, None);
        let Some(Due::Refreshes(shown)) = &due else {
            panic!("no refreshes");
        };
        assert_eq!(shown.at_ns(1) - shown.at_ns(0), STEP_NS);
        for index in 0..2 {
            let (from, request) = aim.stamp(due.as_ref(), index, None, None);
            assert_eq!(from, shown.from_ns(index));
            assert_eq!(request, Some(Timing::absolute(from, CLOCK, 1)));
            assert_eq!(aim.first_ns, Some(shown.at_ns(0)));
        }
    }

    #[test]
    fn a_commit_of_the_layer_has_the_same_time_and_no_request() {
        let mut aim = aim(Refresh::fixed(7 * MS, STEP_NS as u32), false);
        aim.clocks = None;
        let (_, mut slots) = slots();
        let due = aim.plan(&mut slots, PACE, 2, None);
        let Some(Due::Refreshes(shown)) = &due else {
            panic!("no refreshes");
        };
        for index in 0..2 {
            let expected = (shown.from_ns(index), None);
            assert_eq!(aim.stamp(due.as_ref(), index, None, None), expected);
        }
    }

    #[test]
    fn a_variable_refresh_has_times_only_on_request() {
        let (first, mut slots) = slots();
        assert!(aim(Refresh::default(), false)
            .plan(&mut slots, PACE, 2, None)
            .is_none());
        let mut aim = aim(Refresh::default(), true);
        let due = aim.plan(&mut slots, PACE, 2, None);
        assert!(matches!(due, Some(Due::AfterSlot(way)) if way == STEP));
        for index in 0..2 {
            let slot = first + STEP * index as u32;
            let (from, request) = aim.stamp(due.as_ref(), index, Some(slot), None);
            assert!(from.abs_diff(Aim::time(slot) + STEP_NS) < SLACK);
            assert_eq!(request, Some(Timing::absolute(from, CLOCK, 1)));
        }
        // Without a pace there is no step to add.
        assert!(aim.plan(&mut slots, None, 2, None).is_none());
    }

    #[test]
    fn an_untimed_first_output_is_due_when_it_is_sent() {
        let mut aim = aim(Refresh::default(), false);
        let before = surface::monotonic();
        assert_eq!(aim.stamp(None, 0, None, None), (0, None));
        let sent = aim.first_ns.unwrap();
        assert!((before..=surface::monotonic()).contains(&sent));
        assert_eq!(aim.stamp(None, 1, None, None), (0, None));
        assert_eq!(aim.first_ns, Some(sent));
    }

    #[test]
    fn the_application_can_hold_a_batch_back() {
        let (first, mut slots) = slots();
        let mut aim = aim(Refresh::default(), true);
        let wanted = Aim::time(first) + 300 * MS;
        let asked = Timing::absolute(wanted, CLOCK, 1);
        aim.plan(&mut slots, PACE, 2, Some(asked));
        // The first slot leaves one step for the way to the display.
        let held = Aim::time(slots.last(1));
        assert!(held.abs_diff(wanted - STEP_NS) < SLACK);
        assert_eq!(slots.floor(0), Some(slots.last(1)));
        assert_eq!(slots.last(2) - slots.last(1), STEP);
        // Zero asks for no time.
        let (_, mut free) = self::slots();
        aim.plan(&mut free, PACE, 2, Some(Timing::absolute(0, CLOCK, 1)));
        assert_eq!(free.floor(0), None);
    }
}
