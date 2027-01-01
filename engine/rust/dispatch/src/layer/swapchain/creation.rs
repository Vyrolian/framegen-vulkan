// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Creating a swapchain: the tries at a lower one, from the best route with
//! everything on it down to the driver's own.
use super::{
    contain,
    direct::{self, Allow, Factory, Route},
    watch, with_creation, Alloc, Entry, State, Status, FAILED,
};
use crate::layer::LAUNCHER;
use ash::vk::{self, Handle};

// Keep internal capability and provider errors within vkCreateSwapchainKHR's
// result set. Forward errors from the actual lower create unchanged.
fn creation_error(error: Status) -> Status {
    match error {
        Status::ERROR_OUT_OF_HOST_MEMORY
        | Status::ERROR_OUT_OF_DEVICE_MEMORY
        | Status::ERROR_DEVICE_LOST
        | Status::ERROR_SURFACE_LOST_KHR
        | Status::ERROR_NATIVE_WINDOW_IN_USE_KHR
        | Status::ERROR_COMPRESSION_EXHAUSTED_EXT
        | Status::ERROR_UNKNOWN
        | Status::ERROR_VALIDATION_FAILED_EXT => error,
        _ => FAILED,
    }
}

/// One try at the lower swapchain. A rejected route is not tried again.
struct Attempt {
    allow: Allow,
    /// Retry this route once without a larger manual image request.
    retry_base: bool,
    timed: bool,
    /// Images for drawing directly, on top of the application's count.
    first: bool,
    /// Allow requesting storage on a packed HDR10 screen image.
    packed: bool,
    /// Otherwise the application gets the driver's own swapchain.
    managed: bool,
    old: vk::SwapchainKHR,
}

/// What the lower request held beyond the application's own.
#[derive(Default)]
struct Tried {
    uncompressed: bool,
    /// More images, or a usage for drawing into them.
    ahead: bool,
    /// Optional storage beyond what the game requested.
    packed: bool,
    timed: bool,
    /// On the DMA-BUF route.
    direct: bool,
    /// On a compute route that the driver does not advertise.
    unadvertised: bool,
}

impl Attempt {
    fn without_spares(&mut self, extra: u32, error: Status) -> bool {
        if extra == 0
            || !matches!(
                error,
                Status::ERROR_INITIALIZATION_FAILED
                    | Status::ERROR_FORMAT_NOT_SUPPORTED
                    | Status::ERROR_FEATURE_NOT_PRESENT
                    | Status::ERROR_COMPRESSION_EXHAUSTED_EXT
                    | Status::ERROR_OUT_OF_DEVICE_MEMORY
                    | Status::ERROR_OUT_OF_HOST_MEMORY
            )
        {
            return false;
        }
        self.old = vk::SwapchainKHR::null();
        self.retry_base = true;
        log!(
            "framegen-vulkan: display image request rejected ({error:?}), retrying automatic count"
        );
        true
    }

    /// Whether to try again after the driver refused the request. Each time one
    /// thing is left out, the route last. Only the failed call may name the old
    /// swapchain, because it has retired it.
    fn refused(&mut self, error: Status, tried: &Tried, fresh: impl FnOnce() -> bool) -> bool {
        let smaller_usage = matches!(
            error,
            Status::ERROR_INITIALIZATION_FAILED
                | Status::ERROR_FORMAT_NOT_SUPPORTED
                | Status::ERROR_FEATURE_NOT_PRESENT
                | Status::ERROR_OUT_OF_HOST_MEMORY
                | Status::ERROR_OUT_OF_DEVICE_MEMORY
        );
        if tried.packed && smaller_usage {
            self.packed = false;
            self.old = vk::SwapchainKHR::null();
            log!("framegen-vulkan: packed HDR10 storage rejected ({error:?}), retrying without optional storage");
            return true;
        }
        if tried.uncompressed && self.retry_compute_copy(error) {
            log!("framegen-vulkan: uncompressed swapchain rejected ({error:?}), retrying with compute copies");
            return true;
        }
        if tried.ahead && smaller_usage {
            self.first = false;
            self.old = vk::SwapchainKHR::null();
            log!(
                "framegen-vulkan: first direct request rejected ({error:?}), retrying ordinary worker"
            );
            return true;
        }
        if tried.timed && error == Status::ERROR_INITIALIZATION_FAILED {
            self.timed = false;
            self.old = vk::SwapchainKHR::null();
            return true;
        }
        // Reading the surface owner takes its lock. Only a route change
        // needs it, after exhausting retries on the same route.
        self.next(error, tried.direct, fresh() && tried.unadvertised)
    }

    /// Dropping the compression request must also move copies back to compute.
    fn retry_compute_copy(&mut self, error: Status) -> bool {
        if self.allow.separate_copy
            && matches!(
                error,
                Status::ERROR_INITIALIZATION_FAILED
                    | Status::ERROR_FEATURE_NOT_PRESENT
                    | Status::ERROR_FORMAT_NOT_SUPPORTED
                    | Status::ERROR_COMPRESSION_EXHAUSTED_EXT
                    | Status::ERROR_OUT_OF_HOST_MEMORY
                    | Status::ERROR_OUT_OF_DEVICE_MEMORY
            )
        {
            self.old = vk::SwapchainKHR::null();
            self.allow.separate_copy = false;
            return true;
        }
        false
    }

    fn request<'a>(
        &self,
        state: &State,
        app: &vk::SwapchainCreateInfoKHR<'a>,
        factory: Option<&'a Factory>,
    ) -> vk::SwapchainCreateInfoKHR<'a> {
        let direct = factory.and_then(Factory::transport);
        let mut lower = *app;
        // The old swapchain must belong to the same Vulkan surface.
        lower.old_swapchain = if state.outputs.contains(self.old) == direct.is_some() {
            self.old
        } else {
            vk::SwapchainKHR::null()
        };
        let Some(factory) = factory else {
            return lower;
        };
        if let Some(transport) = direct {
            // Nothing is ever presented here, so keep its images small.
            lower.surface = transport.shadow();
            lower.image_extent = vk::Extent2D {
                width: 1,
                height: 1,
            };
        } else if let Some(families) = factory.split() {
            lower = lower
                .image_sharing_mode(vk::SharingMode::CONCURRENT)
                .queue_family_indices(families);
        }
        if !app.image_usage.contains(vk::ImageUsageFlags::TRANSFER_DST) {
            lower.image_usage |= vk::ImageUsageFlags::TRANSFER_DST;
            log!("framegen-vulkan: added lower transfer destination");
        }
        lower
    }

    /// Whether a smaller one remains after the driver's swapchain was created
    /// and ours could not be set up on it. `first` and `managed` tell what the
    /// failed one had. A game without generated frames is better than none.
    fn smaller(&mut self, error: Status, first: bool, managed: bool) -> bool {
        self.old = vk::SwapchainKHR::null();
        if matches!(
            error,
            Status::ERROR_DEVICE_LOST | Status::ERROR_SURFACE_LOST_KHR
        ) {
            return false;
        }
        if first {
            self.first = false;
            log!("framegen-vulkan: direct drawing unavailable ({error:?}), copying instead");
            return true;
        }
        if managed && crate::transport::allocation_error(error) {
            self.managed = false;
            log!("framegen-vulkan: no memory for generated frames ({error:?}), native swapchain");
            return true;
        }
        false
    }

    /// Whether another route remains after this one failed.
    fn next(&mut self, error: Status, direct: bool, unadvertised: bool) -> bool {
        // The failed call has already retired the old swapchain.
        self.old = vk::SwapchainKHR::null();
        if direct && error != Status::ERROR_DEVICE_LOST {
            self.allow.direct = false;
            log!(
                "framegen-vulkan: DMA-BUF output failed ({error:?}), retrying Vulkan presentation"
            );
            return true;
        }
        let rejected = matches!(
            error,
            Status::ERROR_INITIALIZATION_FAILED
                | Status::ERROR_FORMAT_NOT_SUPPORTED
                | Status::ERROR_FEATURE_NOT_PRESENT
        );
        if unadvertised && self.allow.compute && rejected {
            self.allow.compute = false;
            log!("framegen-vulkan: NVIDIA compute swapchain rejected ({error:?}), trying other output");
            return true;
        }
        false
    }
}

#[test]
fn unsupported_sharing_can_retry_but_device_or_surface_loss_stops_creation() {
    for status in [
        Status::ERROR_FEATURE_NOT_PRESENT,
        Status::ERROR_INVALID_EXTERNAL_HANDLE,
        Status::ERROR_FORMAT_NOT_SUPPORTED,
    ] {
        assert!(retry_on_game(status));
    }
    for status in [
        Status::SUCCESS,
        Status::ERROR_DEVICE_LOST,
        Status::ERROR_SURFACE_LOST_KHR,
        Status::ERROR_NATIVE_WINDOW_IN_USE_KHR,
    ] {
        assert!(!retry_on_game(status));
    }
}

fn retry_on_game(error: Status) -> bool {
    matches!(
        error,
        Status::ERROR_FEATURE_NOT_PRESENT
            | Status::ERROR_EXTENSION_NOT_PRESENT
            | Status::ERROR_FORMAT_NOT_SUPPORTED
            | Status::ERROR_INITIALIZATION_FAILED
            | Status::ERROR_INVALID_EXTERNAL_HANDLE
            | Status::ERROR_OUT_OF_DEVICE_MEMORY
            | Status::ERROR_OUT_OF_HOST_MEMORY
    )
}

pub(super) unsafe extern "system" fn create(
    device: vk::Device,
    info: *const vk::SwapchainCreateInfoKHR<'_>,
    alloc: Alloc<'_>,
    output: *mut vk::SwapchainKHR,
) -> Status {
    if output.is_null() || info.is_null() {
        return FAILED;
    }
    // SAFETY: lower call uses the original device, allocator and output slot.
    unsafe {
        with_creation(device.as_raw(), |state| {
            if let Some(mismatch) = &state.mismatch {
                let status = (state.create)(device, info, alloc, output);
                if status == Status::SUCCESS {
                    mismatch.opened();
                }
                return status;
            }
            // vkCreateSwapchainKHR retires the old chain even on failure.
            // Drain before crossing that boundary, outside the map lock.
            let old = (*info).old_swapchain;
            if old != vk::SwapchainKHR::null() {
                if let Some(Entry::Managed(context)) = state.live.find(old) {
                    if let Err(error) = context.with(Route::supersede).unwrap_or(Err(FAILED)) {
                        return creation_error(error);
                    }
                    log!("framegen-vulkan: old swapchain drained");
                }
            }
            // A worker may have reported loss while draining the old chain.
            if state.lost() {
                return Status::ERROR_DEVICE_LOST;
            }
            let app = &*info;
            let prepared = state
                .factory
                .as_ref()
                .map(|factory| factory.prepare(state, app).map(|modes| (factory, modes)))
                .transpose();
            let prepared = match prepared {
                Err(error @ Status::ERROR_FEATURE_NOT_PRESENT) if LAUNCHER.get().is_some() => {
                    log!("framegen-vulkan: Rust native swapchain ({error:?}) format={:?} usage={:?} flags={:?} images={}", app.image_format, app.image_usage, app.flags, app.min_image_count);
                    Ok(None)
                }
                other => other,
            };
            if let Err(error) = &prepared {
                if old == vk::SwapchainKHR::null() {
                    return creation_error(*error);
                }
            }
            let mut attempt = Attempt {
                allow: Allow::new(state.output),
                retry_base: false,
                timed: true,
                first: true,
                packed: true,
                managed: true,
                old,
            };
            let binding = state.origins.binding(app.surface);
            let mut allow_isolation = alloc.is_null();
            loop {
                let factory = match &prepared {
                    Ok(Some((factory, _))) if attempt.managed => {
                        match factory.for_surface(state, app, attempt.allow) {
                            Ok(factory) => factory,
                            Err(error) => return creation_error(error),
                        }
                    }
                    _ => None,
                };
                let factory = factory.map(|f| {
                    if allow_isolation {
                        f.isolate(state, app).unwrap_or(f)
                    } else {
                        f
                    }
                });
                let display = factory.as_ref().and_then(|f| f.display.as_ref());
                let direct = factory.as_ref().is_some_and(|f| f.transport().is_some());
                let unadvertised = factory.as_ref().is_some_and(|f| f.unadvertised);
                // The driver must find the surface free. Leave an unclaimed
                // one open until it accepts the swapchain.
                if let Some(binding) = binding.as_ref().filter(|b| !direct && !b.unclaimed()) {
                    if let Err(error) = binding.release() {
                        return creation_error(error);
                    }
                }
                let retry_base = std::mem::take(&mut attempt.retry_base);
                let mut scratch = direct::mailbox::Lower::default();
                let mut replacement = Vec::new();
                let (lower, modes) = match (&prepared, &factory) {
                    (Ok(Some((_, modes))), Some(_)) => {
                        // The original, validated chain remains live until create returns.
                        modes.lower(*app, &mut scratch, &mut replacement, !direct)
                    }
                    _ => (*app, &[][..]),
                };
                let first = factory
                    .as_ref()
                    .filter(|_| attempt.first)
                    .and_then(|factory| {
                        factory.first_request(state, &lower, modes, attempt.packed, retry_base)
                    });
                let mut adjusted = attempt.request(state, &lower, factory.as_deref());
                let stock = (adjusted.min_image_count, adjusted.image_usage);
                let extra = if let Some(ahead) = first {
                    adjusted.min_image_count = ahead.count;
                    adjusted.image_usage = ahead.usage;
                    ahead.extra
                } else {
                    0
                };
                let stage = factory
                    .as_ref()
                    .filter(|_| attempt.timed)
                    .and_then(|f| f.timed_stage(app.surface));
                if stage.is_some() {
                    adjusted.flags |= vk::SwapchainCreateFlagsKHR::from_raw(direct::PRESENT_TIMING);
                }
                // Both feature nodes were enabled on the private device request.
                let mut cc = vk::ImageCompressionControlEXT::default()
                    .flags(vk::ImageCompressionFlagsEXT::DISABLED);
                let uncompressed = factory.as_ref().is_some_and(|f| f.uncompressed());
                if uncompressed {
                    adjusted = adjusted.push_next(&mut cc);
                    log!("framegen-vulkan: requested uncompressed lower swapchain");
                }
                let (owner, create, destroy) =
                    display.map_or((device, state.create, state.destroy), |d| {
                        (
                            d.handle(),
                            d.wsi.create_swapchain_khr,
                            d.wsi.destroy_swapchain_khr,
                        )
                    });
                if !adjusted.old_swapchain.is_null()
                    && state
                        .displays
                        .get(adjusted.old_swapchain)
                        .map_or(device, |d| d.handle())
                        != owner
                {
                    adjusted.old_swapchain = vk::SwapchainKHR::null();
                }
                let result = create(owner, &adjusted, alloc, output);
                if display.is_some() && retry_on_game(result) {
                    log!("framegen-vulkan: separate display creation failed ({result:?}), retrying on game device");
                    attempt.old = vk::SwapchainKHR::null();
                    allow_isolation = false;
                    continue;
                }
                if result != Status::SUCCESS {
                    let fresh = || {
                        old == vk::SwapchainKHR::null()
                            && binding.as_ref().is_some_and(|b| b.unclaimed())
                    };
                    let tried = Tried {
                        uncompressed,
                        packed: first.is_some_and(|ahead| ahead.packed)
                            && !stock.1.contains(vk::ImageUsageFlags::STORAGE),
                        ahead: first.is_some_and(|ahead| (ahead.count, ahead.usage) != stock),
                        timed: stage.is_some(),
                        direct,
                        unadvertised,
                    };
                    if attempt.without_spares(extra, result)
                        || attempt.refused(result, &tried, fresh)
                    {
                        continue;
                    }
                    return result;
                }
                let handle = output.read();
                if handle == vk::SwapchainKHR::null() {
                    return FAILED;
                }
                let published = contain(Err(FAILED), || match (&prepared, &factory) {
                    (Err(error), _) => Err(*error),
                    (Ok(Some((_, modes))), Some(factory)) => {
                        factory.publish(state, handle, app, modes, stage, first)
                    }
                    _ => state
                        .live
                        .publish(handle, None)
                        .map_err(|_| Status::ERROR_OUT_OF_HOST_MEMORY),
                });
                let Err(error) = published else {
                    if let Some(d) = display {
                        state.displays.register(handle, d);
                        log!("framegen-vulkan: separate presentation device active, sharing game images");
                    }
                    if let Some(binding) = binding.as_ref().filter(|_| !direct) {
                        let _ = binding.release();
                    }
                    if watch::wanted() {
                        let trace = state.origins.trace(app.surface);
                        state.watched.open(handle, app.present_mode, trace);
                    }
                    break;
                };
                destroy(owner, handle, alloc);
                output.write(vk::SwapchainKHR::null());
                if display.is_some() && retry_on_game(error) {
                    log!("framegen-vulkan: separate display setup failed ({error:?}), retrying on game device");
                    attempt.old = vk::SwapchainKHR::null();
                    allow_isolation = false;
                    continue;
                }
                let launcher = LAUNCHER.get().is_some();
                let managed = launcher && factory.is_some();
                if !attempt.without_spares(extra, error)
                    && !attempt.next(error, direct, false)
                    && !attempt.smaller(error, first.is_some(), managed)
                {
                    return creation_error(error);
                }
            }
            if LAUNCHER.get().is_none() {
                log!("framegen-vulkan: probe swapchain create");
            }
            Status::SUCCESS
        })
    }
}

#[cfg(test)]
#[test]
fn a_swapchain_that_does_not_fit_gets_smaller_until_it_is_native() {
    use Status as S;
    let start = || Attempt {
        retry_base: false,
        packed: true,
        allow: Allow::new(Default::default()),
        timed: true,
        first: true,
        managed: true,
        old: vk::SwapchainKHR::from_raw(7),
    };
    for error in [S::ERROR_OUT_OF_DEVICE_MEMORY, S::ERROR_OUT_OF_HOST_MEMORY] {
        let mut attempt = start();
        assert!(attempt.smaller(error, true, true));
        // Creating the failed one has retired the old one.
        assert!(!attempt.first && attempt.managed && attempt.old == vk::SwapchainKHR::null());
        assert!(attempt.smaller(error, false, true) && !attempt.managed);
        assert!(!attempt.smaller(error, false, false));
    }
    // Only direct drawing was missing something.
    let mut attempt = start();
    assert!(attempt.smaller(S::ERROR_FEATURE_NOT_PRESENT, true, true));
    assert!(!attempt.smaller(S::ERROR_FEATURE_NOT_PRESENT, false, true));
    for error in [S::ERROR_DEVICE_LOST, S::ERROR_SURFACE_LOST_KHR] {
        assert!(!start().smaller(error, true, true));
        assert!(!start().retry_compute_copy(error));
    }
    let mut attempt = start();
    assert!(attempt.retry_compute_copy(S::ERROR_COMPRESSION_EXHAUSTED_EXT));
    assert!(!attempt.allow.separate_copy && attempt.old == vk::SwapchainKHR::null());
    assert!(attempt.first && attempt.managed);
    assert!(!attempt.retry_compute_copy(S::ERROR_INITIALIZATION_FAILED));
}

#[cfg(test)]
#[test]
fn a_refused_request_leaves_out_one_thing_at_a_time_and_the_route_last() {
    use Status as S;
    let mut attempt = Attempt {
        retry_base: false,
        packed: true,
        allow: Allow::new(Default::default()),
        timed: true,
        first: true,
        managed: true,
        old: vk::SwapchainKHR::from_raw(7),
    };
    // What the next request holds after each refusal, as in the creation loop.
    let left = |a: &Attempt| Tried {
        uncompressed: a.allow.separate_copy,
        ahead: a.first,
        packed: a.packed,
        timed: a.timed,
        direct: false,
        unadvertised: a.allow.compute,
    };
    attempt.allow.separate_copy = true;
    attempt.allow.compute = true;
    for error in [S::ERROR_DEVICE_LOST, S::ERROR_SURFACE_LOST_KHR] {
        assert!(!attempt.without_spares(1, error));
    }
    assert!(attempt.without_spares(1, S::ERROR_OUT_OF_DEVICE_MEMORY));
    assert!(std::mem::take(&mut attempt.retry_base));
    assert_eq!(attempt.old, vk::SwapchainKHR::null());
    assert!(attempt.packed && attempt.allow.separate_copy && attempt.first && attempt.timed);
    assert!(!attempt.without_spares(0, S::ERROR_OUT_OF_DEVICE_MEMORY));
    // Losing optional HDR storage must not lose transfers or reservations.
    assert!(attempt.refused(S::ERROR_FORMAT_NOT_SUPPORTED, &left(&attempt), || panic!()));
    assert_eq!(attempt.old, vk::SwapchainKHR::null());
    assert!(!attempt.packed && attempt.allow.separate_copy && attempt.first && attempt.timed);
    let mut seen = Vec::new();
    while attempt.refused(S::ERROR_INITIALIZATION_FAILED, &left(&attempt), || {
        assert!(seen.len() >= 3, "surface locked during an option retry");
        true
    }) {
        assert_eq!(attempt.old, vk::SwapchainKHR::null());
        let t = left(&attempt);
        seen.push([t.uncompressed, t.ahead, t.timed, t.unadvertised]);
    }
    assert_eq!(
        seen,
        [
            [false, true, true, true],
            [false, false, true, true],
            [false, false, false, true],
            [false, false, false, false],
        ]
    );
    attempt.allow.compute = true;
    assert!(!attempt.refused(S::ERROR_INITIALIZATION_FAILED, &left(&attempt), || false));
    assert!(attempt.allow.compute);
    // Without generated frames is a step for a failed setup, not for this.
    assert!(attempt.managed);
    // An error that no smaller request can avoid goes to the application.
    attempt.first = true;
    attempt.timed = true;
    attempt.allow.compute = true;
    for error in [S::ERROR_DEVICE_LOST, S::ERROR_SURFACE_LOST_KHR] {
        assert!(!attempt.refused(error, &left(&attempt), || true));
    }
    assert!(attempt.first && attempt.timed && attempt.allow.compute);
    attempt.packed = true;
    attempt.allow.separate_copy = true;
    for _ in 0..3 {
        assert!(attempt.refused(S::ERROR_OUT_OF_HOST_MEMORY, &left(&attempt), || panic!()));
    }
    assert!(!attempt.packed && !attempt.allow.separate_copy && !attempt.first);
}
