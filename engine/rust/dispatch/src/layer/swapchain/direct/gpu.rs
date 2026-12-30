// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Optional timing on the queue that actually copies the output.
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
    calibrate: Option<Calibration>,
    separate: Option<Counter>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Counter {
    bits: u32,
    host_reset: bool,
}

impl Counter {
    fn separate(family: &vk::QueueFamilyProperties, host_enabled: bool) -> Option<Self> {
        let bits = family.timestamp_valid_bits;
        // A transfer-only queue cannot record vkCmdResetQueryPool.
        let host_reset = !family
            .queue_flags
            .contains(vk::QueueFlags::VIDEO_ENCODE_KHR);
        ((32..=64).contains(&bits) && (!host_reset || host_enabled))
            .then_some(Self { bits, host_reset })
    }

    /// Only the low bits are meaningful on some NVIDIA video queues. Unwrap
    /// each pair around the nearest clock sample for detailed logs. Live only
    /// needs the difference, including when a copy straddles a wrap.
    fn ticks(self, [begin, end]: [u64; 2], anchor: Option<u64>) -> [u64; 2] {
        if self.bits == 64 {
            return [begin, end];
        }
        let wrap = 1u64 << self.bits;
        let mask = wrap - 1;
        let elapsed = end.wrapping_sub(begin) & mask;
        let low = begin & mask;
        let first = anchor
            .and_then(|sample| {
                let delta = begin.wrapping_sub(sample) & mask;
                if delta < wrap / 2 {
                    sample.checked_add(delta)
                } else {
                    sample.checked_sub(wrap - delta)
                }
            })
            .filter(|&t| t <= u64::MAX - elapsed)
            .unwrap_or(low);
        [first, first + elapsed]
    }
}

impl Clock {
    pub(super) unsafe fn load(
        instance: &loader::Instance,
        physical: vk::PhysicalDevice,
        lower: &loader::Device,
        families: [u32; 2],
        copy: Option<u32>,
        host_reset: bool,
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
            let separate = copy
                .and_then(|i| known.get(i as usize))
                .and_then(|family| Counter::separate(family, host_reset))
                .filter(|c| {
                    !c.host_reset
                        || (lower.get_proc)(lower.handle, c"vkResetQueryPool".as_ptr()).is_some()
                });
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
                    separate,
                });
            }
            let calibrate = Calibration::load(instance, physical, lower);
            Some(Self {
                period,
                include_generated: true,
                calibrate,
                separate,
            })
        }
    }

    fn sample(&self, device: &ash::Device, trace: &Trace) -> Option<u64> {
        let (times, deviation) = self.calibrate?.read(device)?;
        trace.calibration(times, deviation);
        Some(times[0])
    }
}

/// A device and monotonic clock pair, also used without tracing by Target FPS.
#[derive(Clone, Copy)]
pub(super) struct Calibration(vk::PFN_vkGetCalibratedTimestampsKHR);

impl Calibration {
    /// # Safety
    /// The instance owns the physical device and the live downstream device.
    pub(super) unsafe fn load(
        instance: &loader::Instance,
        physical: vk::PhysicalDevice,
        lower: &loader::Device,
    ) -> Option<Self> {
        // SAFETY: resolve the matching instance and device entry points from
        // their dispatch tables, then verify both domains before using them.
        unsafe {
            [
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
            })
            .map(Self)
        }
    }

    pub(super) fn read(self, device: &ash::Device) -> Option<([u64; 2], u64)> {
        let get = self.0;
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
            return Some((times, deviation));
        }
        None
    }
}

/// Two timestamps for each slot of copies.
struct Stamps(vk::QueryPool);

impl Stamps {
    unsafe fn new(handles: &mut Handles, device: &ash::Device, slots: usize) -> Option<Self> {
        let info = vk::QueryPoolCreateInfo::default()
            .query_type(vk::QueryType::TIMESTAMP)
            .query_count(2 * slots as u32);
        // SAFETY: the owning storage frees this pool after draining the worker.
        unsafe { handles.queries(device, &info) }.ok().map(Self)
    }

    /// The previous copy in this slot has retired.
    unsafe fn reset(&self, device: &ash::Device, cmd: vk::CommandBuffer, slot: usize) {
        // SAFETY: guaranteed by the caller.
        unsafe { device.cmd_reset_query_pool(cmd, self.0, 2 * slot as u32, 2) };
    }

    unsafe fn begin(
        &self,
        device: &ash::Device,
        cmd: vk::CommandBuffer,
        slot: usize,
        stage: vk::PipelineStageFlags,
    ) {
        // SAFETY: the query was reset for this copy.
        unsafe { device.cmd_write_timestamp(cmd, stage, self.0, 2 * slot as u32) };
    }

    unsafe fn end(&self, device: &ash::Device, cmd: vk::CommandBuffer, slot: usize) {
        let (stage, query) = (vk::PipelineStageFlags::BOTTOM_OF_PIPE, 2 * slot as u32 + 1);
        // SAFETY: the query was reset for this copy.
        unsafe { device.cmd_write_timestamp(cmd, stage, self.0, query) };
    }

    /// Never waits. The copy in this slot has finished.
    unsafe fn read(&self, device: &ash::Device, slot: usize) -> Option<[u64; 2]> {
        let mut ticks = [0u64; 2];
        let flags = vk::QueryResultFlags::TYPE_64;
        // SAFETY: a live pool, and results for both queries of the slot.
        unsafe { device.get_query_pool_results(self.0, 2 * slot as u32, &mut ticks, flags) }
            .is_ok()
            .then_some(ticks)
    }
}

/// Times the copies of real frames on the game's queue. A clock exists only
/// if that family counts with 64 bits.
pub(super) struct Placed {
    stamps: Stamps,
    period: f32,
}

impl Placed {
    /// # Safety
    /// The handles must live as long as the copies.
    pub(super) unsafe fn new(
        handles: &mut Handles,
        device: &ash::Device,
        clock: &Clock,
        slots: usize,
    ) -> Option<Self> {
        // SAFETY: guaranteed by the caller.
        let stamps = unsafe { Stamps::new(handles, device, slots) }?;
        let period = clock.period;
        Some(Self { stamps, period })
    }

    /// # Safety
    /// The command buffer is being recorded for a graphics queue, and the last
    /// copy of this slot has finished.
    pub(super) unsafe fn begin(&self, device: &ash::Device, cmd: vk::CommandBuffer, slot: usize) {
        // SAFETY: guaranteed by the caller.
        unsafe {
            self.stamps.reset(device, cmd, slot);
            let stage = vk::PipelineStageFlags::TRANSFER;
            self.stamps.begin(device, cmd, slot, stage);
        }
    }

    /// # Safety
    /// As for `begin`, after the copy.
    pub(super) unsafe fn end(&self, device: &ash::Device, cmd: vk::CommandBuffer, slot: usize) {
        // SAFETY: guaranteed by the caller.
        unsafe { self.stamps.end(device, cmd, slot) };
    }

    /// `ordinal` is the output that shows this copy.
    ///
    /// # Safety
    /// The copy of this slot has finished.
    pub(super) unsafe fn report(
        &self,
        device: &ash::Device,
        slot: usize,
        ordinal: u64,
        trace: &Trace,
    ) {
        // SAFETY: guaranteed by the caller.
        if let Some(ticks) = unsafe { self.stamps.read(device, slot) } {
            trace.gpu(ordinal, ticks, self.period);
        }
    }
}

pub(super) struct Queries {
    stamps: Stamps,
    clock: Clock,
    counter: Counter,
    anchor: Option<u64>,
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
        separate: bool,
        trace: &Trace,
    ) -> Option<Self> {
        let counter = if separate {
            clock.separate?
        } else {
            Counter {
                bits: 64,
                host_reset: false,
            }
        };
        // SAFETY: the owning storage frees this pool after draining the worker.
        let stamps = unsafe { Stamps::new(handles, device, SLOTS) }?;
        let anchor = clock.sample(device, trace);
        Some(Self {
            stamps,
            clock,
            counter,
            anchor,
            last: Instant::now(),
        })
    }

    /// Run for every measured execution, including cached commands.
    /// The caller has retired the previous submission in this slot.
    pub(super) unsafe fn reset_host(&self, device: &ash::Device, slot: usize) {
        if self.counter.host_reset {
            // SAFETY: feature and device command were checked at creation.
            unsafe { device.reset_query_pool(self.stamps.0, 2 * slot as u32, 2) };
        }
    }

    pub(super) unsafe fn begin(
        &self,
        device: &ash::Device,
        cmd: vk::CommandBuffer,
        slot: usize,
        generated: bool,
    ) {
        // SAFETY: the previous copy in this slot has retired before reuse.
        unsafe {
            if !self.counter.host_reset {
                self.stamps.reset(device, cmd, slot);
            }
            // A generated copy counts from the start of its commands, a real
            // one from the start of its transfer.
            let stage = if generated {
                vk::PipelineStageFlags::TOP_OF_PIPE
            } else {
                vk::PipelineStageFlags::TRANSFER
            };
            self.stamps.begin(device, cmd, slot, stage);
        }
    }

    pub(super) unsafe fn end(&self, device: &ash::Device, cmd: vk::CommandBuffer, slot: usize) {
        // SAFETY: both indices are reset on the host or in the command buffer.
        unsafe { self.stamps.end(device, cmd, slot) };
    }

    pub(super) unsafe fn collect(
        &mut self,
        device: &ash::Device,
        index: u64,
        ordinal: u64,
        trace: &Trace,
    ) {
        if self.clock.calibrate.is_some() && self.last.elapsed() >= Duration::from_secs(1) {
            self.anchor = self.clock.sample(device, trace);
            self.last = Instant::now();
        }
        // SAFETY: the existing copy fence signaled. Never wait for diagnostics.
        if let Some(ticks) = unsafe { self.stamps.read(device, slot_for(index)) } {
            trace.gpu(
                ordinal + 1,
                self.counter.ticks(ticks, self.anchor),
                self.clock.period,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copy_timing_uses_the_actual_family_and_supported_reset_method() {
        let mut f = vk::QueueFamilyProperties {
            queue_flags: vk::QueueFlags::TRANSFER,
            timestamp_valid_bits: 64,
            ..Default::default()
        };
        assert_eq!(Counter::separate(&f, false), None);
        let transfer = Counter::separate(&f, true).unwrap();
        assert!(transfer.host_reset);
        assert_eq!(transfer.ticks([12, 42], None), [12, 42]);
        f.queue_flags |= vk::QueueFlags::VIDEO_ENCODE_KHR;
        f.timestamp_valid_bits = 32;
        let video = Counter::separate(&f, false).unwrap();
        assert!(!video.host_reset);
        let wrap = 1u64 << 32;
        let ticks = [9 * wrap - 5, 6 * wrap + 8];
        assert_eq!(video.ticks(ticks, None), [wrap - 5, wrap + 8]);
        for sample in [2 * wrap - 12, 2 * wrap + 18] {
            assert_eq!(
                video.ticks(ticks, Some(sample)),
                [2 * wrap - 5, 2 * wrap + 8]
            );
        }
        f.timestamp_valid_bits = 0;
        assert_eq!(Counter::separate(&f, true), None);
    }
}
