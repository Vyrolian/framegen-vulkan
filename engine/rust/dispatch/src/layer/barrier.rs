// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Preserve the queried command spelling and all non-image arguments.
mod pass;
mod pools;
use super::{dispatch_key, Proc, DEVICES, FAILED};
use crate::{contain, layout::Layouts, loader};
use ash::vk::{self, Handle, Result as Status};
use pass::{
    begin_pass, begin_pass2, begin_pass2_khr, create_framebuffer, create_pass, create_pass2,
    create_pass2_khr, create_view, destroy_framebuffer, destroy_pass, destroy_view,
};
use pools::{allocate_buffers, create_pool, destroy_pool, free_buffers};
use std::{mem, slice, sync::Arc};

// Bind the lower pointer and checked wrapper to the same command name.
// Optional commands are exposed only when the downstream lookup succeeded.
macro_rules! commands {
    ($($name:literal => $hook:ident : $ty:ty),+ $(,)?) => {
        pub(super) struct Commands {
            pub(super) layouts: Arc<Layouts>,
            passes: Option<pass::Store>,
            pools: Option<pools::Pools>,
            $($hook: Option<$ty>),+
        }

        impl Commands {
            pub(super) unsafe fn load(device: &loader::Device, private: bool, multiple_families: bool) -> Self {
                Self {
                    layouts: Default::default(),
                    passes: private.then(|| pass::Store::new(device.handle)),
                    pools: (private && multiple_families).then(pools::Pools::default),
                    $($hook: {
                        let name = concat!($name, "\0");
                        // SAFETY: each static command name fixes its signature.
                        unsafe {
                            mem::transmute::<Proc, Option<$ty>>(
                                (device.get_proc)(device.handle, name.as_ptr().cast()))
                        }
                    }),+
                }
            }
        }

        pub(super) fn wrap(name: &[u8], lower: Proc) -> Proc {
            lower?;
            $(if name == $name.as_bytes() { return proc_address!($hook, $ty) })+
            lower
        }
    }
}

commands! {
    "vkCreateCommandPool" => create_pool: vk::PFN_vkCreateCommandPool,
    "vkDestroyCommandPool" => destroy_pool: vk::PFN_vkDestroyCommandPool,
    "vkAllocateCommandBuffers" => allocate_buffers: vk::PFN_vkAllocateCommandBuffers,
    "vkFreeCommandBuffers" => free_buffers: vk::PFN_vkFreeCommandBuffers,
    "vkCreateImageView" => create_view: vk::PFN_vkCreateImageView,
    "vkDestroyImageView" => destroy_view: vk::PFN_vkDestroyImageView,
    "vkCreateFramebuffer" => create_framebuffer: vk::PFN_vkCreateFramebuffer,
    "vkDestroyFramebuffer" => destroy_framebuffer: vk::PFN_vkDestroyFramebuffer,
    "vkCreateRenderPass" => create_pass: vk::PFN_vkCreateRenderPass,
    "vkCreateRenderPass2" => create_pass2: vk::PFN_vkCreateRenderPass2,
    "vkCreateRenderPass2KHR" => create_pass2_khr: vk::PFN_vkCreateRenderPass2,
    "vkDestroyRenderPass" => destroy_pass: vk::PFN_vkDestroyRenderPass,
    "vkCmdBeginRenderPass" => begin_pass: vk::PFN_vkCmdBeginRenderPass,
    "vkCmdBeginRenderPass2" => begin_pass2: vk::PFN_vkCmdBeginRenderPass2,
    "vkCmdBeginRenderPass2KHR" => begin_pass2_khr: vk::PFN_vkCmdBeginRenderPass2,
    "vkBeginCommandBuffer" => begin: vk::PFN_vkBeginCommandBuffer,
    "vkEndCommandBuffer" => end: vk::PFN_vkEndCommandBuffer,
    "vkCmdPipelineBarrier" => pipeline: vk::PFN_vkCmdPipelineBarrier,
    "vkCmdWaitEvents" => wait: vk::PFN_vkCmdWaitEvents,
    "vkCmdPipelineBarrier2" => pipeline2: vk::PFN_vkCmdPipelineBarrier2,
    "vkCmdPipelineBarrier2KHR" => pipeline2_khr: vk::PFN_vkCmdPipelineBarrier2,
    "vkCmdWaitEvents2" => wait2: vk::PFN_vkCmdWaitEvents2,
    "vkCmdWaitEvents2KHR" => wait2_khr: vk::PFN_vkCmdWaitEvents2,
    "vkCmdSetEvent2" => set2: vk::PFN_vkCmdSetEvent2,
    "vkCmdSetEvent2KHR" => set2_khr: vk::PFN_vkCmdSetEvent2,
    "vkTransitionImageLayout" => transition: vk::PFN_vkTransitionImageLayoutEXT,
    "vkTransitionImageLayoutEXT" => transition_ext: vk::PFN_vkTransitionImageLayoutEXT,
}

unsafe fn command(raw: u64, call: impl FnOnce(&Commands) -> Status) -> Status {
    contain(FAILED, || {
        // SAFETY: a command buffer and its device share a dispatch key.
        let Some(device) = DEVICES.get(unsafe { dispatch_key(raw) }) else {
            return FAILED;
        };
        call(&device.barriers)
    })
}

unsafe extern "system" fn begin(
    buffer: vk::CommandBuffer,
    info: *const vk::CommandBufferBeginInfo<'_>,
) -> Status {
    // SAFETY: the original begin description is valid through the call.
    unsafe {
        command(buffer.as_raw(), |state| {
            let _ = state.layouts.finish(buffer, Status::SUCCESS);
            state.begin.map_or(FAILED, |next| next(buffer, info))
        })
    }
}

// A private pass can fail to build even for a valid application recording.
// Keep the selection error internal until this boundary. vkEndCommandBuffer
// cannot report feature or initialization failures.
fn finish_recording(layouts: &Layouts, buffer: vk::CommandBuffer, lower: Status) -> Status {
    let status = layouts.finish(buffer, lower);
    if lower != Status::SUCCESS {
        return lower;
    }
    match status {
        Status::SUCCESS
        | Status::ERROR_OUT_OF_HOST_MEMORY
        | Status::ERROR_OUT_OF_DEVICE_MEMORY
        | Status::ERROR_VALIDATION_FAILED_EXT => status,
        _ => Status::ERROR_UNKNOWN,
    }
}

unsafe extern "system" fn end(buffer: vk::CommandBuffer) -> Status {
    // SAFETY: the caller has exclusive access to this recording buffer.
    unsafe {
        command(buffer.as_raw(), |state| {
            let lower = state.end.map_or(Status::ERROR_UNKNOWN, |next| next(buffer));
            finish_recording(&state.layouts, buffer, lower)
        })
    }
}

unsafe fn legacy<'a>(
    buffer: vk::CommandBuffer,
    count: u32,
    images: *const vk::ImageMemoryBarrier<'a>,
    next: impl Fn(&Commands, *const vk::ImageMemoryBarrier<'a>),
) {
    // SAFETY: nonempty arrays are live throughout this synchronous call.
    unsafe {
        let _ = command(buffer.as_raw(), |state| {
            if count == 0 || !state.layouts.active() {
                next(state, images);
            } else if let Err(error) = state.layouts.barriers_for(
                slice::from_raw_parts(images, count as usize),
                || state.pools.as_ref()?.family(buffer),
                |out| next(state, out.as_ptr()),
            ) {
                state.layouts.fail(buffer, error);
            }
            Status::SUCCESS
        });
    }
}

unsafe extern "system" fn pipeline(
    buffer: vk::CommandBuffer,
    src: vk::PipelineStageFlags,
    dst: vk::PipelineStageFlags,
    flags: vk::DependencyFlags,
    nm: u32,
    memory: *const vk::MemoryBarrier<'_>,
    nb: u32,
    buffers: *const vk::BufferMemoryBarrier<'_>,
    ni: u32,
    images: *const vk::ImageMemoryBarrier<'_>,
) {
    // SAFETY: forward the original masks and all three array lengths.
    unsafe {
        legacy(buffer, ni, images, |state, out| {
            if let Some(next) = state.pipeline {
                next(buffer, src, dst, flags, nm, memory, nb, buffers, ni, out)
            } else {
                state.layouts.fail(buffer, FAILED)
            }
        })
    }
}

unsafe extern "system" fn wait(
    buffer: vk::CommandBuffer,
    count: u32,
    events: *const vk::Event,
    src: vk::PipelineStageFlags,
    dst: vk::PipelineStageFlags,
    nm: u32,
    memory: *const vk::MemoryBarrier<'_>,
    nb: u32,
    buffers: *const vk::BufferMemoryBarrier<'_>,
    ni: u32,
    images: *const vk::ImageMemoryBarrier<'_>,
) {
    // SAFETY: preserve the complete application event list in one call.
    unsafe {
        legacy(buffer, ni, images, |state, out| {
            if let Some(next) = state.wait {
                next(
                    buffer, count, events, src, dst, nm, memory, nb, buffers, ni, out,
                )
            } else {
                state.layouts.fail(buffer, FAILED)
            }
        })
    }
}

unsafe fn sync2(
    buffer: vk::CommandBuffer,
    count: u32,
    infos: *const vk::DependencyInfo<'_>,
    next: impl Fn(&Commands, *const vk::DependencyInfo<'_>),
) {
    // SAFETY: the command owns its arrays for the duration of the callback.
    unsafe {
        let _ = command(buffer.as_raw(), |state| {
            if count == 0 || !state.layouts.active() {
                next(state, infos);
            } else if let Err(error) = state.layouts.dependencies_for(
                slice::from_raw_parts(infos, count as usize),
                || state.pools.as_ref()?.family(buffer),
                |out| next(state, out.as_ptr()),
            ) {
                state.layouts.fail(buffer, error);
            }
            Status::SUCCESS
        });
    }
}

macro_rules! dependency {
    ($name:ident, $n:expr $(, $arg:ident : $ty:ty)*) => {
        unsafe extern "system" fn $name(
            buffer: vk::CommandBuffer, $($arg: $ty,)* infos: *const vk::DependencyInfo<'_>
        ) {
            // SAFETY: all original arguments remain live, including each pNext.
            unsafe {
                sync2(buffer, $n, infos, |state, out| {
                    if let Some(next) = state.$name {
                        next(buffer, $($arg,)* out)
                    } else { state.layouts.fail(buffer, FAILED) }
                })
            }
        }
    }
}
dependency!(pipeline2, 1);
dependency!(pipeline2_khr, 1);
dependency!(set2, 1, event: vk::Event);
dependency!(set2_khr, 1, event: vk::Event);
dependency!(wait2, count, count: u32, events: *const vk::Event);
dependency!(wait2_khr, count, count: u32, events: *const vk::Event);

macro_rules! host {
    ($name:ident) => {
        unsafe extern "system" fn $name(
            device: vk::Device,
            count: u32,
            input: *const vk::HostImageLayoutTransitionInfoEXT<'_>,
        ) -> Status {
            // SAFETY: the input spans the advertised count and is read only.
            unsafe {
                command(device.as_raw(), |state| {
                    let Some(next) = state.$name else {
                        return Status::ERROR_EXTENSION_NOT_PRESENT;
                    };
                    if count == 0 || !state.layouts.active() {
                        return next(device, count, input);
                    }
                    state
                        .layouts
                        .transitions(slice::from_raw_parts(input, count as usize), |out| {
                            next(device, count, out.as_ptr())
                        })
                })
            }
        }
    };
}
host!(transition);
host!(transition_ext);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deferred_failures_use_end_command_buffer_results_once() {
        let layouts = Layouts::default();
        let buffer = vk::CommandBuffer::from_raw(1);
        for error in [Status::ERROR_FEATURE_NOT_PRESENT, FAILED] {
            layouts.fail(buffer, error);
            assert_eq!(
                finish_recording(&layouts, buffer, Status::SUCCESS),
                Status::ERROR_UNKNOWN
            );
            assert_eq!(
                finish_recording(&layouts, buffer, Status::SUCCESS),
                Status::SUCCESS
            );
        }
        for error in [
            Status::ERROR_OUT_OF_HOST_MEMORY,
            Status::ERROR_OUT_OF_DEVICE_MEMORY,
            Status::ERROR_VALIDATION_FAILED_EXT,
        ] {
            layouts.fail(buffer, error);
            assert_eq!(finish_recording(&layouts, buffer, Status::SUCCESS), error);
        }
    }

    #[test]
    fn lower_failure_takes_precedence_and_clears_the_deferred_error() {
        let layouts = Layouts::default();
        let buffer = vk::CommandBuffer::from_raw(2);
        layouts.fail(buffer, Status::ERROR_FEATURE_NOT_PRESENT);
        let lower = Status::ERROR_INVALID_VIDEO_STD_PARAMETERS_KHR;
        assert_eq!(finish_recording(&layouts, buffer, lower), lower);
        assert_eq!(
            finish_recording(&layouts, buffer, Status::SUCCESS),
            Status::SUCCESS
        );
    }
}
