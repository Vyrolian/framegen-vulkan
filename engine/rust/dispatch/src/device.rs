// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Compose device creation from the original loader link, private requests
//! and a single publication callback. No process-global device state.
use crate::{
    contain,
    extensions::{Names, SurfaceSupport},
    features::{self, Changes, Need, Needs},
    loader::{Device, DeviceLink},
    queues::{ApplicationFamily, Plan, Queue, Reservation, DMA},
};
use ash::vk::{self, Handle, Result as Status};
use std::{ffi::CStr, mem, slice};

pub(crate) const COMPRESSION: [&CStr; 2] = [
    c"VK_EXT_image_compression_control",
    c"VK_EXT_image_compression_control_swapchain",
];
pub(crate) const REQUIRED: [&CStr; 5] = [
    c"VK_KHR_external_memory",
    c"VK_KHR_external_memory_fd",
    c"VK_KHR_external_semaphore",
    c"VK_KHR_external_semaphore_fd",
    c"VK_KHR_timeline_semaphore",
];
const FAILED: Status = Status::ERROR_INITIALIZATION_FAILED;
const OOM: Status = Status::ERROR_OUT_OF_HOST_MEMORY;

/// Creates one device with what the layer needs.
pub struct Setup<'a> {
    pub create: vk::PFN_vkCreateDevice,
    pub queues: Reservation<'a>,
    /// What the instance enabled. Without it the layer asks for no swapchain
    /// maintenance.
    pub surface: SurfaceSupport,
    pub(crate) attached: Option<Attached>,
}

impl Created {
    pub(crate) fn native(device: Device) -> Self {
        Self {
            device,
            timeline: false,
            maintenance: false,
            reflex: false,
            timed: false,
            host_query_reset: false,
            cadence_period: None,
            uncompressed: false,
            queues: None,
        }
    }
}

/// What the renderer needs of the device beyond its queues.
#[derive(Clone, Copy)]
pub(crate) struct Attached {
    pub fp16: bool,
    pub time_first: bool,
    /// Wanted for the timings of a dedicated transfer queue.
    pub host_query_reset: bool,
    /// Leave the device to the game if something is missing.
    pub native_fallback: bool,
    pub sleet: Option<crate::backend::Support>,
}

pub struct Created {
    pub device: Device,
    pub timeline: bool,
    pub maintenance: bool,
    /// The application itself enabled VK_NV_low_latency2.
    pub reflex: bool,
    /// It also enabled VK_EXT_present_timing with absolute times.
    pub timed: bool,
    /// The dedicated transfer queue can use host resets for copy timings.
    pub host_query_reset: bool,
    /// The control for swapchains without compression is enabled.
    pub uncompressed: bool,
    /// Nanoseconds per tick on the application's generation queue, if
    /// device timestamps can be compared across submissions.
    pub cadence_period: Option<f32>,
    /// Absent on native and compute-only devices.
    pub queues: Option<Queues>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Bound {
    pub location: Queue,
    pub handle: vk::Queue,
}

pub struct Queues {
    pub work: Bound,
    pub graphics: Option<Bound>,
    pub worker: Option<Bound>,
    /// Optional private NVIDIA queue for compute-presentation copies.
    pub copy: Option<Bound>,
    pub dma_buf: bool,
    pub families: Vec<ApplicationFamily>,
    pub application: Vec<Bound>,
}

impl Queues {
    /// The graphics queue, or the compute queue alone on a device whose
    /// application holds every graphics queue.
    pub fn private_present(&self) -> Option<Bound> {
        self.graphics.or(self.worker)
    }

    unsafe fn bind(
        device: &Device,
        plan: Plan,
        requests: &[vk::DeviceQueueCreateInfo<'_>],
    ) -> Result<Self, Status> {
        let family = plan.work_family.ok_or(FAILED)?;
        // SAFETY: the supplied resolver belongs to this newly created device.
        let raw = unsafe { (device.get_proc)(device.handle, c"vkGetDeviceQueue".as_ptr()) }
            .ok_or(FAILED)?;
        // SAFETY: the command name above fixes the signature.
        let get =
            unsafe { mem::transmute::<unsafe extern "system" fn(), vk::PFN_vkGetDeviceQueue>(raw) };
        let fetch = |location: Queue| -> Result<Option<Bound>, Status> {
            let mut handle = vk::Queue::null();
            // SAFETY: all locations are ordinary requests accepted by lower creation.
            unsafe { get(device.handle, location.family, location.index, &mut handle) };
            if handle == vk::Queue::null() {
                return Ok(None);
            }
            // SAFETY: this queue belongs to the newly created device.
            let result = unsafe { (device.set_data)(device.handle, handle.as_raw() as *mut _) };
            if result != Status::SUCCESS {
                return Err(result);
            }
            Ok(Some(Bound { location, handle }))
        };

        let work = fetch(Queue { family, index: 0 })?.ok_or(FAILED)?;
        let optional = |location| fetch(location).ok().flatten();
        let graphics = plan.graphics.and_then(optional);
        let worker = plan.worker.and_then(optional);
        let copy = plan.copy.filter(|_| worker.is_some()).and_then(optional);
        let mut families = Vec::new();
        let mut application = Vec::new();
        families
            .try_reserve_exact(requests.len())
            .map_err(|_| OOM)?;
        for request in requests {
            let family = request.queue_family_index;
            families.push(ApplicationFamily {
                family,
                flags: request.flags,
            });
            if !request.flags.is_empty() {
                continue;
            }
            application
                .try_reserve(request.queue_count as usize)
                .map_err(|_| OOM)?;
            for index in 0..request.queue_count {
                let location = Queue { family, index };
                if location == work.location {
                    application.push(work);
                } else if let Some(bound) = fetch(location)? {
                    application.push(bound);
                }
            }
        }
        // A missing or aliased optional handle leaves copies on the worker.
        let copy = copy.filter(|c| {
            ![graphics, worker]
                .into_iter()
                .flatten()
                .any(|q| q.handle == c.handle)
                && !application.iter().any(|q| q.handle == c.handle)
        });
        Ok(Self {
            work,
            graphics,
            worker,
            copy,
            dma_buf: plan.dma_buf && worker.is_some(),
            families,
            application,
        })
    }
}

impl Setup<'_> {
    /// # Safety
    /// The contracts of [crate::loader::create_device] apply. The card and the
    /// loader must correspond. All original extension names, priority arrays
    /// and feature nodes must stay readable through creation. The lower device
    /// resolver must provide commands with the signatures indicated by their
    /// names. If attached, the card has extended storage image formats.
    pub unsafe fn create(
        self,
        info: *const vk::DeviceCreateInfo<'_>,
        allocator: *const vk::AllocationCallbacks<'_>,
        output: *mut vk::Device,
        publish: impl FnOnce(Created) -> Status,
    ) -> Status {
        let Self {
            create,
            queues,
            surface,
            attached,
        } = self;
        let card = queues.card;
        contain(FAILED, || {
            // SAFETY: take the original link before copying any prefix.
            let Some(link) = (unsafe { DeviceLink::take(Some(create), info, output) }) else {
                return FAILED;
            };
            // SAFETY: take checked the input pointer, and the loader, arrays
            // and chain remain valid for the synchronous lower call.
            let request = unsafe { info.read() };
            if request.queue_create_info_count == 0 || request.p_queue_create_infos.is_null() {
                return FAILED;
            }
            // SAFETY: nonempty input array is readable for the stated count.
            let original = unsafe {
                slice::from_raw_parts(
                    request.p_queue_create_infos,
                    request.queue_create_info_count as usize,
                )
            };
            // SAFETY: the application retains all names for this call.
            let mut names = match unsafe {
                Names::copy(
                    request.pp_enabled_extension_names,
                    request.enabled_extension_count,
                )
            } {
                Ok(names) => names,
                Err(error) => return error,
            };
            let presentation = names.has(c"VK_KHR_swapchain");
            let mut plan = if !presentation {
                Plan::default()
            } else if attached.is_some() {
                queues.plan(original)
            } else {
                queues.probe(original)
            };
            // Leave the game's compression settings alone.
            // SAFETY: the creation chain is valid for this call.
            let taken = names.has(COMPRESSION[1])
                || unsafe { features::controls_compression(request.p_next) };
            if queues.uncompressed && taken && plan.copy.take().is_some() {
                log!("framegen-vulkan: the game controls display compression, copying on compute");
            }
            let use_controls = queues.uncompressed && plan.copy.is_some();
            let maintenance = surface
                .device_maintenance(presentation, &card.extensions, || card.features.maintenance);
            let renderer = attached.filter(|_| presentation);
            let needs = Needs {
                timeline: true,
                maintenance: maintenance.is_some(),
                host_query_reset: card.features.host_query_reset
                    && plan.copy.is_some_and(|q| queues.transfers(q))
                    && renderer.is_some_and(|r| r.host_query_reset),
                uncompressed: use_controls,
                storage: renderer.is_some(),
                fp16: renderer.is_some_and(|r| r.fp16),
                sleet: renderer.and_then(|r| r.sleet),
            };
            // SAFETY: the caller's chain is valid through creation.
            let changes = unsafe { Changes::find(&request, needs) };
            let missing = (plan.graphics.is_none() && plan.worker.is_none())
                || maintenance.is_none()
                || REQUIRED
                    .iter()
                    .any(|name| !crate::extensions::has(&card.extensions, name));
            if attached.is_some_and(|a| a.native_fallback) && (missing || changes.is_none()) {
                if !missing {
                    log!("framegen-vulkan: the game's device features cannot be extended");
                }
                // SAFETY: the link has been consumed exactly once. No change
                // to the caller's queues, feature chain or extension names.
                return unsafe {
                    link.create(card.handle, info, allocator, output, |device| {
                        publish(Created::native(device))
                    })
                };
            }
            let Some(changes) = changes else {
                return FAILED;
            };
            let additions = DMA
                .into_iter()
                .filter(|_| plan.dma_buf)
                .chain(COMPRESSION.into_iter().filter(|_| use_controls))
                .chain(REQUIRED)
                .chain(maintenance)
                .chain(
                    attached
                        .as_ref()
                        .is_some_and(|a| a.sleet.is_some_and(|s| s.matrices))
                        .then_some(ash::khr::cooperative_matrix::NAME),
                );
            if let Err(error) = names.append(additions) {
                return error;
            }
            let maintenance_named = names.has(c"VK_EXT_swapchain_maintenance1")
                || names.has(c"VK_KHR_swapchain_maintenance1");
            let reflex = names.has(c"VK_NV_low_latency2");
            // SAFETY: the caller's chain is valid through creation.
            let timed = names.has(c"VK_EXT_present_timing")
                && names.has(c"VK_KHR_calibrated_timestamps")
                && unsafe { features::timed(request.p_next) };
            // A G1-to-G1 interval spans two submits. Do not rely on the
            // device clock being comparable without calibrated timestamps.
            let calibrated = [
                c"VK_KHR_calibrated_timestamps",
                c"VK_EXT_calibrated_timestamps",
            ];
            let capable = renderer.is_some()
                && card.timestamp_period.is_finite()
                && card.timestamp_period > 0.
                && plan
                    .work_family
                    .and_then(|i| card.families.get(i as usize))
                    .is_some_and(|q| q.timestamp_valid_bits == 64);
            let mut enabled = calibrated.iter().any(|name| names.has(name));
            if capable && !enabled && renderer.is_some_and(|r| r.time_first) {
                if let Some(name) = calibrated
                    .into_iter()
                    .find(|name| crate::extensions::has(&card.extensions, name))
                {
                    if let Err(error) = names.append([name]) {
                        return error;
                    }
                    enabled = true;
                }
            }
            let cadence_period = (capable && enabled).then_some(card.timestamp_period);
            // SAFETY: plan was selected from these original requests. The
            // temporary queue lists, names and chain outlive link.create.
            // Binding runs only after successful creation, before publication.
            unsafe {
                plan.with_requests(original, |requests| {
                    let request = request
                        .queue_create_infos(requests)
                        .enabled_extension_names(names.as_slice());
                    changes.apply(&request, |request| {
                        link.create(card.handle, request, allocator, output, |device| {
                            let bound = presentation
                                .then(|| Queues::bind(&device, plan, original))
                                .transpose();
                            let queues = match bound {
                                Ok(queues) => queues,
                                Err(error) => return error,
                            };
                            publish(Created {
                                device,
                                cadence_period,
                                timeline: changes.enabled(Need::Timeline),
                                maintenance: maintenance_named
                                    && changes.enabled(Need::Maintenance),
                                host_query_reset: needs.host_query_reset
                                    && changes.enabled(Need::HostReset),
                                uncompressed: use_controls,
                                reflex,
                                timed,
                                queues,
                            })
                        })
                    })
                })
            }
        })
    }
}
