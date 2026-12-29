// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Optional timing for the mixed output family, if it has 64 valid timestamp bits.
use super::{loader, slot_for, SLOTS};
use crate::{handles::Handles, layer::surface::Trace};
use ash::vk;
use std::{
    mem,
    time::{Duration, Instant},
};

#[derive(Clone, Copy)]
pub(super) struct Clock {
    period: f32,
    include_generated: bool,
    calibrate: Option<vk::PFN_vkGetCalibratedTimestampsKHR>,
}

impl Clock {
    pub(super) unsafe fn load(
        instance: &loader::Instance,
        physical: vk::PhysicalDevice,
        lower: &loader::Device,
        families: [u32; 2],
    ) -> Option<Self> {
        if crate::layer::LAUNCHER.get().is_none() || !Trace::gpu_enabled() {
            return None;
        }
        // SAFETY: use the downstream instance for its own physical device.
        unsafe {
            let properties: vk::PFN_vkGetPhysicalDeviceProperties = mem::transmute((instance
                .get_proc)(
                instance.handle,
                c"vkGetPhysicalDeviceProperties".as_ptr(),
            )?);
            let mut props = vk::PhysicalDeviceProperties::default();
            properties(physical, &mut props);
            let queues: vk::PFN_vkGetPhysicalDeviceQueueFamilyProperties =
                mem::transmute((instance.get_proc)(
                    instance.handle,
                    c"vkGetPhysicalDeviceQueueFamilyProperties".as_ptr(),
                )?);
            // Older Intel GPUs only count to 36 bits.
            let mut found = [vk::QueueFamilyProperties::default(); 16];
            let mut count = found.len() as u32;
            queues(physical, &mut count, found.as_mut_ptr());
            let known = found.get(..count as usize)?;
            let whole = |family: u32| {
                known
                    .get(family as usize)
                    .is_some_and(|f| f.timestamp_valid_bits == 64)
            };
            if !families.into_iter().all(whole) {
                return None;
            }
            let period = props.limits.timestamp_period;
            if !period.is_finite() || period <= 0.0 {
                return None;
            }
            // Live needs only the elapsed ticks. Host calibration belongs
            // to detailed copy logging and would add an extra driver call.
            if !Trace::log_gpu() {
                return Some(Self {
                    period,
                    include_generated: false,
                    calibrate: None,
                });
            }
            let calibrate = [
                (
                    c"vkGetCalibratedTimestampsKHR",
                    c"vkGetPhysicalDeviceCalibrateableTimeDomainsKHR",
                ),
                (
                    c"vkGetCalibratedTimestampsEXT",
                    c"vkGetPhysicalDeviceCalibrateableTimeDomainsEXT",
                ),
            ]
            .into_iter()
            .find_map(|(get, enumerate)| {
                // Ask GDPA first. Never enable an extension for logging.
                let sample = (lower.get_proc)(lower.handle, get.as_ptr())?;
                let domains: vk::PFN_vkGetPhysicalDeviceCalibrateableTimeDomainsKHR =
                    mem::transmute((instance.get_proc)(instance.handle, enumerate.as_ptr())?);
                let mut supported = [vk::TimeDomainKHR::DEVICE; 16];
                let mut count = supported.len() as u32;
                if domains(physical, &mut count, supported.as_mut_ptr()) != vk::Result::SUCCESS {
                    return None;
                }
                let available = supported.get(..count as usize)?;
                if !available.contains(&vk::TimeDomainKHR::DEVICE)
                    || !available.contains(&vk::TimeDomainKHR::CLOCK_MONOTONIC)
                {
                    return None;
                }
                Some(mem::transmute::<
                    unsafe extern "system" fn(),
                    vk::PFN_vkGetCalibratedTimestampsKHR,
                >(sample))
            });
            Some(Self {
                period,
                include_generated: true,
                calibrate,
            })
        }
    }

    fn sample(&self, device: &ash::Device, trace: &Trace) {
        let Some(get) = self.calibrate else { return };
        let info = [
            vk::TimeDomainKHR::DEVICE,
            vk::TimeDomainKHR::CLOCK_MONOTONIC,
        ]
        .map(|domain| vk::CalibratedTimestampInfoKHR::default().time_domain(domain));
        let mut times = [0; 2];
        let mut deviation = 0;
        // SAFETY: both domains were enumerated on this device. The two
        // arrays have matching lengths and live through the synchronous call.
        if unsafe {
            get(
                device.handle(),
                2,
                info.as_ptr(),
                times.as_mut_ptr(),
                &mut deviation,
            )
        } == vk::Result::SUCCESS
        {
            trace.calibration(times, deviation);
        }
    }
}

pub(super) struct Queries {
    pool: vk::QueryPool,
    clock: Clock,
    last: Instant,
}

impl Queries {
    /// Live shows only real copies. A detailed capture also records generated
    /// ones. The same choice gates command recording and the eventual read.
    pub(super) fn measures(&self, generated: bool) -> bool {
        !generated || self.clock.include_generated
    }

    pub(super) unsafe fn new(
        handles: &mut Handles,
        device: &ash::Device,
        clock: Clock,
        trace: &Trace,
    ) -> Option<Self> {
        let info = vk::QueryPoolCreateInfo::default()
            .query_type(vk::QueryType::TIMESTAMP)
            .query_count(2 * SLOTS as u32);
        // SAFETY: the owning storage frees this pool after draining the worker.
        let pool = unsafe { handles.queries(device, &info) }.ok()?;
        clock.sample(device, trace);
        Some(Self {
            pool,
            clock,
            last: Instant::now(),
        })
    }

    pub(super) unsafe fn begin(
        &self,
        device: &ash::Device,
        cmd: vk::CommandBuffer,
        slot: usize,
        generated: bool,
    ) {
        let first = 2 * slot as u32;
        // SAFETY: the previous copy in this slot has retired before reuse.
        unsafe {
            device.cmd_reset_query_pool(cmd, self.pool, first, 2);
            // A generated copy counts from the start of its commands, a real
            // one from the start of its transfer.
            let stage = if generated {
                vk::PipelineStageFlags::TOP_OF_PIPE
            } else {
                vk::PipelineStageFlags::TRANSFER
            };
            device.cmd_write_timestamp(cmd, stage, self.pool, first);
        }
    }

    pub(super) unsafe fn end(&self, device: &ash::Device, cmd: vk::CommandBuffer, slot: usize) {
        // SAFETY: begin reset both indices in this command buffer.
        unsafe {
            device.cmd_write_timestamp(
                cmd,
                vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                self.pool,
                2 * slot as u32 + 1,
            )
        };
    }

    pub(super) unsafe fn collect(
        &mut self,
        device: &ash::Device,
        index: u64,
        ordinal: u64,
        trace: &Trace,
    ) {
        let first = 2 * slot_for(index) as u32;
        let mut ticks = [0u64; 2];
        // SAFETY: the existing copy fence signaled. Never wait for diagnostics.
        if unsafe {
            device.get_query_pool_results(
                self.pool,
                first,
                &mut ticks,
                vk::QueryResultFlags::TYPE_64,
            )
        }
        .is_ok()
        {
            trace.gpu(ordinal + 1, ticks, self.clock.period);
        }
        if self.clock.calibrate.is_some() && self.last.elapsed() >= Duration::from_secs(1) {
            self.clock.sample(device, trace);
            self.last = Instant::now();
        }
    }
}
