// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2027 Vyrolian
//! RADV includes acquired WSI buffers in submissions on the owning device.
//! Keep the application off that device. The regular producer, generator,
//! worker and FIFO clock operate on a different view of the same factory.
mod images;
use super::super::{guarded, ReleaseImages, WaitForPresent2};
use super::{gpu, loader, Factory, Private, Result, State, Status, FAILED, UNSUPPORTED};
use ash::{khr, vk, vk::Handle};
use std::{
    collections::HashMap,
    mem, ptr,
    sync::{Arc, Mutex, OnceLock},
};

#[derive(Default)]
pub(in crate::layer::swapchain) struct Owners(
    OnceLock<Mutex<HashMap<vk::SwapchainKHR, Arc<Display>>>>,
);

impl Owners {
    pub(in crate::layer::swapchain) fn get(
        &self,
        handle: vk::SwapchainKHR,
    ) -> Option<Arc<Display>> {
        self.0.get()?.lock().unwrap().get(&handle).cloned()
    }
    pub(in crate::layer::swapchain) fn register(&self, handle: vk::SwapchainKHR, d: &Arc<Display>) {
        self.0
            .get_or_init(Default::default)
            .lock()
            .unwrap()
            .insert(handle, d.clone());
    }
    pub(in crate::layer::swapchain) fn remove(
        &self,
        handle: vk::SwapchainKHR,
    ) -> Option<Arc<Display>> {
        self.0.get()?.lock().unwrap().remove(&handle)
    }
    pub(in crate::layer::swapchain) fn idle(&self) -> Status {
        let Some(map) = self.0.get() else {
            return Status::SUCCESS;
        };
        let owners: Vec<_> = map.lock().unwrap().values().cloned().collect();
        for d in owners {
            // SAFETY: queue access goes through the same private lock as generation.
            let status = unsafe { d.private.private_idle(d.device.fp_v1_0().queue_wait_idle) };
            if status != Status::SUCCESS {
                return status;
            }
        }
        Status::SUCCESS
    }
}

pub(in crate::layer::swapchain) struct Display {
    game: Arc<Factory>,
    instance: ash::Instance,
    device: ash::Device,
    lower: loader::Device,
    close: loader::Close,
    private: Arc<Private>,
    copy_family: Option<u32>,
    host_reset: bool,
    timed: bool,
    timing: bool,
    pub(in crate::layer::swapchain) wsi: khr::swapchain::DeviceFn,
    pub(in crate::layer::swapchain) guarded: guarded::Commands,
    pub(in crate::layer::swapchain) release: ReleaseImages,
    pub(in crate::layer::swapchain) wait: Option<vk::PFN_vkWaitForPresentKHR>,
    pub(in crate::layer::swapchain) wait2: Option<WaitForPresent2>,
}

impl Drop for Display {
    fn drop(&mut self) {
        // SAFETY: all registered chains retain this device through lower destruction.
        unsafe {
            (self.close)(
                self.device.handle(),
                ptr::null(),
                self.device.fp_v1_0().destroy_device,
            )
        };
    }
}

impl Display {
    pub(in crate::layer::swapchain) fn handle(&self) -> vk::Device {
        self.device.handle()
    }
    fn open(game: &Arc<Factory>, copy_family: Option<u32>, khr_release: bool) -> Result<Arc<Self>> {
        let (parent, physical) = game.parent.ok_or(UNSUPPORTED)?;
        let cb = parent.callbacks.ok_or(UNSUPPORTED)?;
        let make = cb.make.ok_or(UNSUPPORTED)?;
        let close = cb.close.ok_or(UNSUPPORTED)?;
        let family = game.compute;
        // SAFETY: the loader supplied the instance's downstream resolver.
        let instance = unsafe {
            ash::Instance::load_with(
                |n| {
                    (parent.get_proc)(parent.handle, n.as_ptr())
                        .map_or(ptr::null(), |p| p as *const _)
                },
                parent.handle,
            )
        };
        // Source format conversions require a graphics family. Both queues
        // are private to this logical device and consume no game queue slots.
        let qs: Vec<_> = [game.graphics, family]
            .into_iter()
            .chain(copy_family)
            .map(|index| {
                vk::DeviceQueueCreateInfo::default()
                    .queue_family_index(index)
                    .queue_priorities(&[1.0])
            })
            .collect();
        // SAFETY: physical is an enumerated device on this instance.
        let available = unsafe { instance.enumerate_device_extension_properties(physical)? };
        let has = |n: &std::ffi::CStr| {
            available
                .iter()
                .any(|e| e.extension_name_as_c_str().ok() == Some(n))
        };
        let (maintenance, release_name) = if khr_release && has(c"VK_KHR_swapchain_maintenance1") {
            (
                c"VK_KHR_swapchain_maintenance1",
                c"vkReleaseSwapchainImagesKHR",
            )
        } else {
            (
                c"VK_EXT_swapchain_maintenance1",
                c"vkReleaseSwapchainImagesEXT",
            )
        };
        let mut names = vec![
            khr::external_memory_fd::NAME.as_ptr(),
            khr::external_semaphore_fd::NAME.as_ptr(),
            khr::swapchain::NAME.as_ptr(),
            maintenance.as_ptr(),
            c"VK_KHR_swapchain_mutable_format".as_ptr(),
        ];
        let backend = game.backend.as_ref().ok_or(UNSUPPORTED)?;
        let matrices = backend.matrices();
        let subgroup_required = backend.subgroup_required();
        if subgroup_required && has(c"VK_EXT_subgroup_size_control") {
            names.push(c"VK_EXT_subgroup_size_control".as_ptr());
        }
        if matrices {
            names.push(khr::cooperative_matrix::NAME.as_ptr());
        }
        let uncompressed = copy_family.is_some() && game.uncompressed;
        if uncompressed {
            names.extend(crate::device::COMPRESSION.map(|n| n.as_ptr()));
        }
        if has(c"VK_EXT_hdr_metadata") {
            names.push(c"VK_EXT_hdr_metadata".as_ptr());
        }
        if has(c"VK_GOOGLE_display_timing") {
            names.push(c"VK_GOOGLE_display_timing".as_ptr());
        }
        if has(c"VK_KHR_calibrated_timestamps") {
            names.push(c"VK_KHR_calibrated_timestamps".as_ptr());
        } else if has(c"VK_EXT_calibrated_timestamps") {
            names.push(c"VK_EXT_calibrated_timestamps".as_ptr());
        }
        if names
            .iter()
            // SAFETY: all names are pointers to static C strings.
            .any(|&p| !has(unsafe { std::ffi::CStr::from_ptr(p) }))
        {
            return Err(UNSUPPORTED);
        }
        // SAFETY: all feature queries refer to the same enumerated device.
        let mut reset = vk::PhysicalDeviceHostQueryResetFeatures::default();
        let mut sizes = vk::PhysicalDeviceSubgroupSizeControlFeatures::default();
        let mut props = vk::PhysicalDeviceFeatures2::default()
            .push_next(&mut reset)
            .push_next(&mut sizes);
        // SAFETY: the feature structures are local to the query.
        unsafe {
            instance.get_physical_device_features2(physical, &mut props);
        }
        if props.features.shader_storage_image_extended_formats == 0
            || props.features.shader_storage_image_write_without_format == 0
            || (subgroup_required && sizes.subgroup_size_control == 0)
        {
            return Err(UNSUPPORTED);
        }
        let host_reset = copy_family.is_some() && reset.host_query_reset != 0;
        let features = vk::PhysicalDeviceFeatures::default()
            .shader_storage_image_extended_formats(true)
            .shader_storage_image_write_without_format(true);
        let mut timeline =
            vk::PhysicalDeviceTimelineSemaphoreFeatures::default().timeline_semaphore(true);
        let mut subgroup =
            vk::PhysicalDeviceSubgroupSizeControlFeatures::default().subgroup_size_control(true);
        let mut f16 = vk::PhysicalDeviceShaderFloat16Int8Features::default().shader_float16(true);
        let mut model = vk::PhysicalDeviceVulkanMemoryModelFeatures::default()
            .vulkan_memory_model(true)
            .vulkan_memory_model_device_scope(true);
        let mut matrix =
            vk::PhysicalDeviceCooperativeMatrixFeaturesKHR::default().cooperative_matrix(true);
        let mut m = vk::PhysicalDeviceSwapchainMaintenance1FeaturesEXT::default()
            .swapchain_maintenance1(true);
        let mut info = vk::DeviceCreateInfo::default()
            .queue_create_infos(&qs)
            .enabled_features(&features)
            .push_next(&mut timeline)
            .push_next(&mut m);
        if subgroup_required {
            info = info.push_next(&mut subgroup);
        }
        if matrices || backend.fp16() {
            info = info.push_next(&mut f16);
        }
        if matrices {
            info = info.push_next(&mut model).push_next(&mut matrix);
        }
        let mut control = vk::PhysicalDeviceImageCompressionControlFeaturesEXT::default()
            .image_compression_control(true);
        let mut swap = vk::PhysicalDeviceImageCompressionControlSwapchainFeaturesEXT::default()
            .image_compression_control_swapchain(true);
        if uncompressed {
            info = info.push_next(&mut control).push_next(&mut swap);
        }
        if host_reset {
            info = info.push_next(&mut reset);
        }
        let mut id = vk::PhysicalDevicePresentIdFeaturesKHR::default().present_id(true);
        let mut wait = vk::PhysicalDevicePresentWaitFeaturesKHR::default().present_wait(true);
        if has(c"VK_KHR_present_id") && has(c"VK_KHR_present_wait") {
            names.extend([
                c"VK_KHR_present_id".as_ptr(),
                c"VK_KHR_present_wait".as_ptr(),
            ]);
            info = info.push_next(&mut id).push_next(&mut wait);
        }
        let mut id2 = vk::PhysicalDevicePresentIdFeaturesKHR::default().present_id(true);
        let mut wait2 = vk::PhysicalDevicePresentWaitFeaturesKHR::default().present_wait(true);
        if has(c"VK_KHR_present_id2") && has(c"VK_KHR_present_wait2") {
            names.extend([
                c"VK_KHR_present_id2".as_ptr(),
                c"VK_KHR_present_wait2".as_ptr(),
            ]);
            id2.s_type = vk::StructureType::from_raw(1000479002);
            wait2.s_type = vk::StructureType::from_raw(1000480001);
            info = info.push_next(&mut id2).push_next(&mut wait2);
        }
        let mut timing = crate::features::Timing {
            s_type: vk::StructureType::from_raw(1000208000),
            p_next: ptr::null_mut(),
            timing: 0,
            absolute: 0,
            relative: 0,
        };
        if has(c"VK_EXT_present_timing")
            && has(c"VK_KHR_calibrated_timestamps")
            && has(c"VK_KHR_present_id2")
            && has(c"VK_KHR_present_wait2")
        {
            let mut props = vk::PhysicalDeviceFeatures2 {
                p_next: ptr::from_mut(&mut timing).cast(),
                ..Default::default()
            };
            // SAFETY: this feature is advertised. The feature node outlives the query.
            unsafe { instance.get_physical_device_features2(physical, &mut props) };
            if timing.timing != 0 {
                names.extend([c"VK_EXT_present_timing".as_ptr()]);
                timing.p_next = info.p_next.cast_mut();
                info.p_next = ptr::from_ref(&timing).cast();
            }
        }
        let info = info.enabled_extension_names(&names);

        let mut device = vk::Device::null();
        let mut get = None;
        // SAFETY: the loader starts below this layer. Names and feature nodes
        // live through the call and no application allocation callbacks escape.
        unsafe {
            make(
                instance.handle(),
                physical,
                &info,
                ptr::null(),
                &mut device,
                crate::layer::instance_proc,
                &mut get,
            )
            .result()?;
            let get = get.ok_or(FAILED)?;
            let resolve = |name: &std::ffi::CStr| get(device, name.as_ptr());
            let d = ash::Device::load_with(
                |n| resolve(n).map_or(ptr::null(), |p| p as *const _),
                device,
            );
            let Some(release) = resolve(release_name) else {
                close(device, ptr::null(), d.fp_v1_0().destroy_device);
                return Err(UNSUPPORTED);
            };
            let queue = d.get_device_queue(family, 0);
            let graphics = d.get_device_queue(game.graphics, 0);
            let copy = copy_family.map(|index| d.get_device_queue(index, 0));
            let private = Arc::new(
                Private::create(device, graphics, Some(queue), None)
                    .with_wsi_copy(copy)
                    .compute_wsi()
                    .expect("requested compute queue"),
            );
            let out = Arc::new(Self {
                game: game.clone(),
                device: d,
                instance,
                lower: loader::Device {
                    handle: device,
                    get_proc: get,
                    set_data: game.set_data,
                },
                close,
                private,
                copy_family,
                host_reset,
                timed: timing.absolute != 0,
                timing: timing.timing != 0,
                wsi: khr::swapchain::DeviceFn::load(|n| {
                    resolve(n).map_or(ptr::null(), |p| p as *const _)
                }),
                guarded: guarded::Commands::load(resolve),
                release: mem::transmute::<unsafe extern "system" fn(), ReleaseImages>(release),
                wait: mem::transmute::<vk::PFN_vkVoidFunction, Option<vk::PFN_vkWaitForPresentKHR>>(
                    resolve(c"vkWaitForPresentKHR"),
                ),
                wait2: mem::transmute::<vk::PFN_vkVoidFunction, Option<WaitForPresent2>>(resolve(
                    c"vkWaitForPresent2KHR",
                )),
            });
            if let Some(copy) = copy {
                (game.set_data)(device, copy.as_raw() as *mut _).result()?;
            }
            (game.set_data)(device, graphics.as_raw() as *mut _).result()?;
            (game.set_data)(device, queue.as_raw() as *mut _).result()?;
            Ok(out)
        }
    }
}

impl Factory {
    pub(in crate::layer::swapchain) fn isolate(
        self: &Arc<Self>,
        state: &State,
        app: &vk::SwapchainCreateInfoKHR<'_>,
    ) -> Option<Arc<Self>> {
        let backend = self.backend.as_ref()?;
        if !self.independent
            || self.split().is_none()
            || self.transport().is_some()
            || !backend.isolate_output()
            || !self.support.radv()
            || !(state.origins.wayland(app.surface)
                || (state.origins.known(app.surface)
                    && super::route::gamescope_wsi(|key| std::env::var_os(key)))
                || state.origins.xwayland(app.surface))
        {
            return None;
        }
        let game = state.factory.as_ref()?;
        let copy_family = self.families.separate_copy().then(|| self.families.copy());
        let display = if app.old_swapchain.is_null() {
            match Display::open(game, copy_family, state.release_khr.is_some()) {
                Ok(owner) => owner,
                Err(error) => {
                    log!("framegen-vulkan: separate presentation device unavailable ({error:?}), using game device");
                    return None;
                }
            }
        } else {
            state.displays.get(app.old_swapchain)?
        };
        if display.copy_family != copy_family
            || (!display.timing && app.flags.as_raw() & super::PRESENT_TIMING != 0)
        {
            return None;
        }
        let (instance, physical) = game.parent?;
        let mut owner = self.as_ref().clone();
        owner.device = display.device.clone();
        owner.private = display.private.clone();
        owner.get_proc = display.lower.get_proc;
        owner.host = None;
        owner.timed &= display.timed;
        // SAFETY: the same physical device supplies the timestamp period.
        unsafe {
            owner
                .backend
                .as_mut()?
                .on_display(&instance, physical, &display.lower);
            if owner.clock.is_some() {
                owner.clock = gpu::Clock::load(
                    &instance,
                    physical,
                    &display.lower,
                    [owner.graphics, owner.compute],
                    display.copy_family,
                    display.host_reset,
                );
            }
        }
        owner.display = Some(display);
        Some(Arc::new(owner))
    }

    pub(super) fn acquire_fn(&self, state: &State) -> vk::PFN_vkAcquireNextImageKHR {
        self.display
            .as_ref()
            .map_or(state.acquire, |d| d.wsi.acquire_next_image_khr)
    }
    pub(super) fn release_fn(&self, state: &State) -> Option<ReleaseImages> {
        self.display
            .as_ref()
            .map(|d| d.release)
            .or_else(|| state.release_images())
    }
    pub(super) fn present_fn(&self, state: &State) -> vk::PFN_vkQueuePresentKHR {
        self.display
            .as_ref()
            .map_or(state.lower.present, |d| d.wsi.queue_present_khr)
    }
}
