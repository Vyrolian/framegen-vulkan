// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Copy commands refer to a particular slot's timestamp pair. Keep a
//! bounded collection of image pairs in each slot's command pool.
use super::{vk, CopySlot, Factory, Handle, Result, Status};
use std::time::Duration;

#[derive(Default)]
pub(super) struct Cache {
    epoch: u64,
    pairs: Vec<(vk::Image, vk::Image, vk::CommandBuffer)>,
    pub hits: u64,
}

impl Cache {
    fn lookup(&self, from: vk::Image, to: vk::Image) -> Option<vk::CommandBuffer> {
        self.pairs
            .iter()
            .find(|&&(a, b, _)| a == from && b == to)
            .map(|p| p.2)
    }
}

impl CopySlot {
    /// The slot's copy and acquisition fences must both be retired.
    pub(super) unsafe fn transfer_command(
        &mut self,
        owner: &Factory,
        epoch: u64,
        source: vk::Image,
        target: vk::Image,
        record: impl FnOnce(vk::CommandBuffer) -> Result<()>,
    ) -> Result<vk::CommandBuffer> {
        let d = &owner.device;
        let cache = &mut self.cache;
        // SAFETY: the worker owns the pool exclusively. No command in
        // this slot is pending. An exchange change invalidates old handles.
        unsafe {
            if cache.epoch != epoch {
                for &(_, _, cmd) in cache.pairs.iter().skip(1) {
                    d.free_command_buffers(self.commands, &[cmd]);
                }
                cache.pairs.clear();
                d.reset_command_pool(self.commands, vk::CommandPoolResetFlags::empty())?;
                cache.epoch = epoch;
            }
            if let Some(cmd) = cache.lookup(source, target) {
                cache.hits += 1;
                return Ok(cmd);
            }
            cache
                .pairs
                .try_reserve(1)
                .map_err(|_| Status::ERROR_OUT_OF_HOST_MEMORY)?;
            let cmd = if cache.pairs.is_empty() {
                self.command
            } else {
                let info = vk::CommandBufferAllocateInfo::default()
                    .command_pool(self.commands)
                    .command_buffer_count(1);
                let cmd = d.allocate_command_buffers(&info)?[0];
                (owner.set_data)(d.handle(), cmd.as_raw() as *mut _).result()?;
                cmd
            };
            record(cmd)?;
            cache.pairs.push((source, target, cmd));
            Ok(cmd)
        }
    }
}

/// TIMEOUT is the layer giving up between two attempts. Every other error is
/// the driver's own answer, also while the swapchain ends.
pub(super) fn poll(
    mut acquire: impl FnMut() -> Status,
    stopping: impl Fn() -> bool,
    mut pause: impl FnMut(Duration) -> Result<()>,
) -> Status {
    loop {
        match acquire() {
            Status::NOT_READY | Status::TIMEOUT => {
                if stopping() {
                    return Status::TIMEOUT;
                }
                if let Err(error) = pause(Duration::from_micros(250)) {
                    return error;
                }
            }
            result => return result,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn poll_retries_only_unavailable_images_and_stops_between_attempts() {
        let mut tries = [Status::NOT_READY, Status::TIMEOUT, Status::SUBOPTIMAL_KHR].into_iter();
        let mut delays = vec![];
        assert_eq!(
            poll(
                || tries.next().unwrap(),
                || false,
                |delay| {
                    delays.push(delay);
                    Ok(())
                }
            ),
            Status::SUBOPTIMAL_KHR
        );
        assert_eq!(delays, [Duration::from_micros(250); 2]);
        assert_eq!(
            poll(|| Status::TIMEOUT, || true, |_| panic!()),
            Status::TIMEOUT
        );
        // The driver's refusal is not mistaken for giving up.
        assert_eq!(
            poll(|| Status::ERROR_OUT_OF_DATE_KHR, || true, |_| panic!()),
            Status::ERROR_OUT_OF_DATE_KHR
        );
        assert_eq!(
            poll(|| Status::ERROR_DEVICE_LOST, || false, |_| panic!()),
            Status::ERROR_DEVICE_LOST
        );
        let lost = |_| Err(Status::ERROR_DEVICE_LOST);
        assert_eq!(
            poll(|| Status::NOT_READY, || false, lost),
            Status::ERROR_DEVICE_LOST
        );
    }
}
