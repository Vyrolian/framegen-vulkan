// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! One timestamp per output set. The first generated image can be ready
//! before the worker has finished presenting the preceding real frame.
use super::{vk, Factory, Handle, Handles, Result};

#[derive(Clone, Copy)]
pub(super) struct Stamp {
    pub command: vk::CommandBuffer,
    pool: vk::QueryPool,
    index: u32,
    period: f32,
}

impl Stamp {
    pub fn read(self, device: &ash::Device) -> Result<Option<(u64, f32)>> {
        let mut tick = [0u64];
        // SAFETY: the worker owns the output set until it returns the packet.
        // The first output signal follows both reset and write. Never wait here.
        let result = unsafe {
            device.get_query_pool_results(
                self.pool,
                self.index,
                &mut tick,
                vk::QueryResultFlags::TYPE_64,
            )
        };
        match result {
            Ok(()) => Ok(Some((tick[0], self.period))),
            Err(vk::Result::ERROR_DEVICE_LOST) => Err(vk::Result::ERROR_DEVICE_LOST),
            Err(_) => Ok(None),
        }
    }
}

pub(super) fn record(
    factory: &Factory,
    handles: &mut Handles,
    sets: usize,
    period: f32,
) -> Result<Vec<Stamp>> {
    let d = &factory.device;
    let queries = vk::QueryPoolCreateInfo::default()
        .query_type(vk::QueryType::TIMESTAMP)
        .query_count(sets as u32);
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
            let index = i as u32;
            d.begin_command_buffer(command, &begin)?;
            d.cmd_reset_query_pool(command, pool, index, 1);
            d.cmd_write_timestamp(command, vk::PipelineStageFlags::BOTTOM_OF_PIPE, pool, index);
            d.end_command_buffer(command)?;
            stamps.push(Stamp {
                command,
                pool,
                index,
                period,
            });
        }
        Ok(stamps)
    }
}
