// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Select compatible render passes only when the actual attachments require it.
mod description;
mod store;

use super::{command, FAILED};
use crate::layer::Alloc;
use ash::vk::{self, Handle, Result as Status};
use description::Description;
use std::{ffi::c_void, ptr, slice, sync::Arc};
pub(super) use store::Store;
use store::{Indices, Pass};

type Result<T> = std::result::Result<T, Status>;
const OOM: Status = Status::ERROR_OUT_OF_HOST_MEMORY;

// SAFETY: callers supply a Vulkan array live for the borrow. A zero count
// allows a null or ignored pointer.
unsafe fn array<'a, T>(data: *const T, count: u32) -> &'a [T] {
    if count == 0 {
        &[]
    } else {
        // SAFETY: a nonempty array has count readable elements.
        unsafe { slice::from_raw_parts(data, count as usize) }
    }
}

unsafe fn attachments<'a>(chain: *const c_void) -> Option<&'a [vk::ImageView]> {
    let mut node = chain.cast::<vk::BaseInStructure<'_>>();
    // SAFETY: the application's begin chain lives through the synchronous call.
    unsafe {
        while let Some(header) = node.as_ref() {
            if header.s_type == vk::StructureType::RENDER_PASS_ATTACHMENT_BEGIN_INFO {
                let info = &*node.cast::<vk::RenderPassAttachmentBeginInfo<'_>>();
                return Some(array(info.p_attachments, info.attachment_count));
            }
            node = header.p_next;
        }
    }
    None
}

// A failed lower call owns its output slot. A successful but unpublished
// handle must be destroyed with the application's original allocator.
macro_rules! create {
    ($hook:ident, $destroy:ident, $info:ident, $handle:ident, $map:ident,
     |$state:ident, $store:ident, $input:ident, $lower:ident| $metadata:expr) => {
        pub(super) unsafe extern "system" fn $hook(
            device: vk::Device,
            info: *const vk::$info<'_>,
            alloc: Alloc<'_>,
            output: *mut vk::$handle,
        ) -> Status {
            // SAFETY: the original inputs are live and output is writable. All
            // tracking values are owned before returning to the application.
            unsafe {
                command(device.as_raw(), |$state| {
                    let Some($lower) = $state.$hook else {
                        return FAILED;
                    };
                    let Some($store) = &$state.passes else {
                        return $lower(device, info, alloc, output);
                    };
                    let $input = &*info;
                    let metadata = match (|| -> Result<_> { $metadata })() {
                        Ok(Some(value)) => value,
                        Ok(None) => return $lower(device, info, alloc, output),
                        Err(error) => return error,
                    };
                    let Some(destroy) = $state.$destroy else {
                        return FAILED;
                    };
                    let status = $lower(device, info, alloc, output);
                    if status != Status::SUCCESS {
                        return status;
                    }
                    let published = $store.write(|objects| objects.$map.add(*output, metadata));
                    if let Err(error) = published {
                        destroy(device, *output, alloc);
                        return error;
                    }
                    status
                })
            }
        }
    };
}

// The private source can have additional usage. Imageless framebuffers
// require inherited view usage to match the original application declaration.
unsafe fn inherit_usage(info: &vk::ImageViewCreateInfo<'_>, usage: vk::ImageUsageFlags) -> bool {
    if usage.is_empty() || usage.contains(vk::ImageUsageFlags::TRANSFER_SRC) {
        return false;
    }
    // VK_KHR_extended_flags postdates ash 0.38.
    const USAGE2: vk::StructureType = vk::StructureType::from_raw(1_000_668_003);
    let mut node = info.p_next.cast::<vk::BaseInStructure<'_>>();
    // SAFETY: the caller supplies a live, acyclic Vulkan chain.
    unsafe {
        while let Some(header) = node.as_ref() {
            if matches!(
                header.s_type,
                vk::StructureType::IMAGE_VIEW_USAGE_CREATE_INFO | USAGE2
            ) {
                return false;
            }
            node = header.p_next;
        }
    }
    true
}

pub(super) unsafe extern "system" fn create_view(
    device: vk::Device,
    info: *const vk::ImageViewCreateInfo<'_>,
    alloc: Alloc<'_>,
    output: *mut vk::ImageView,
) -> Status {
    // SAFETY: the descriptor, usage override and allocator remain live during
    // the synchronous lower create. Record only successfully published views.
    unsafe {
        command(device.as_raw(), |state| {
            let Some(next) = state.create_view else {
                return FAILED;
            };
            let Some(store) = &state.passes else {
                return next(device, info, alloc, output);
            };
            let usage = match state.layouts.usage((*info).image) {
                Ok(None) => return next(device, info, alloc, output),
                Ok(Some(usage)) => usage,
                Err(error) => return error,
            };
            let Some(destroy) = state.destroy_view else {
                return FAILED;
            };
            let status = if inherit_usage(&*info, usage) {
                let mut inherited = vk::ImageViewUsageCreateInfo::default().usage(usage);
                let private = (*info).push_next(&mut inherited);
                next(device, &private, alloc, output)
            } else {
                next(device, info, alloc, output)
            };
            if status == Status::SUCCESS {
                if let Err(error) = store.write(|objects| objects.views.add(*output, ())) {
                    destroy(device, *output, alloc);
                    return error;
                }
            }
            status
        })
    }
}

create!(
    create_framebuffer,
    destroy_framebuffer,
    FramebufferCreateInfo,
    Framebuffer,
    frames,
    |state, store, info, _next| {
        if !state.layouts.active() || info.flags.contains(vk::FramebufferCreateFlags::IMAGELESS) {
            return Ok(None);
        }
        store.frame(array(info.p_attachments, info.attachment_count))
    }
);

macro_rules! render_pass {
    ($hook:ident, $info:ident, $copy:ident) => {
        create!(
            $hook,
            destroy_pass,
            $info,
            RenderPass,
            passes,
            |_state, _store, info, next| {
                let mut indices = Indices::default();
                for (index, a) in array(info.p_attachments, info.attachment_count)
                    .iter()
                    .enumerate()
                {
                    if a.initial_layout == vk::ImageLayout::PRESENT_SRC_KHR
                        || a.final_layout == vk::ImageLayout::PRESENT_SRC_KHR
                    {
                        indices.push(index as u32)?;
                    }
                }
                if indices.is_empty() {
                    return Ok(None);
                }
                // Even an unknown extension can be used with native attachments.
                let description = match Description::$copy(info, next) {
                    Err(Status::ERROR_FEATURE_NOT_PRESENT) => None,
                    Err(error) => return Err(error),
                    Ok(value) => Some(value),
                };
                Ok(Some(Arc::new(Pass::new(indices, description))))
            }
        );
    };
}
render_pass!(create_pass, RenderPassCreateInfo, legacy);
render_pass!(create_pass2, RenderPassCreateInfo2, modern);
render_pass!(create_pass2_khr, RenderPassCreateInfo2, modern);

macro_rules! destroy {
    ($hook:ident, $handle:ident, $map:ident) => {
        pub(super) unsafe extern "system" fn $hook(
            device: vk::Device,
            handle: vk::$handle,
            alloc: Alloc<'_>,
        ) {
            // SAFETY: destruction is synchronized with use of this object.
            // Drop owned variants after releasing the table lock.
            unsafe {
                let _ = command(device.as_raw(), |state| {
                    if let Some(store) = &state.passes {
                        let _removed = store.remove(|objects| objects.$map.remove(handle));
                    }
                    if let Some(next) = state.$hook {
                        next(device, handle, alloc);
                    }
                    Status::SUCCESS
                });
            }
        }
    };
}
destroy!(destroy_view, ImageView, views);
destroy!(destroy_framebuffer, Framebuffer, frames);
destroy!(destroy_pass, RenderPass, passes);

macro_rules! begin {
    ($hook:ident, $contents:ty) => {
        pub(super) unsafe extern "system" fn $hook(
            buffer: vk::CommandBuffer,
            info: *const vk::RenderPassBeginInfo<'_>,
            contents: $contents,
        ) {
            // SAFETY: both the caller's begin description and any substitution
            // are borrowed only for this command. Always pair a begin with end.
            unsafe {
                let _ = command(buffer.as_raw(), |state| {
                    let Some(next) = state.$hook else {
                        state.layouts.fail(buffer, FAILED);
                        return FAILED;
                    };
                    let mut adjusted;
                    let mut input = info;
                    if let (Some(store), Some(destroy)) = (&state.passes, state.destroy_pass) {
                        if state.layouts.active() {
                            match store.select(&*info, destroy) {
                                Ok(Some(pass)) => {
                                    adjusted = *info;
                                    adjusted.render_pass = pass;
                                    input = ptr::from_ref(&adjusted);
                                }
                                Ok(None) => (),
                                Err(error) => state.layouts.fail(buffer, error),
                            }
                        }
                    }
                    next(buffer, input, contents);
                    Status::SUCCESS
                });
            }
        }
    };
}
begin!(begin_pass, vk::SubpassContents);
begin!(begin_pass2, *const vk::SubpassBeginInfo<'_>);
begin!(begin_pass2_khr, *const vk::SubpassBeginInfo<'_>);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::Layouts;

    #[test]
    fn private_view_usage_follows_registration_and_never_overrides_a_caller() {
        let layouts = Arc::new(Layouts::default());
        let image = vk::Image::from_raw(13);
        let usage = vk::ImageUsageFlags::COLOR_ATTACHMENT;
        assert_eq!(layouts.usage(image), Ok(None));
        let registration = layouts.track_with_usage(&[image], usage, false).unwrap();
        assert_eq!(layouts.usage(image), Ok(Some(usage)));
        let input = vk::ImageViewCreateInfo::default().image(image);
        let mut override_usage = vk::ImageViewUsageCreateInfo::default().usage(usage);
        // SAFETY: the only chain used below is the live caller-owned override.
        unsafe {
            assert!(inherit_usage(&input, usage));
            assert!(!inherit_usage(
                &input,
                usage | vk::ImageUsageFlags::TRANSFER_SRC
            ));
            assert!(!inherit_usage(&input.push_next(&mut override_usage), usage));
        }
        drop(registration);
        assert_eq!(layouts.usage(image), Ok(None));
    }
}
