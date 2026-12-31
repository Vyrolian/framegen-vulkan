// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
use crate::registry::{Entry, Registry};
use ash::vk::{self, Result as Status};
use std::{cell::Cell, ffi::c_void, ptr, slice};

const PRESENT_TIMING_QUEUE_FULL: Status = Status::from_raw(-1_000_208_000);

/// Entry points for the device that owns the presenting queue.
pub struct Lower {
    pub present: vk::PFN_vkQueuePresentKHR,
    pub submit: vk::PFN_vkQueueSubmit,
}

/// Caller-owned metadata. The transport may only keep an owned copy.
pub struct Managed<'a> {
    pub queue: vk::Queue,
    pub swapchain: vk::SwapchainKHR,
    pub image: u32,
    pub waits: &'a [vk::Semaphore],
    pub chain: *const c_void,
    handoff: &'a Cell<bool>,
    consumed: &'a Cell<bool>,
}

impl Managed<'_> {
    /// Consume the call when responsibility for its application chain passes
    /// to the lower presentation, internal-image path or worker.
    ///
    /// ```compile_fail
    /// fn duplicate(call: fgvk_dispatch::present::Managed<'_>) {
    ///     call.hand_off();
    ///     call.hand_off();
    /// }
    /// ```
    pub fn hand_off(self) {
        self.consumed.set(true);
        self.handoff.set(true);
    }

    /// Once the source submission has consumed the waits, an empty submission
    /// on the same queue covers everything owned by the application.
    ///
    /// # Safety
    /// The caller owns the queue and supplies its downstream submit command
    /// and a null or idle, unsignaled application fence from this device.
    pub unsafe fn signal_source(
        self,
        submit: vk::PFN_vkQueueSubmit,
        fence: vk::Fence,
    ) -> Result<(), Status> {
        if fence != vk::Fence::null() {
            // SAFETY: the source precedes this signal on the same queue.
            crate::transport::retry_allocation(|| unsafe {
                submit(self.queue, 0, ptr::null(), fence)
            })
            .result()?;
        }
        self.hand_off();
        Ok(())
    }

    /// An accepted submission waits on the application's semaphores. The
    /// call can no longer fail without having affected them.
    pub fn consume_waits(&self) {
        self.consumed.set(true);
    }
}

/// A failed present must leave its semaphores unaffected, unless it reports
/// one of the errors under which the waits still execute, or device loss.
/// Out of date also asks for the recreation that a failed output needs.
fn after_waits(status: Status) -> Status {
    match status {
        Status::SUCCESS
        | Status::SUBOPTIMAL_KHR
        | Status::ERROR_OUT_OF_DATE_KHR
        | Status::ERROR_SURFACE_LOST_KHR
        | Status::ERROR_FULL_SCREEN_EXCLUSIVE_MODE_LOST_EXT
        | Status::ERROR_DEVICE_LOST => status,
        other if other == PRESENT_TIMING_QUEUE_FULL => status,
        _ => Status::ERROR_OUT_OF_DATE_KHR,
    }
}

/// # Safety
/// `info` must be null or point to a valid VkPresentInfoKHR for the entire
/// call. All non-null arrays must span their advertised counts and pResults
/// must be exclusively writable. The pNext chain must be valid and acyclic.
/// The caller holds queue access and supplies valid lower device functions,
/// a stable mapping for this call and a transport that honors fence ownership.
pub unsafe fn dispatch<T>(
    queue: vk::Queue,
    info: *const vk::PresentInfoKHR<'_>,
    lower: &Lower,
    registry: &Registry<T>,
    managed: impl FnOnce(&mut T, Managed<'_>) -> Status,
) -> Status {
    crate::contain(Status::ERROR_UNKNOWN, || {
        // SAFETY: supplied by the dispatch caller. Null inputs fail closed.
        let Some(info) = (unsafe { info.as_ref() }) else {
            return Status::ERROR_INITIALIZATION_FAILED;
        };
        let count = info.swapchain_count as usize;
        if info.s_type != vk::StructureType::PRESENT_INFO_KHR
            || count == 0
            || info.p_swapchains.is_null()
            || info.p_image_indices.is_null()
            || (info.wait_semaphore_count != 0 && info.p_wait_semaphores.is_null())
        {
            return Status::ERROR_INITIALIZATION_FAILED;
        }
        // SAFETY: count and pointers checked above, storage borrowed for this call.
        let handles = unsafe { slice::from_raw_parts(info.p_swapchains, count) };
        let first = registry.find(handles[0]);
        if count > 1
            && (matches!(first, Some(Entry::Managed(_)))
                || handles[1..]
                    .iter()
                    .any(|&s| matches!(registry.find(s), Some(Entry::Managed(_)))))
        {
            // SAFETY: all application arrays and extension nodes remain valid.
            let fences = unsafe { fences(info) };
            let mut result = Status::ERROR_UNKNOWN;
            for (index, &handle) in handles.iter().enumerate() {
                if registry.find(handle).is_some() {
                    // SAFETY: this rejected batch has not consumed any fences.
                    let sent = unsafe { signal(lower, queue, fences.get(index).copied()) };
                    if sent == Status::ERROR_DEVICE_LOST {
                        result = sent;
                        break;
                    }
                }
            }
            if !info.p_results.is_null() {
                for index in 0..count {
                    // SAFETY: the caller provided one writable result per handle.
                    unsafe { info.p_results.add(index).write(result) };
                }
            }
            return result;
        }
        match first {
            None => Status::ERROR_INITIALIZATION_FAILED,
            // SAFETY: preserve the exact application batch for the next layer.
            Some(Entry::Native) => unsafe { (lower.present)(queue, info) },
            Some(Entry::Managed(context)) => {
                let handoff = Cell::new(false);
                let consumed = Cell::new(false);
                let waits = if info.wait_semaphore_count == 0 {
                    &[][..]
                } else {
                    // SAFETY: the caller supplies all nonempty input arrays.
                    unsafe {
                        slice::from_raw_parts(
                            info.p_wait_semaphores,
                            info.wait_semaphore_count as usize,
                        )
                    }
                };
                let call = Managed {
                    queue,
                    swapchain: handles[0],
                    // SAFETY: this path has exactly one input index.
                    image: unsafe { *info.p_image_indices },
                    waits,
                    chain: info.p_next,
                    handoff: &handoff,
                    consumed: &consumed,
                };
                let mut result = crate::contain(Status::ERROR_UNKNOWN, || {
                    context
                        .with(|state| managed(state, call))
                        .unwrap_or(Status::ERROR_INITIALIZATION_FAILED)
                });
                if consumed.get() {
                    result = after_waits(result);
                }
                if !handoff.get() && result != Status::ERROR_DEVICE_LOST {
                    // SAFETY: the transport did not take the application fence.
                    let sent = unsafe { signal(lower, queue, fences(info).first().copied()) };
                    if sent == Status::ERROR_DEVICE_LOST {
                        result = sent;
                    }
                }
                if !info.p_results.is_null() {
                    // SAFETY: the caller provided one writable result.
                    unsafe { info.p_results.write(result) };
                }
                result
            }
        }
    })
}

unsafe fn signal(lower: &Lower, queue: vk::Queue, fence: Option<vk::Fence>) -> Status {
    if let Some(fence) = fence.filter(|&f| f != vk::Fence::null()) {
        // SAFETY: the owner did not forward the fence. Submit no waits or commands.
        crate::transport::retry_allocation(|| unsafe {
            (lower.submit)(queue, 0, ptr::null(), fence)
        })
    } else {
        Status::SUCCESS
    }
}

unsafe fn fences<'a>(info: &'a vk::PresentInfoKHR<'_>) -> &'a [vk::Fence] {
    let mut node = info.p_next.cast::<vk::BaseInStructure<'_>>();
    while !node.is_null() {
        // SAFETY: read the common header fields only, without creating a
        // typed reference to the unknown extension payload.
        let kind = unsafe { ptr::addr_of!((*node).s_type).read() };
        if kind == vk::StructureType::SWAPCHAIN_PRESENT_FENCE_INFO_EXT {
            // SAFETY: the tag identifies the concrete fence extension.
            let data = unsafe { &*node.cast::<vk::SwapchainPresentFenceInfoEXT<'_>>() };
            if data.p_fences.is_null() || data.swapchain_count == 0 {
                return &[];
            }
            // SAFETY: array lifetime is bounded by the input description.
            return unsafe { slice::from_raw_parts(data.p_fences, data.swapchain_count as usize) };
        }
        // SAFETY: this is a valid, finite chain supplied by the application.
        node = unsafe { ptr::addr_of!((*node).p_next).read() };
    }
    &[]
}
