// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! The clocks in which a driver's swapchain takes display times.
use super::{ptr, vk, Arc, Host, Status};
use std::ffi::c_void;

const DOMAINS: vk::StructureType = vk::StructureType::from_raw(1_000_208_002);
const CALIBRATION: vk::StructureType = vk::StructureType::from_raw(1_000_208_009);
const STAGE_LOCAL: i32 = 1_000_208_000;
const SWAPCHAIN_LOCAL: i32 = 1_000_208_001;

#[repr(C)]
pub struct Domains {
    s_type: vk::StructureType,
    p_next: *mut c_void,
    pub count: u32,
    pub domains: *mut vk::TimeDomainKHR,
    pub ids: *mut u64,
}

#[repr(C)]
struct Calibration {
    s_type: vk::StructureType,
    p_next: *const c_void,
    swapchain: vk::SwapchainKHR,
    stage: u32,
    domain: u64,
}

pub type GetDomains =
    unsafe extern "system" fn(vk::Device, vk::SwapchainKHR, *mut Domains, *mut u64) -> Status;

/// The clocks of a driver's swapchain.
pub struct Clocks {
    pub device: vk::Device,
    pub handle: vk::SwapchainKHR,
    pub access: Arc<Host>,
    /// The stage whose time the targets set.
    pub stage: u32,
    pub domains: GetDomains,
    pub calibrate: vk::PFN_vkGetCalibratedTimestampsKHR,
}

impl Clocks {
    /// A clock of this swapchain: the one with this ID, or else the best one.
    /// They can change with the display.
    pub fn domain(&self, id: Option<u64>) -> Option<(i32, u64)> {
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
    pub fn ahead(&self, (domain, id): (i32, u64), stage: u32) -> Option<u64> {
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
