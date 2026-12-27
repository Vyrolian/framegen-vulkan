// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Check additions against both WSI and ordinary image creation limits.
use super::{loader, Result, FAILED, UNSUPPORTED};
use crate::layer::{dmabuf::Export, surface::Timing};
use ash::vk::{self, ImageUsageFlags as Usage, Result as Status};
use std::{mem, ptr, slice, time::Duration};

mod mesa;

/// The formats in which the application may view its images.
///
/// # Safety
/// The creation chain and its arrays must remain readable.
pub(super) unsafe fn view_formats<'a>(app: &'a vk::SwapchainCreateInfoKHR<'_>) -> &'a [vk::Format] {
    let mut next = app.p_next.cast::<vk::BaseInStructure<'_>>();
    // SAFETY: guaranteed by the caller.
    unsafe {
        while let Some(header) = next.as_ref() {
            if header.s_type == vk::StructureType::IMAGE_FORMAT_LIST_CREATE_INFO {
                let list = &*next.cast::<vk::ImageFormatListCreateInfo<'_>>();
                if list.view_format_count == 0 || list.p_view_formats.is_null() {
                    return &[];
                }
                return slice::from_raw_parts(list.p_view_formats, list.view_format_count as usize);
            }
            next = header.p_next;
        }
    }
    &[]
}

/// The images of a swapchain with mutable format have both flags.
pub(super) fn image_flags(app: &vk::SwapchainCreateInfoKHR<'_>) -> vk::ImageCreateFlags {
    if app
        .flags
        .contains(vk::SwapchainCreateFlagsKHR::MUTABLE_FORMAT)
    {
        vk::ImageCreateFlags::MUTABLE_FORMAT | vk::ImageCreateFlags::EXTENDED_USAGE
    } else {
        vk::ImageCreateFlags::empty()
    }
}

#[derive(Clone)]
pub(super) struct Queries {
    present: vk::PFN_vkGetPhysicalDeviceSurfaceSupportKHR,
    mesa: Option<mesa::Override>,
    /// RADV can use Wayland explicit sync if the compositor offers it.
    pub(super) radv_syncobj: bool,
    properties: Option<vk::PFN_vkGetPhysicalDeviceProperties2>,
    physical: vk::PhysicalDevice,
    images: Option<vk::PFN_vkGetPhysicalDeviceImageFormatProperties2>,
    formats: Option<vk::PFN_vkGetPhysicalDeviceFormatProperties2>,
    capabilities: Option<vk::PFN_vkGetPhysicalDeviceSurfaceCapabilities2KHR>,
    surface: vk::PFN_vkGetPhysicalDeviceSurfaceCapabilitiesKHR,
    format: vk::PFN_vkGetPhysicalDeviceImageFormatProperties,
}

impl Queries {
    pub(super) unsafe fn load(
        instance: &loader::Instance,
        physical: vk::PhysicalDevice,
    ) -> Result<Self> {
        // SAFETY: these commands come from the live parent instance and
        // their exact Vulkan names determine the function signatures.
        unsafe {
            let lookup = |name: &std::ffi::CStr| {
                (instance.get_proc)(instance.handle, name.as_ptr()).ok_or(FAILED)
            };
            let mut queries = Self {
                physical,
                mesa: None,
                radv_syncobj: false,
                present: mem::transmute::<
                    unsafe extern "system" fn(),
                    vk::PFN_vkGetPhysicalDeviceSurfaceSupportKHR,
                >(lookup(c"vkGetPhysicalDeviceSurfaceSupportKHR")?),
                properties: mem::transmute::<
                    vk::PFN_vkVoidFunction,
                    Option<vk::PFN_vkGetPhysicalDeviceProperties2>,
                >((instance.get_proc)(
                    instance.handle,
                    c"vkGetPhysicalDeviceProperties2".as_ptr(),
                )),
                images: mem::transmute::<
                    vk::PFN_vkVoidFunction,
                    Option<vk::PFN_vkGetPhysicalDeviceImageFormatProperties2>,
                >((instance.get_proc)(
                    instance.handle,
                    c"vkGetPhysicalDeviceImageFormatProperties2".as_ptr(),
                )),
                formats: mem::transmute::<
                    vk::PFN_vkVoidFunction,
                    Option<vk::PFN_vkGetPhysicalDeviceFormatProperties2>,
                >((instance.get_proc)(
                    instance.handle,
                    c"vkGetPhysicalDeviceFormatProperties2".as_ptr(),
                )),
                capabilities: mem::transmute::<
                    vk::PFN_vkVoidFunction,
                    Option<vk::PFN_vkGetPhysicalDeviceSurfaceCapabilities2KHR>,
                >((instance.get_proc)(
                    instance.handle,
                    c"vkGetPhysicalDeviceSurfaceCapabilities2KHR".as_ptr(),
                )),
                surface: mem::transmute::<
                    unsafe extern "system" fn(),
                    vk::PFN_vkGetPhysicalDeviceSurfaceCapabilitiesKHR,
                >(lookup(c"vkGetPhysicalDeviceSurfaceCapabilitiesKHR")?),
                format: mem::transmute::<
                    unsafe extern "system" fn(),
                    vk::PFN_vkGetPhysicalDeviceImageFormatProperties,
                >(lookup(c"vkGetPhysicalDeviceImageFormatProperties")?),
            };
            if crate::layer::LAUNCHER.get().is_some() && radv_wayland(queries.driver()) {
                queries.radv_syncobj = external_semaphores(instance)
                    .is_some_and(|query| exports_timeline(physical, query));
            }
            if let Ok(value) = std::env::var("MESA_VK_WSI_PRESENT_MODE") {
                queries.mesa = mesa::Override::new(
                    &value,
                    || queries.driver().map(|(_, id, _)| id),
                    || {
                        mem::transmute::<
                            vk::PFN_vkVoidFunction,
                            Option<vk::PFN_vkGetPhysicalDeviceSurfacePresentModesKHR>,
                        >((instance.get_proc)(
                            instance.handle,
                            c"vkGetPhysicalDeviceSurfacePresentModesKHR".as_ptr(),
                        ))
                    },
                );
            }
            Ok(queries)
        }
    }

    pub(super) fn output_mode_override(
        &self,
        app: &vk::SwapchainCreateInfoKHR<'_>,
    ) -> Option<vk::PresentModeKHR> {
        self.mesa?.resolve(self.physical, app)
    }

    pub(super) fn presentation(&self, surface: vk::SurfaceKHR, family: u32) -> Option<bool> {
        let mut supported = 0;
        // SAFETY: both queues belong to this device and the original surface
        // is borrowed during swapchain creation.
        unsafe { (self.present)(self.physical, family, surface, &mut supported) }
            .result()
            .ok()?;
        Some(supported == vk::TRUE)
    }

    /// The stage that a present on this surface can reach at an absolute time.
    /// The driver reports one if the compositor has commit timing.
    pub(super) fn timed_stage(&self, surface: vk::SurfaceKHR) -> Option<u32> {
        let mut timing = Timing::default();
        let mut caps = vk::SurfaceCapabilities2KHR {
            p_next: ptr::from_mut(&mut timing).cast(),
            ..Default::default()
        };
        let info = vk::PhysicalDeviceSurfaceInfo2KHR::default().surface(surface);
        // SAFETY: the surface is live and the chain is correctly tagged.
        unsafe { self.capabilities?(self.physical, &info, &mut caps) }
            .result()
            .ok()?;
        timing.stage()
    }

    fn driver(&self) -> Option<(u32, vk::DriverId, u32)> {
        let query = self.properties?;
        let mut driver = vk::PhysicalDeviceDriverProperties::default();
        let mut props = vk::PhysicalDeviceProperties2::default().push_next(&mut driver);
        // SAFETY: the launcher checked Vulkan 1.2 for this device.
        unsafe { query(self.physical, &mut props) };
        let version = props.properties.driver_version;
        Some((props.properties.vendor_id, driver.driver_id, version))
    }

    pub(super) fn proprietary_nvidia(&self) -> bool {
        matches!(
            self.driver(),
            Some((0x10de, vk::DriverId::NVIDIA_PROPRIETARY, _))
        )
    }

    /// How late the driver can end a wait at its deadline. NVIDIA's driver
    /// has an exact timer. The others wait in the kernel's DRM code, which
    /// rounds the deadline up by at most two ticks.
    pub(super) fn lateness(&self) -> Duration {
        if self.proprietary_nvidia() {
            return Duration::ZERO;
        }
        let mut tick = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: a valid output pointer. The coarse clock advances once per
        // tick, and its resolution is the length of one.
        let known = unsafe { libc::clock_getres(libc::CLOCK_MONOTONIC_COARSE, &mut tick) } == 0;
        // The longest tick of Linux, 100 per second.
        let tick = if known {
            tick.tv_nsec as u64
        } else {
            10_000_000
        };
        Duration::from_nanos(tick) * 2
    }

    /// How this GPU can export output images of this kind. The device supports
    /// VK_EXT_physical_device_drm and the modifier extension.
    pub(super) fn export(&self, format: vk::Format, extent: vk::Extent2D) -> Option<Export> {
        let mut drm = vk::PhysicalDeviceDrmPropertiesEXT::default();
        let mut props = vk::PhysicalDeviceProperties2::default().push_next(&mut drm);
        // SAFETY: the physical device belongs to the live parent instance.
        unsafe { self.properties?(self.physical, &mut props) };
        if drm.has_render != vk::TRUE {
            return None;
        }
        let node = (
            drm.render_major.try_into().ok()?,
            drm.render_minor.try_into().ok()?,
        );
        let modifiers = self
            .modifiers(format)?
            .iter()
            // The other planes of a compressed layout need metadata that a
            // plain copy does not keep valid for a display.
            .filter(|m| {
                m.drm_format_modifier_plane_count == 1
                    && m.drm_format_modifier_tiling_features
                        .contains(vk::FormatFeatureFlags::TRANSFER_DST)
            })
            .map(|m| m.drm_format_modifier)
            .filter(|&m| self.exportable(format, extent, m))
            .collect();
        Some(Export { node, modifiers })
    }

    fn modifiers(&self, format: vk::Format) -> Option<Vec<vk::DrmFormatModifierPropertiesEXT>> {
        let query = self.formats?;
        let mut list = vk::DrmFormatModifierPropertiesListEXT::default();
        let mut props = vk::FormatProperties2::default().push_next(&mut list);
        // SAFETY: the physical device is live. Without an array the driver
        // only writes the count.
        unsafe { query(self.physical, format, &mut props) };
        let mut found = vec![Default::default(); list.drm_format_modifier_count as usize];
        let mut list = vk::DrmFormatModifierPropertiesListEXT::default()
            .drm_format_modifier_properties(&mut found);
        let mut props = vk::FormatProperties2::default().push_next(&mut list);
        // SAFETY: as above. The array has room for the stated count.
        unsafe { query(self.physical, format, &mut props) };
        let written = list.drm_format_modifier_count as usize;
        found.truncate(written);
        Some(found)
    }

    fn exportable(&self, format: vk::Format, extent: vk::Extent2D, modifier: u64) -> bool {
        const MEMORY: vk::ExternalMemoryHandleTypeFlags =
            vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT;
        let Some(query) = self.images else {
            return false;
        };
        let mut tiling = vk::PhysicalDeviceImageDrmFormatModifierInfoEXT::default()
            .drm_format_modifier(modifier)
            .sharing_mode(vk::SharingMode::EXCLUSIVE);
        let mut external = vk::PhysicalDeviceExternalImageFormatInfo::default().handle_type(MEMORY);
        let info = vk::PhysicalDeviceImageFormatInfo2::default()
            .push_next(&mut tiling)
            .push_next(&mut external)
            .format(format)
            .ty(vk::ImageType::TYPE_2D)
            .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
            .usage(Usage::TRANSFER_DST);
        let mut export = vk::ExternalImageFormatProperties::default();
        let mut limits = vk::ImageFormatProperties2::default().push_next(&mut export);
        // SAFETY: the physical device is live, with both chains live for the
        // call.
        if unsafe { query(self.physical, &info, &mut limits) } != Status::SUCCESS {
            return false;
        }
        let most = limits.image_format_properties.max_extent;
        extent.width <= most.width
            && extent.height <= most.height
            && export
                .external_memory_properties
                .external_memory_features
                .contains(vk::ExternalMemoryFeatureFlags::EXPORTABLE)
    }

    pub(super) fn check(&self, app: &vk::SwapchainCreateInfoKHR<'_>) -> Result<()> {
        // The original usage is already a valid application request on this
        // surface.
        let usage = app.image_usage;
        if !usage.contains(Usage::TRANSFER_DST) {
            if !matches!(
                app.present_mode,
                vk::PresentModeKHR::FIFO
                    | vk::PresentModeKHR::FIFO_RELAXED
                    | vk::PresentModeKHR::IMMEDIATE
                    | vk::PresentModeKHR::MAILBOX
            ) {
                return Err(UNSUPPORTED);
            }
            let mut caps = vk::SurfaceCapabilitiesKHR::default();
            // SAFETY: the application's surface stays live during creation.
            unsafe { (self.surface)(self.physical, app.surface, &mut caps) }.result()?;
            if !caps
                .supported_usage_flags
                .contains(usage | Usage::TRANSFER_DST)
            {
                return Err(UNSUPPORTED);
            }
        }
        for addition in [Usage::TRANSFER_DST, Usage::TRANSFER_SRC] {
            if usage.contains(addition) {
                continue;
            }
            self.check_image(
                app.image_format,
                app.image_extent,
                app.image_array_layers,
                usage | addition,
                image_flags(app),
            )?;
        }
        Ok(())
    }

    pub(super) fn check_image(
        &self,
        format: vk::Format,
        extent: vk::Extent2D,
        layers: u32,
        usage: Usage,
        flags: vk::ImageCreateFlags,
    ) -> Result<()> {
        let mut limits = vk::ImageFormatProperties::default();
        // SAFETY: the caller describes a 2D optimal image.
        unsafe {
            (self.format)(
                self.physical,
                format,
                vk::ImageType::TYPE_2D,
                vk::ImageTiling::OPTIMAL,
                usage,
                flags,
                &mut limits,
            )
        }
        .result()?;
        if limits.max_extent.width < extent.width
            || limits.max_extent.height < extent.height
            || limits.max_extent.depth < 1
            || limits.max_mip_levels < 1
            || limits.max_array_layers < layers
            || !limits.sample_counts.contains(vk::SampleCountFlags::TYPE_1)
        {
            return Err(Status::ERROR_FORMAT_NOT_SUPPORTED);
        }
        Ok(())
    }
}

// Mirror Mesa's Wayland WSI decision only on recent RADV. The factory
// already requires timeline semaphores. Older drivers can still use
// implicit synchronization even on a compositor offering syncobj.
fn radv_wayland(driver: Option<(u32, vk::DriverId, u32)>) -> bool {
    matches!(driver, Some((0x1002, vk::DriverId::MESA_RADV, version))
        if vk::api_version_major(version) >= 25)
}

unsafe fn external_semaphores(
    instance: &loader::Instance,
) -> Option<vk::PFN_vkGetPhysicalDeviceExternalSemaphoreProperties> {
    // SAFETY: the live parent instance supplies either spelling of this command.
    unsafe {
        let query = (instance.get_proc)(
            instance.handle,
            c"vkGetPhysicalDeviceExternalSemaphoreProperties".as_ptr(),
        )
        .or_else(|| {
            (instance.get_proc)(
                instance.handle,
                c"vkGetPhysicalDeviceExternalSemaphorePropertiesKHR".as_ptr(),
            )
        })?;
        Some(mem::transmute::<
            unsafe extern "system" fn(),
            vk::PFN_vkGetPhysicalDeviceExternalSemaphoreProperties,
        >(query))
    }
}

unsafe fn exports_timeline(
    physical: vk::PhysicalDevice,
    query: vk::PFN_vkGetPhysicalDeviceExternalSemaphoreProperties,
) -> bool {
    let mut timeline =
        vk::SemaphoreTypeCreateInfo::default().semaphore_type(vk::SemaphoreType::TIMELINE);
    let info = vk::PhysicalDeviceExternalSemaphoreInfo::default()
        .handle_type(vk::ExternalSemaphoreHandleTypeFlags::OPAQUE_FD)
        .push_next(&mut timeline);
    let mut properties = vk::ExternalSemaphoreProperties::default();
    // SAFETY: the parent instance owns the physical device. Both structures
    // and the timeline node are live throughout the query.
    unsafe { query(physical, &info, &mut properties) };
    properties
        .external_semaphore_features
        .contains(vk::ExternalSemaphoreFeatureFlags::EXPORTABLE)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_recent_radv_uses_the_wayland_syncobj_rule() {
        let version = vk::make_api_version(0, 25, 0, 0);
        assert!(radv_wayland(Some((
            0x1002,
            vk::DriverId::MESA_RADV,
            version
        ))));
        for driver in [
            None,
            Some((0x1002, vk::DriverId::MESA_RADV, version - 1)),
            Some((0x1002, vk::DriverId::AMD_PROPRIETARY, version)),
            Some((0x10de, vk::DriverId::NVIDIA_PROPRIETARY, version)),
            Some((0x10de, vk::DriverId::MESA_RADV, version)),
        ] {
            assert!(!radv_wayland(driver));
        }
    }

    #[test]
    fn requires_export_of_an_opaque_timeline_fd() {
        unsafe extern "system" fn query(
            physical: vk::PhysicalDevice,
            info: *const vk::PhysicalDeviceExternalSemaphoreInfo<'_>,
            out: *mut vk::ExternalSemaphoreProperties<'_>,
        ) {
            // SAFETY: exports_timeline supplies the input, its optional
            // semaphore type and a writable result for the whole call.
            unsafe {
                let info = &*info;
                let kind = info
                    .p_next
                    .cast::<vk::SemaphoreTypeCreateInfo<'_>>()
                    .as_ref();
                if info.handle_type == vk::ExternalSemaphoreHandleTypeFlags::OPAQUE_FD
                    && kind.is_some_and(|t| t.semaphore_type == vk::SemaphoreType::TIMELINE)
                {
                    (*out).external_semaphore_features = if physical.is_null() {
                        vk::ExternalSemaphoreFeatureFlags::IMPORTABLE
                    } else {
                        vk::ExternalSemaphoreFeatureFlags::EXPORTABLE
                    };
                }
            }
        }
        use ash::vk::Handle;
        // SAFETY: the stub uses the handle only to select a result.
        unsafe {
            assert!(!exports_timeline(vk::PhysicalDevice::null(), query));
            assert!(exports_timeline(vk::PhysicalDevice::from_raw(1), query));
        }
    }

    unsafe extern "system" fn surface(
        _: vk::PhysicalDevice,
        _: vk::SurfaceKHR,
        out: *mut vk::SurfaceCapabilitiesKHR,
    ) -> Status {
        // SAFETY: the query supplies initialized, writable output.
        unsafe {
            (*out).supported_usage_flags = Usage::COLOR_ATTACHMENT | Usage::TRANSFER_DST;
        }
        Status::SUCCESS
    }

    unsafe extern "system" fn format(
        _: vk::PhysicalDevice,
        _: vk::Format,
        _: vk::ImageType,
        _: vk::ImageTiling,
        usage: Usage,
        _: vk::ImageCreateFlags,
        out: *mut vk::ImageFormatProperties,
    ) -> Status {
        let extent = match usage & (Usage::TRANSFER_SRC | Usage::TRANSFER_DST) {
            Usage::TRANSFER_SRC => vk::Extent3D {
                width: 20,
                height: 10,
                depth: 1,
            },
            Usage::TRANSFER_DST => vk::Extent3D {
                width: 10,
                height: 20,
                depth: 1,
            },
            _ => return Status::ERROR_UNKNOWN,
        };
        // SAFETY: the query supplies writable output.
        unsafe {
            out.write(
                vk::ImageFormatProperties::default()
                    .max_extent(extent)
                    .max_mip_levels(1)
                    .max_array_layers(1)
                    .sample_counts(vk::SampleCountFlags::TYPE_1),
            );
        }
        Status::SUCCESS
    }

    unsafe extern "system" fn present(
        _: vk::PhysicalDevice,
        family: u32,
        _: vk::SurfaceKHR,
        out: *mut vk::Bool32,
    ) -> Status {
        if family > 1 {
            return Status::ERROR_SURFACE_LOST_KHR;
        }
        // SAFETY: the query supplies writable output.
        unsafe { out.write(family) };
        Status::SUCCESS
    }

    fn queries() -> Queries {
        Queries {
            physical: vk::PhysicalDevice::null(),
            present,
            mesa: None,
            radv_syncobj: false,
            properties: None,
            images: None,
            formats: None,
            capabilities: None,
            surface,
            format,
        }
    }

    #[test]
    fn surface_loss_is_distinct_from_negative_support() {
        let queries = queries();
        let check = |family| queries.presentation(vk::SurfaceKHR::null(), family);
        assert_eq!(check(0), Some(false));
        assert_eq!(check(1), Some(true));
        assert_eq!(check(2), None);
        assert!(!queries.proprietary_nvidia());
    }

    #[test]
    fn mutable_swapchains_pass_on_their_flags_and_formats() {
        let formats = [vk::Format::R8G8B8A8_UNORM, vk::Format::R8G8B8A8_SRGB];
        let mut latency = vk::SwapchainLatencyCreateInfoNV::default();
        let mut list = vk::ImageFormatListCreateInfo::default().view_formats(&formats);
        let app = vk::SwapchainCreateInfoKHR::default();
        // SAFETY: all nodes and arrays live through each read.
        unsafe {
            assert_eq!(view_formats(&app), []);
            assert_eq!(image_flags(&app), vk::ImageCreateFlags::empty());
            let app = app
                .flags(vk::SwapchainCreateFlagsKHR::MUTABLE_FORMAT)
                .push_next(&mut list)
                .push_next(&mut latency);
            assert_eq!(view_formats(&app), formats);
            assert_eq!(
                image_flags(&app),
                vk::ImageCreateFlags::MUTABLE_FORMAT | vk::ImageCreateFlags::EXTENDED_USAGE
            );
            let mut empty = vk::ImageFormatListCreateInfo::default();
            let app = vk::SwapchainCreateInfoKHR::default().push_next(&mut empty);
            assert_eq!(view_formats(&app), []);
        }
    }

    #[test]
    fn color_only_checks_source_and_destination_limits_separately() {
        let queries = queries();
        let check = |width, height| {
            queries.check(
                &vk::SwapchainCreateInfoKHR::default()
                    .image_array_layers(1)
                    .image_usage(Usage::COLOR_ATTACHMENT)
                    .image_extent(vk::Extent2D { width, height }),
            )
        };
        assert_eq!(check(10, 10), Ok(()));
        assert_eq!(check(11, 10), Err(Status::ERROR_FORMAT_NOT_SUPPORTED));
        assert_eq!(check(10, 11), Err(Status::ERROR_FORMAT_NOT_SUPPORTED));
    }
}

#[derive(Clone, Copy)]
pub(super) struct Host {
    pub counter: vk::PFN_vkGetSemaphoreCounterValue,
    pub import: vk::PFN_vkImportSemaphoreFdKHR,
}

impl Host {
    pub(super) unsafe fn load(
        instance: &loader::Instance,
        physical: vk::PhysicalDevice,
        device: &loader::Device,
    ) -> Option<Self> {
        if crate::layer::LAUNCHER.get().is_none()
            || std::env::var("FGVK_HOST_ACQUIRE").as_deref() == Ok("0")
        {
            return None;
        }
        // SAFETY: resolve only against the parent and provisioned device.
        // A binary SYNC_FD import must be supported by this physical device.
        unsafe {
            let query = external_semaphores(instance)?;
            let info = vk::PhysicalDeviceExternalSemaphoreInfo::default()
                .handle_type(vk::ExternalSemaphoreHandleTypeFlags::SYNC_FD);
            let mut properties = vk::ExternalSemaphoreProperties::default();
            query(physical, &info, &mut properties);
            if !properties
                .external_semaphore_features
                .contains(vk::ExternalSemaphoreFeatureFlags::IMPORTABLE)
            {
                return None;
            }
            let counter =
                (device.get_proc)(device.handle, c"vkGetSemaphoreCounterValueKHR".as_ptr())
                    .or_else(|| {
                        (device.get_proc)(device.handle, c"vkGetSemaphoreCounterValue".as_ptr())
                    })?;
            let import = (device.get_proc)(device.handle, c"vkImportSemaphoreFdKHR".as_ptr())?;
            Some(Self {
                counter: mem::transmute::<
                    unsafe extern "system" fn(),
                    vk::PFN_vkGetSemaphoreCounterValue,
                >(counter),
                import: mem::transmute::<unsafe extern "system" fn(), vk::PFN_vkImportSemaphoreFdKHR>(
                    import,
                ),
            })
        }
    }
}
