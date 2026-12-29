// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Compose device creation from the original loader link, private requests
//! and a single publication callback. No process-global device state.
use crate::{
    contain,
    extensions::{Names, SurfaceSupport},
    features::{self, Features},
    loader::{Device, DeviceLink},
    queues::{ApplicationFamily, Plan, Queue, Settings, DMA},
};
use ash::vk::{self, Handle, Result as Status};
use std::{ffi::CStr, mem, slice};

pub(crate) const COMPRESSION: [&CStr; 2] = [
    c"VK_EXT_image_compression_control",
    c"VK_EXT_image_compression_control_swapchain",
];
const REQUIRED: [&CStr; 5] = [
    c"VK_KHR_external_memory",
    c"VK_KHR_external_memory_fd",
    c"VK_KHR_external_semaphore",
    c"VK_KHR_external_semaphore_fd",
    c"VK_KHR_timeline_semaphore",
];
const FAILED: Status = Status::ERROR_INITIALIZATION_FAILED;
const OOM: Status = Status::ERROR_OUT_OF_HOST_MEMORY;

pub struct Setup<'a> {
    pub parent_create: Option<vk::PFN_vkCreateDevice>,
    pub physical: vk::PhysicalDevice,
    pub active: bool,
    pub settings: Settings,
    pub vendor: u32,
    pub families: &'a [vk::QueueFamilyProperties],
    pub extensions: &'a [vk::ExtensionProperties],
    pub surface: SurfaceSupport,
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
            uncompressed: false,
            queues: None,
        }
    }
}

pub(crate) struct Attached {
    pub fp16: bool,
    pub host_query_reset: bool,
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
    /// The contracts of [crate::loader::create_device] apply. The physical
    /// device, unmodified driver capabilities and loader must correspond.
    /// All original extension names, priority arrays and feature nodes must
    /// stay readable through creation. The lower device resolver must
    /// provide commands with the signatures indicated by their names.
    pub unsafe fn create(
        &self,
        info: *const vk::DeviceCreateInfo<'_>,
        allocator: *const vk::AllocationCallbacks<'_>,
        output: *mut vk::Device,
        maintenance_supported: impl FnOnce() -> bool,
        publish: impl FnOnce(Created) -> Status,
    ) -> Status {
        // SAFETY: the default route makes no extra storage format request.
        unsafe {
            self.create_for_route(
                info,
                allocator,
                output,
                maintenance_supported,
                publish,
                None,
            )
        }
    }

    /// The same contract as create, with verified extended storage image
    /// format support if attaching the built-in provider.
    pub(crate) unsafe fn create_for_route(
        &self,
        info: *const vk::DeviceCreateInfo<'_>,
        allocator: *const vk::AllocationCallbacks<'_>,
        output: *mut vk::Device,
        maintenance_supported: impl FnOnce() -> bool,
        publish: impl FnOnce(Created) -> Status,
        attached: Option<Attached>,
    ) -> Status {
        contain(FAILED, || {
            // SAFETY: take the original link before copying any prefix.
            let Some(link) = (unsafe { DeviceLink::take(self.parent_create, info, output) }) else {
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
            let plan = Plan::select(
                self.settings,
                presentation,
                original,
                self.families,
                self.vendor,
                self.extensions,
            );
            let mut plan = if attached.is_some() {
                plan.attached(original, self.families)
            } else {
                plan
            };
            // Leave the game's compression settings alone. With the control
            // for swapchains it can supply a node for its own swapchain.
            let radv_transfer = self.vendor == 0x1002 && self.settings.mesa_transfer.is_some();
            let controls = radv_transfer && self.settings.uncompressed;
            // SAFETY: the creation chain is valid for this call.
            let game = unsafe { features::compression(request.p_next) };
            let taken = names.has(COMPRESSION[1]) || game == features::Compression::Swapchain;
            if ((radv_transfer && attached.is_none()) || (controls && taken))
                && plan.copy.take().is_some()
            {
                log!("framegen-vulkan: the game controls display compression, copying on compute");
            }
            let use_controls = controls && plan.copy.is_some();
            let maintenance = self.surface.device_maintenance(
                presentation && self.settings.provisioned,
                self.extensions,
                maintenance_supported,
            );
            if attached.as_ref().is_some_and(|route| route.native_fallback)
                && ((plan.graphics.is_none() && plan.worker.is_none())
                    || maintenance.is_none()
                    || REQUIRED
                        .iter()
                        .any(|name| !crate::extensions::has(self.extensions, name)))
            {
                // SAFETY: the link has been consumed exactly once. No change
                // to the caller's queues, feature chain or extension names.
                return unsafe {
                    link.create(self.physical, info, allocator, output, |device| {
                        publish(Created::native(device))
                    })
                };
            }
            let additions = DMA
                .into_iter()
                .filter(|_| plan.dma_buf)
                .chain(COMPRESSION.into_iter().filter(|_| use_controls))
                .chain(REQUIRED.into_iter().filter(|_| self.settings.provisioned))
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
            let required = Features {
                timeline: self.settings.provisioned,
                maintenance: maintenance.is_some(),
                host_query_reset: plan.copy.is_some()
                    && attached.as_ref().is_some_and(|a| a.host_query_reset),
            };
            // SAFETY: plan was selected from these original requests. The
            // temporary queue lists, names and chain outlive link.create.
            // Binding runs only after successful creation, before publication.
            unsafe {
                plan.with_requests(original, |queues| {
                    features::prepare(request.p_next, required, |chain, enabled| {
                        let mut prepared = request
                            .queue_create_infos(queues)
                            .enabled_extension_names(names.as_slice());
                        prepared.p_next = chain;
                        let mut cc =
                            vk::PhysicalDeviceImageCompressionControlFeaturesEXT::default()
                                .image_compression_control(true);
                        let mut ws =
                            vk::PhysicalDeviceImageCompressionControlSwapchainFeaturesEXT::default(
                            )
                            .image_compression_control_swapchain(true);
                        if use_controls {
                            if game == features::Compression::Unused {
                                prepared = prepared.push_next(&mut cc);
                            }
                            prepared = prepared.push_next(&mut ws);
                        }
                        let create = |info: *const vk::DeviceCreateInfo<'_>| {
                            link.create(self.physical, info, allocator, output, |device| {
                                let queues = if self.active && presentation {
                                    match Queues::bind(&device, plan, original) {
                                        Ok(queues) => Some(queues),
                                        Err(error) => return error,
                                    }
                                } else {
                                    None
                                };
                                publish(Created {
                                    device,
                                    timeline: enabled.timeline,
                                    maintenance: maintenance_named && enabled.maintenance,
                                    host_query_reset: enabled.host_query_reset,
                                    uncompressed: use_controls,
                                    reflex,
                                    timed,
                                    queues,
                                })
                            })
                        };
                        if let Some(route) = attached.filter(|_| presentation) {
                            return features::with_extended_storage(
                                &prepared,
                                route.fp16,
                                route.sleet,
                                create,
                            );
                        }
                        create(&prepared)
                    })
                })
            }
        })
    }
}
