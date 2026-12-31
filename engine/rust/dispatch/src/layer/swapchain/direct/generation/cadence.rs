// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! The first output dates fixed intervals or Target FPS readiness. Only the
//! final output can date the beginning of spare GPU time for rate selection.
use super::{vk, Calibration, Factory, Handle, Handles, Result, Trace};
use crate::release;
use fgvk_policy::{
    steady::Steady,
    tuning::{Rule, Tuning},
    Time,
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Clock {
    Real,
    G1,
    Target,
}

impl Clock {
    pub fn select(tuning: Tuning, capacity: usize, target: u32) -> Option<Self> {
        if target != 0 || tuning.cadence_history == 0 || capacity == 0 {
            None
        } else if tuning.rules[Rule::IntervalSource] != 0 {
            Some(Self::Real)
        } else {
            Some(Self::G1)
        }
    }
}

/// Match device ticks to the layer clock before submission. Each published
/// set keeps its own reference even if the next source recalibrates.
#[derive(Clone, Copy)]
struct Anchor {
    tick: u64,
    at: Time,
    deviation: u64,
}

impl Anchor {
    fn read(clock: Calibration, device: &ash::Device) -> Option<Self> {
        let ([tick, host], deviation) = clock.read(device)?;
        let monotonic = Trace::arrival_time();
        let now = release::now();
        let at = now.ns().checked_sub(monotonic.checked_sub(host)?)?;
        (host != 0).then_some(Self {
            tick,
            at: Time::from_ns(at),
            deviation,
        })
    }

    fn time(self, tick: u64, period: f32, start: Time, observed: Time) -> Option<Time> {
        // Use the late edge of the calibration error so the cap cannot
        // claim extra idle time. Never date a finish outside its source.
        let ns = (tick.wrapping_sub(self.tick) as f64 * f64::from(period)).ceil() as u64;
        let end = self.at.ns().checked_add(ns)?;
        let latest = Time::from_ns(end.checked_add(self.deviation)?);
        (end >= start.ns() && latest <= observed).then_some(latest)
    }
}

pub(super) struct Target {
    clock: Calibration,
    anchor: Option<Anchor>,
    sampled: Option<Time>,
}

impl Target {
    pub fn new(clock: Calibration) -> Self {
        Self {
            clock,
            anchor: None,
            sampled: None,
        }
    }

    fn sample(&mut self, device: &ash::Device) -> Option<Anchor> {
        let now = release::now();
        if self.sampled.is_none_or(|at| now.since(at) >= 1_000_000_000) {
            self.sampled = Some(now);
            self.anchor = Anchor::read(self.clock, device);
        }
        self.anchor
    }
}

pub(in crate::layer::swapchain::direct) struct Tick {
    clock: Clock,
    tick: u64,
    period: f32,
    anchor: Option<Anchor>,
}

impl Tick {
    pub fn observe(self, steady: &mut Steady, seen: Option<Time>) {
        // The worker observes generation. It cannot date the source copy.
        let host = match self.clock {
            Clock::G1 => seen,
            Clock::Real => None,
            Clock::Target => return,
        };
        steady.first_tick(self.tick, self.period, host);
    }

    pub fn target_time(self, start: Time, observed: Time) -> Option<Time> {
        self.anchor?.time(self.tick, self.period, start, observed)
    }
}

#[derive(Clone, Copy)]
pub(super) struct Stamp {
    command: vk::CommandBuffer,
    last: Option<vk::CommandBuffer>,
    anchor: Option<Anchor>,
    pool: vk::QueryPool,
    index: u32,
    period: f32,
    pub split: bool,
    pub clock: Option<Clock>,
}

impl Stamp {
    // The split trace prefixes the usual G1 and optional final timestamp
    // with both ends of the source copy. A real-only clock reuses slot zero.
    fn first_index(index: u32, split: bool) -> u32 {
        index + 2 * u32::from(split)
    }

    pub fn calibrate(&mut self, target: &mut Target, device: &ash::Device, last: bool) -> bool {
        if !last {
            self.last = None;
        }
        self.anchor = target.sample(device);
        self.anchor.is_some()
    }

    pub fn for_batch(mut self, count: usize, eligible: bool, trace: bool) -> Option<Self> {
        if !eligible {
            self.clock = None;
        }
        (count > 0 && (self.clock.is_some() || self.split && trace)).then_some(self)
    }

    pub fn command(self) -> Option<vk::CommandBuffer> {
        (self.split || matches!(self.clock, Some(Clock::G1 | Clock::Target)))
            .then_some(self.command)
    }

    pub fn last_command(self) -> Option<vk::CommandBuffer> {
        self.last.filter(|_| self.clock == Some(Clock::Target))
    }

    /// Only read after the previous submission's final timeline value.
    pub fn end_tick(self, device: &ash::Device, count: usize) -> Result<Option<Tick>> {
        if self.clock != Some(Clock::Target)
            || count == 0
            || count > 1 && self.last_command().is_none()
        {
            return Ok(None);
        }
        let index = Self::first_index(self.index, self.split) + u32::from(count > 1);
        let mut tick = [0u64];
        // SAFETY: the owner checked the source's final signal before this
        // read and cannot reuse the set until the next generation submit.
        match unsafe {
            device.get_query_pool_results(
                self.pool,
                index,
                &mut tick,
                vk::QueryResultFlags::TYPE_64,
            )
        } {
            Ok(()) => Ok(self.tick(tick[0])),
            Err(vk::Result::ERROR_DEVICE_LOST) => Err(vk::Result::ERROR_DEVICE_LOST),
            Err(_) => Ok(None),
        }
    }

    pub fn before_copy(self, device: &ash::Device, cmd: vk::CommandBuffer) {
        if !self.split {
            return;
        }
        // SAFETY: this command owns both source queries after the submit waits.
        unsafe {
            device.cmd_reset_query_pool(cmd, self.pool, self.index, 2);
            device.cmd_write_timestamp(
                cmd,
                vk::PipelineStageFlags::TOP_OF_PIPE,
                self.pool,
                self.index,
            );
        }
    }

    pub fn copied(self, device: &ash::Device, cmd: vk::CommandBuffer) {
        if !self.split && self.clock != Some(Clock::Real) {
            return;
        }
        // SAFETY: this source owns the set. Its previous release orders reuse.
        unsafe {
            if !self.split {
                device.cmd_reset_query_pool(cmd, self.pool, self.index, 1);
            }
            device.cmd_write_timestamp(
                cmd,
                vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                self.pool,
                self.index + u32::from(self.split),
            );
        }
    }

    pub fn read(
        self,
        device: &ash::Device,
        trace: Option<&Trace>,
        count: usize,
    ) -> Result<Option<Tick>> {
        let ready = self.split.then(Trace::arrival_time);
        let mut ticks = [0u64; 3];
        let samples = if self.split {
            &mut ticks[..]
        } else {
            &mut ticks[1..2]
        };
        // SAFETY: the worker owns the output set until it returns the packet.
        // The first output signal follows both reset and write. Never wait here.
        let result = unsafe {
            device.get_query_pool_results(
                self.pool,
                self.index,
                samples,
                vk::QueryResultFlags::TYPE_64,
            )
        };
        match result {
            Ok(()) => {
                if let (Some(trace), Some(ready)) = (trace, ready) {
                    trace.generation_gpu(count, ticks, self.period, ready);
                }
                Ok(self.sample([ticks[1], ticks[2]]))
            }
            Err(vk::Result::ERROR_DEVICE_LOST) => Err(vk::Result::ERROR_DEVICE_LOST),
            Err(_) => Ok(None),
        }
    }

    fn sample(self, ticks: [u64; 2]) -> Option<Tick> {
        self.tick(ticks[usize::from(self.split && self.clock != Some(Clock::Real))])
    }

    fn tick(self, tick: u64) -> Option<Tick> {
        self.clock.map(|clock| Tick {
            clock,
            tick,
            period: self.period,
            anchor: self.anchor,
        })
    }
}

pub(super) fn record(
    factory: &Factory,
    handles: &mut Handles,
    sets: usize,
    period: f32,
    clock: Option<Clock>,
    split: bool,
) -> Result<Vec<Stamp>> {
    let d = &factory.device;
    let commands_per_set = 1 + u32::from(clock == Some(Clock::Target));
    let width = Stamp::first_index(0, split) + commands_per_set;
    let queries = vk::QueryPoolCreateInfo::default()
        .query_type(vk::QueryType::TIMESTAMP)
        .query_count(sets as u32 * width);
    let commands =
        vk::CommandPoolCreateInfo::default().queue_family_index(factory.families.generate());
    // SAFETY: live generator device and its timestamp-capable caller family.
    // The generator keeps both pools until the worker and the GPU drain.
    unsafe {
        let pool = handles.queries(d, &queries)?;
        let buffers = handles.commands(d, &commands)?;
        let allocate = vk::CommandBufferAllocateInfo::default()
            .command_pool(buffers)
            .command_buffer_count(sets as u32 * commands_per_set);
        let mut stamps = Vec::with_capacity(sets);
        for (i, commands) in d
            .allocate_command_buffers(&allocate)?
            .chunks_exact(commands_per_set as usize)
            .enumerate()
        {
            // A timeout can retire a packet before the previous submission
            // completes. The next source waits on the previous final signal,
            // ordering all uses of the same query even across caller queues.
            let begin = vk::CommandBufferBeginInfo::default()
                .flags(vk::CommandBufferUsageFlags::SIMULTANEOUS_USE);
            let index = i as u32 * width;
            let first = Stamp::first_index(index, split);
            for (offset, &command) in commands.iter().enumerate() {
                (factory.set_data)(d.handle(), command.as_raw() as *mut _).result()?;
                let query = first + offset as u32;
                d.begin_command_buffer(command, &begin)?;
                d.cmd_reset_query_pool(command, pool, query, 1);
                d.cmd_write_timestamp(command, vk::PipelineStageFlags::BOTTOM_OF_PIPE, pool, query);
                d.end_command_buffer(command)?;
            }
            stamps.push(Stamp {
                command: commands[0],
                last: commands.get(1).copied(),
                anchor: None,
                pool,
                index,
                period,
                clock,
                split,
            });
        }
        Ok(stamps)
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Generated, Generator, Outputs};
    use super::*;
    use std::ffi::c_void;

    #[test]
    fn target_completion_is_bounded_by_its_source_and_observation() {
        let time = Time::from_ns;
        let anchor = Anchor {
            tick: u64::MAX - 2,
            at: time(100),
            deviation: 3,
        };
        // Five ticks at 1.5 ns, rounded up, then the calibration error.
        assert_eq!(anchor.time(2, 1.5, time(100), time(111)), Some(time(111)));
        assert_eq!(anchor.time(2, 1.5, time(100), time(110)), None);
        assert_eq!(anchor.time(2, 1.5, time(109), time(120)), None);
        assert_eq!(anchor.time(anchor.tick - 1, 1., time(100), time(120)), None);
        let bad = Anchor {
            deviation: u64::MAX,
            ..anchor
        };
        assert_eq!(bad.time(2, 1., time(100), time(120)), None);
    }

    #[test]
    fn target_rate_requires_the_matching_final_signal_even_when_g1_is_ready() {
        unsafe extern "system" fn counter(
            _: vk::Device,
            reached: vk::Semaphore,
            out: *mut u64,
        ) -> vk::Result {
            // SAFETY: ash supplies one writable counter.
            unsafe { *out = reached.as_raw() };
            vk::Result::SUCCESS
        }
        unsafe extern "system" fn read(
            _: vk::Device,
            pool: vk::QueryPool,
            index: u32,
            count: u32,
            bytes: usize,
            out: *mut c_void,
            stride: u64,
            flags: vk::QueryResultFlags,
        ) -> vk::Result {
            if pool.is_null() || flags != vk::QueryResultFlags::TYPE_64 {
                return vk::Result::NOT_READY;
            }
            if pool.as_raw() == 2 || stride != 8 || bytes < count as usize * 8 {
                return vk::Result::ERROR_DEVICE_LOST;
            }
            for i in 0..count {
                // SAFETY: ash passed a u64 slice with the checked stride and size.
                unsafe { *out.cast::<u64>().add(i as usize) = 100 * u64::from(index + i) };
            }
            vk::Result::SUCCESS
        }
        // SAFETY: only these two calls are made. Both use mock handles as data.
        let device = unsafe {
            ash::Device::load_with(
                |name| match name.to_bytes() {
                    b"vkGetSemaphoreCounterValue" => counter as *const c_void,
                    b"vkGetQueryPoolResults" => read as *const c_void,
                    _ => std::ptr::null(),
                },
                vk::Device::null(),
            )
        };
        let time = Time::from_ns;
        let start = time(1000);
        let now = time(2000);
        for split in [false, true] {
            for count in 1..=4 {
                let stamp = Stamp {
                    command: vk::CommandBuffer::null(),
                    last: (count > 1).then(vk::CommandBuffer::null),
                    pool: vk::QueryPool::from_raw(1),
                    index: 3,
                    period: 1.,
                    split,
                    clock: Some(Clock::Target),
                    anchor: Some(Anchor {
                        tick: 0,
                        at: start,
                        deviation: 0,
                    }),
                };
                let outputs = Outputs { source: 10, count };
                let first = if split { 1500 } else { 1300 };
                let end = first + u64::from(count > 1) * 100;
                // The first split query is diagnostic only. The game interval
                // must still use the end of the source copy or the end of G1.
                for (clock, expected) in [
                    (Clock::Real, if split { 400 } else { 300 }),
                    (Clock::G1, if split { 500 } else { 300 }),
                ] {
                    let fixed = Stamp {
                        clock: Some(clock),
                        ..stamp
                    };
                    assert_eq!(
                        fixed.read(&device, None, count).unwrap().unwrap().tick,
                        expected
                    );
                }
                let ready = Generated {
                    timeline: vk::Semaphore::null(),
                    stamp: Some(stamp),
                    outputs,
                    images: [vk::Image::null(); 4],
                };
                for (per_image, expected) in [(true, first), (false, end)] {
                    let tick = ready
                        .target_tick(&device, None, per_image)
                        .unwrap()
                        .unwrap();
                    assert_eq!(tick.target_time(start, now), Some(time(expected)));
                }
                let release = outputs.ready().unwrap();
                let mut g = Generator {
                    first_stamp: Some(stamp),
                    rate_source: Some(42),
                    outputs,
                    release,
                    timeline: vk::Semaphore::from_raw(release - 1),
                    ..Generator::default()
                };
                let measured = |g: &Generator, source| g.rate_end(&device, source, start, now);
                assert_eq!(measured(&g, 42), Ok(None));
                g.timeline = vk::Semaphore::from_raw(release);
                assert_eq!(measured(&g, 41), Ok(None));
                assert_eq!(measured(&g, 42), Ok(Some(time(end))));
                if count > 1 {
                    g.first_stamp = Some(Stamp {
                        last: None,
                        ..stamp
                    });
                    assert_eq!(measured(&g, 42), Ok(None));
                }
                g.first_stamp = Some(Stamp {
                    pool: vk::QueryPool::null(),
                    ..stamp
                });
                assert_eq!(measured(&g, 42), Ok(None));
                g.first_stamp = Some(Stamp {
                    pool: vk::QueryPool::from_raw(2),
                    ..stamp
                });
                assert_eq!(measured(&g, 42), Err(vk::Result::ERROR_DEVICE_LOST));
            }
        }
    }

    #[test]
    fn generation_gpu_keeps_the_selected_clock_and_ignores_diagnostic_only_samples() {
        let mut tuning = Tuning::DEFAULT;
        assert!(Clock::select(tuning, 0, 0).is_none());
        let mut stamp = Stamp {
            command: vk::CommandBuffer::null(),
            last: None,
            anchor: None,
            pool: vk::QueryPool::null(),
            index: 0,
            period: 1.,
            split: true,
            clock: Clock::select(tuning, 2, 0),
        };
        assert!(stamp.for_batch(0, true, true).is_none());
        assert!(stamp
            .for_batch(2, false, true)
            .unwrap()
            .sample([7, 9])
            .is_none());
        for capacity in 1..=4 {
            stamp.clock = Clock::select(tuning, capacity, 0);
            assert!(stamp.clock == Some(Clock::G1));
            for split in [false, true] {
                let stamp = Stamp { split, ..stamp }
                    .for_batch(capacity, true, split)
                    .unwrap();
                assert!(stamp.command().is_some());
                assert_eq!(
                    stamp.sample([7, 9]).unwrap().tick,
                    if split { 9 } else { 7 }
                );
            }
        }
        tuning.rules.set(Rule::IntervalSource, 1);
        for capacity in 1..=4 {
            stamp.clock = Clock::select(tuning, capacity, 0);
            assert_eq!(stamp.sample([7, 9]).unwrap().tick, 7);
        }
        let mut steady = Steady::default();
        for (copy, seen) in [(1_000_000, 3_000_000), (13_000_000, 16_000_000)] {
            stamp
                .sample([copy, seen])
                .unwrap()
                .observe(&mut steady, Some(Time::from_ns(seen)));
        }
        assert_eq!(steady.usual(), Some(12_000_000));
        stamp.split = false;
        assert!(stamp.command().is_none());
        assert!(Clock::select(tuning, 1, 160).is_none());
        tuning.cadence_history = 0;
        assert!(Clock::select(tuning, 1, 0).is_none());
    }
}
