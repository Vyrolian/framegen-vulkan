// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! Each set owns a timestamp for its interval clock. A GPU trace takes
//! both timestamps, even when neither is used for pacing.
use super::{vk, Factory, Handle, Handles, Result, Trace};
use fgvk_policy::{
    steady::Steady,
    tuning::{Rule, Tuning},
    Time,
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Clock {
    Real,
    G1,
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

pub(in crate::layer::swapchain::direct) struct Tick {
    clock: Clock,
    tick: u64,
    period: f32,
}

impl Tick {
    pub fn observe(self, steady: &mut Steady, seen: Option<Time>) {
        // The worker observes generation. It cannot date the source copy.
        let host = match self.clock {
            Clock::G1 => seen,
            Clock::Real => None,
        };
        steady.first_tick(self.tick, self.period, host);
    }
}

#[derive(Clone, Copy)]
pub(super) struct Stamp {
    command: vk::CommandBuffer,
    pool: vk::QueryPool,
    index: u32,
    period: f32,
    pub split: bool,
    pub clock: Option<Clock>,
}

impl Stamp {
    pub fn for_batch(mut self, count: usize, eligible: bool, trace: bool) -> Option<Self> {
        if !eligible {
            self.clock = None;
        }
        (count > 0 && (self.clock.is_some() || self.split && trace)).then_some(self)
    }

    pub fn command(self) -> Option<vk::CommandBuffer> {
        (self.split || self.clock == Some(Clock::G1)).then_some(self.command)
    }

    pub fn copied(self, device: &ash::Device, cmd: vk::CommandBuffer) {
        if !self.split && self.clock != Some(Clock::Real) {
            return;
        }
        // SAFETY: this source owns the set. Its previous release orders reuse.
        unsafe {
            device.cmd_reset_query_pool(cmd, self.pool, self.index, 1);
            device.cmd_write_timestamp(
                cmd,
                vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                self.pool,
                self.index,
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
        let mut ticks = [0u64; 2];
        let samples = if self.split {
            &mut ticks[..]
        } else {
            &mut ticks[..1]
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
                Ok(self.sample(ticks))
            }
            Err(vk::Result::ERROR_DEVICE_LOST) => Err(vk::Result::ERROR_DEVICE_LOST),
            Err(_) => Ok(None),
        }
    }

    fn sample(self, ticks: [u64; 2]) -> Option<Tick> {
        self.clock.map(|clock| Tick {
            clock,
            tick: ticks[usize::from(self.split && clock == Clock::G1)],
            period: self.period,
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
    let width = 1 + u32::from(split);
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
            .command_buffer_count(sets as u32);
        let mut stamps = Vec::with_capacity(sets);
        for (i, command) in d
            .allocate_command_buffers(&allocate)?
            .into_iter()
            .enumerate()
        {
            (factory.set_data)(d.handle(), command.as_raw() as *mut _).result()?;
            // A timeout can retire a packet before the previous submission
            // completes. The next source waits on the previous final signal,
            // ordering all uses of the same query even across caller queues.
            let begin = vk::CommandBufferBeginInfo::default()
                .flags(vk::CommandBufferUsageFlags::SIMULTANEOUS_USE);
            let index = i as u32 * width;
            let first = index + u32::from(split);
            d.begin_command_buffer(command, &begin)?;
            d.cmd_reset_query_pool(command, pool, first, 1);
            d.cmd_write_timestamp(command, vk::PipelineStageFlags::BOTTOM_OF_PIPE, pool, first);
            d.end_command_buffer(command)?;
            stamps.push(Stamp {
                command,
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
    use super::*;

    #[test]
    fn generation_gpu_keeps_the_selected_clock_and_ignores_diagnostic_only_samples() {
        let mut tuning = Tuning::DEFAULT;
        assert!(Clock::select(tuning, 0, 0).is_none());
        let mut stamp = Stamp {
            command: vk::CommandBuffer::null(),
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
