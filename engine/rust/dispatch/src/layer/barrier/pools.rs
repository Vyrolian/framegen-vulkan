// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! Identify the recording half of an application's queue ownership transfer.
//! Only a cross-family barrier on a shared game image needs a lookup.
use super::{command, vk, Handle, Status, FAILED};
use crate::layer::Alloc;
use std::{collections::HashMap, slice, sync::RwLock};

const OOM: Status = Status::ERROR_OUT_OF_HOST_MEMORY;

#[derive(Default)]
struct Map {
    families: HashMap<vk::CommandPool, u32>,
    buffers: HashMap<vk::CommandBuffer, vk::CommandPool>,
}

#[derive(Default)]
pub(super) struct Pools(RwLock<Map>);

impl Pools {
    pub(super) fn family(&self, buffer: vk::CommandBuffer) -> Option<u32> {
        let map = self.0.read().ok()?;
        map.families.get(map.buffers.get(&buffer)?).copied()
    }

    fn remove(&self, pool: vk::CommandPool) {
        let mut map = self.0.write().unwrap_or_else(|e| e.into_inner());
        if map.families.remove(&pool).is_some() {
            map.buffers.retain(|_, owner| *owner != pool);
        }
    }
}

#[test]
fn destroying_a_pool_forgets_its_buffers_before_handle_reuse() {
    let pools = Pools::default();
    let pool = vk::CommandPool::from_raw(1);
    let buffer = vk::CommandBuffer::from_raw(2);
    {
        let mut map = pools.0.write().unwrap();
        map.families.insert(pool, 1);
        map.buffers.insert(buffer, pool);
    }
    assert_eq!(pools.family(buffer), Some(1));
    pools.remove(pool);
    pools.0.write().unwrap().families.insert(pool, 0);
    assert_eq!(pools.family(buffer), None);
}

pub(super) unsafe extern "system" fn create_pool(
    device: vk::Device,
    info: *const vk::CommandPoolCreateInfo<'_>,
    alloc: Alloc<'_>,
    output: *mut vk::CommandPool,
) -> Status {
    // SAFETY: forward the original arguments. Read the new handle only on success.
    unsafe {
        command(device.as_raw(), |state| {
            let Some(create) = state.create_pool else {
                return FAILED;
            };
            let Some(pools) = &state.pools else {
                return create(device, info, alloc, output);
            };
            let Some(destroy) = state.destroy_pool else {
                return FAILED;
            };
            let status = create(device, info, alloc, output);
            if status == Status::SUCCESS {
                let mut map = pools.0.write().unwrap_or_else(|e| e.into_inner());
                if map.families.try_reserve(1).is_err() {
                    drop(map);
                    destroy(device, *output, alloc);
                    return OOM;
                }
                map.families.insert(*output, (*info).queue_family_index);
            }
            status
        })
    }
}

pub(super) unsafe extern "system" fn destroy_pool(
    device: vk::Device,
    pool: vk::CommandPool,
    alloc: Alloc<'_>,
) {
    // SAFETY: the application has exclusive access to this pool and its buffers.
    unsafe {
        let _ = command(device.as_raw(), |state| {
            if let Some(pools) = &state.pools {
                pools.remove(pool);
            }
            if let Some(destroy) = state.destroy_pool {
                destroy(device, pool, alloc);
            }
            Status::SUCCESS
        });
    }
}

pub(super) unsafe extern "system" fn allocate_buffers(
    device: vk::Device,
    info: *const vk::CommandBufferAllocateInfo<'_>,
    output: *mut vk::CommandBuffer,
) -> Status {
    // SAFETY: the application provides space for the declared count. Roll back
    // with the original pool before publishing any handle on allocation failure.
    unsafe {
        command(device.as_raw(), |state| {
            let Some(allocate) = state.allocate_buffers else {
                return FAILED;
            };
            let Some(pools) = &state.pools else {
                return allocate(device, info, output);
            };
            let Some(free) = state.free_buffers else {
                return FAILED;
            };
            let status = allocate(device, info, output);
            if status == Status::SUCCESS {
                let pool = (*info).command_pool;
                let count = (*info).command_buffer_count;
                let mut map = pools.0.write().unwrap_or_else(|e| e.into_inner());
                if map.buffers.try_reserve(count as usize).is_err() {
                    drop(map);
                    free(device, pool, count, output);
                    output.write_bytes(0, count as usize);
                    return OOM;
                }
                for &buffer in slice::from_raw_parts(output, count as usize) {
                    map.buffers.insert(buffer, pool);
                }
            }
            status
        })
    }
}

pub(super) unsafe extern "system" fn free_buffers(
    device: vk::Device,
    pool: vk::CommandPool,
    count: u32,
    buffers: *const vk::CommandBuffer,
) {
    // SAFETY: read the live array before forwarding the free to the driver.
    unsafe {
        let _ = command(device.as_raw(), |state| {
            if let Some(pools) = &state.pools {
                let mut map = pools.0.write().unwrap_or_else(|e| e.into_inner());
                for i in 0..count {
                    map.buffers.remove(&*buffers.add(i as usize));
                }
            }
            if let Some(free) = state.free_buffers {
                free(device, pool, count, buffers);
            }
            Status::SUCCESS
        });
    }
}
