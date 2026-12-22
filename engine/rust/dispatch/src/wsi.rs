// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Application WSI entry points for one device. Keep the image pin independent
//! of the mutable context so a lower wait can wake an internal acquire.
use crate::{
    acquire::{self, Deferred},
    registry::{Entry, Registry},
    transport::Pool,
};
use ash::vk::{self, Result as Status};
use std::{
    ptr, slice,
    sync::Arc,
    time::{Duration, Instant},
};

const FAILED: Status = Status::ERROR_INITIALIZATION_FAILED;
const MISSING: Status = Status::ERROR_EXTENSION_NOT_PRESENT;
const INVALID: Status = Status::ERROR_VALIDATION_FAILED_EXT;

pub struct Images {
    pool: Arc<Pool>,
    handles: Box<[vk::Image]>,
}

impl Images {
    pub fn new(pool: &Arc<Pool>, handles: Box<[vk::Image]>) -> Result<Arc<Self>, Status> {
        if handles.len() != pool.count() as usize
            || handles
                .iter()
                .enumerate()
                .any(|(i, h)| *h == vk::Image::null() || handles[..i].contains(h))
        {
            return Err(INVALID);
        }
        Ok(Arc::new(Self {
            pool: Arc::clone(pool),
            handles,
        }))
    }
}

pub struct Device<'a, T> {
    pub handle: vk::Device,
    pub live: &'a Registry<T>,
}

impl<T> Device<'_, T> {
    /// # Safety
    /// Supply valid Vulkan call arguments and the next layer's device command,
    /// if present. The application exclusively owns the output storage.
    pub unsafe fn enumerate(
        &self,
        handle: vk::SwapchainKHR,
        count: *mut u32,
        output: *mut vk::Image,
        lower: Option<vk::PFN_vkGetSwapchainImagesKHR>,
    ) -> Status {
        crate::contain(Status::ERROR_UNKNOWN, || {
            if count.is_null() {
                return FAILED;
            }
            let entry = self.live.find(handle);
            let Some(images) = internal(&entry) else {
                // SAFETY: preserve the application's original pointers.
                return lower.map_or(MISSING, |f| unsafe {
                    f(self.handle, handle, count, output)
                });
            };
            let size = images.pool.count();
            // SAFETY: count is writable. Read its input only for an array
            // query and write no more than the advertised capacity.
            unsafe {
                if output.is_null() {
                    count.write(size);
                    return Status::SUCCESS;
                }
                let n = size.min(count.read());
                ptr::copy_nonoverlapping(images.handles.as_ptr(), output, n as usize);
                count.write(n);
                if n < size {
                    Status::INCOMPLETE
                } else {
                    Status::SUCCESS
                }
            }
        })
    }

    /// # Safety
    /// All released images must be idle and the indices readable for this call.
    /// Supply the lower command matching the application's KHR or EXT spelling.
    /// The two commands share the EXT ABI in these bindings.
    pub unsafe fn release(
        &self,
        info: *const vk::ReleaseSwapchainImagesInfoEXT<'_>,
        lower: Option<vk::PFN_vkReleaseSwapchainImagesEXT>,
    ) -> Status {
        crate::contain(Status::ERROR_UNKNOWN, || {
            // SAFETY: the input, if present, is borrowed only for this call.
            let Some(request) = (unsafe { info.as_ref() }) else {
                return FAILED;
            };
            let entry = self.live.find(request.swapchain);
            let Some(images) = internal(&entry) else {
                // SAFETY: forward to the requested spelling without copying.
                return lower.map_or(MISSING, |f| unsafe { f(self.handle, info) });
            };
            if request.image_index_count == 0
                || request.image_index_count > images.pool.count()
                || request.p_image_indices.is_null()
            {
                return INVALID;
            }
            // SAFETY: the input array is non-null, bounded and live.
            let indices = unsafe {
                slice::from_raw_parts(request.p_image_indices, request.image_index_count as usize)
            };
            images.pool.release(indices)
        })
    }

    /// Run a lower command that names this swapchain apart from the worker's.
    pub fn exclusive<R>(&self, handle: vk::SwapchainKHR, call: impl FnOnce() -> R) -> R {
        match internal(&self.live.find(handle)) {
            Some(images) => images.pool.swapchain().with(call),
            None => call(),
        }
    }

    pub fn present_wait(&self, handle: vk::SwapchainKHR, wait: impl FnOnce() -> Status) -> Status {
        crate::contain(Status::ERROR_UNKNOWN, || {
            let entry = self.live.find(handle);
            let status = wait();
            if matches!(
                status,
                Status::ERROR_OUT_OF_DATE_KHR
                    | Status::ERROR_SURFACE_LOST_KHR
                    | Status::ERROR_FULL_SCREEN_EXCLUSIVE_MODE_LOST_EXT
            ) {
                if let Some(images) = internal(&entry) {
                    images.pool.report(status);
                }
            }
            status
        })
    }
}

fn internal<T>(entry: &Option<Entry<T>>) -> Option<&Images> {
    match entry {
        Some(Entry::Managed(context)) => context.images(),
        _ => None,
    }
}

pub trait Application: Deferred {
    fn retired(&self) -> bool;
    /// Remaining time to the release gate, if active.
    fn release_in_ns(&mut self) -> Option<u64>;
    fn released(&mut self, held_ns: u64, expired: bool);
    fn observe_internal_acquire(&mut self);
}

fn hold(owner: &mut impl Application, timeout: u64) -> Result<u64, Status> {
    let Some(remaining) = owner.release_in_ns() else {
        return Ok(timeout);
    };
    let limit = if timeout >= 3_600_000_000_000 {
        u64::MAX
    } else {
        timeout
    };
    let wait = remaining.min(limit);
    let expired = timeout != 0 && remaining > limit;
    if wait != 0 {
        std::thread::sleep(Duration::from_nanos(wait));
    }
    owner.released(wait, expired);
    if expired {
        Err(Status::TIMEOUT)
    } else if timeout == u64::MAX {
        Ok(timeout)
    } else {
        Ok(timeout.saturating_sub(wait))
    }
}

enum Route<'a> {
    Done(Status),
    Forward(u64),
    Internal {
        pool: &'a Pool,
        timeout: u64,
        suboptimal: bool,
    },
}

impl<T: Application> Device<'_, T> {
    /// # Safety
    /// Supply valid vkAcquireNextImageKHR arguments, the matching lower device
    /// function and a stable mapping. Retain signal targets through completion.
    pub unsafe fn acquire(
        &self,
        handle: vk::SwapchainKHR,
        timeout: u64,
        semaphore: vk::Semaphore,
        fence: vk::Fence,
        index: *mut u32,
        lower: vk::PFN_vkAcquireNextImageKHR,
    ) -> Status {
        let request = vk::AcquireNextImageInfoKHR::default()
            .swapchain(handle)
            .timeout(timeout)
            .semaphore(semaphore)
            .fence(fence);
        // SAFETY: all resources and output storage belong to this call.
        unsafe {
            self.route(&request, index, |remaining| {
                lower(self.handle, handle, remaining, semaphore, fence, index)
            })
        }
    }

    /// # Safety
    /// As for acquire, with a valid VkAcquireNextImageInfoKHR and the matching
    /// optional command. Private images require a single physical device.
    pub unsafe fn acquire2(
        &self,
        info: *const vk::AcquireNextImageInfoKHR<'_>,
        index: *mut u32,
        lower: Option<vk::PFN_vkAcquireNextImage2KHR>,
    ) -> Status {
        // SAFETY: request and extension chain remain live through the last poll.
        let Some(request) = (unsafe { info.as_ref() }) else {
            return FAILED;
        };
        let Some(lower) = lower else {
            return if self.live.find(request.swapchain).is_none() {
                FAILED
            } else {
                MISSING
            };
        };
        // SAFETY: the shallow copy changes only the timeout.
        unsafe {
            self.route(request, index, |remaining| {
                let adjusted = (*request).timeout(remaining);
                lower(self.handle, &adjusted, index)
            })
        }
    }

    unsafe fn route(
        &self,
        request: &vk::AcquireNextImageInfoKHR<'_>,
        index: *mut u32,
        mut lower: impl FnMut(u64) -> Status,
    ) -> Status {
        crate::contain(Status::ERROR_UNKNOWN, || {
            if index.is_null() {
                return FAILED;
            }
            let context = match self.live.find(request.swapchain) {
                None => return FAILED,
                Some(Entry::Native) => return lower(request.timeout),
                Some(Entry::Managed(context)) => context,
            };
            let images = context.images();
            let route = context.with(|owner| {
                if owner.retired() {
                    return Route::Done(Status::ERROR_OUT_OF_DATE_KHR);
                }
                let timeout = match hold(owner, request.timeout) {
                    Ok(timeout) => timeout,
                    Err(error) => return Route::Done(error),
                };
                if let Some(images) = images {
                    owner.observe_internal_acquire();
                    let result = owner.complete(0, false);
                    return match result {
                        Status::SUCCESS | Status::NOT_READY | Status::SUBOPTIMAL_KHR => {
                            Route::Internal {
                                pool: &images.pool,
                                timeout,
                                suboptimal: result == Status::SUBOPTIMAL_KHR,
                            }
                        }
                        error => Route::Done(error),
                    };
                }
                if !owner.retained() {
                    return Route::Forward(timeout);
                }
                let start = Instant::now();
                Route::Done(acquire::retained(
                    owner,
                    timeout,
                    || start.elapsed().as_nanos() as u64,
                    &mut lower,
                ))
            });
            match route {
                None => FAILED,
                Some(Route::Done(status)) => status,
                Some(Route::Forward(timeout)) => lower(timeout),
                Some(Route::Internal {
                    pool,
                    timeout,
                    suboptimal,
                }) => {
                    // SAFETY: call arguments are valid for this device and
                    // the context lock was released before any ring wait.
                    match unsafe {
                        pool.acquire(timeout, request.semaphore, request.fence, suboptimal)
                    } {
                        Err(error) => error,
                        Ok(image) => {
                            // SAFETY: the output is exclusive and non-null.
                            unsafe { index.write(image.index) };
                            if image.suboptimal {
                                Status::SUBOPTIMAL_KHR
                            } else {
                                Status::SUCCESS
                            }
                        }
                    }
                }
            }
        })
    }
}
