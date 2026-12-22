// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Check additions against both WSI and ordinary image creation limits.
use super::{loader, Result, FAILED, UNSUPPORTED};
use crate::layer::surface::Timing;
use ash::vk::{self, ImageUsageFlags as Usage, Result as Status};
use std::{mem, ptr};

#[derive(Clone)]
pub(super) struct Queries {
    present: vk::PFN_vkGetPhysicalDeviceSurfaceSupportKHR,
    properties: Option<vk::PFN_vkGetPhysicalDeviceProperties2>,
    physical: vk::PhysicalDevice,
    images: Option<vk::PFN_vkGetPhysicalDeviceImageFormatProperties2>,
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
            Ok(Self {
                physical,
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
            })
        }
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

    pub(super) fn proprietary_nvidia(&self) -> bool {
        let Some(query) = self.properties else {
            return false;
        };
        let mut driver = vk::PhysicalDeviceDriverProperties::default();
        let mut props = vk::PhysicalDeviceProperties2::default().push_next(&mut driver);
        // SAFETY: the launcher checked Vulkan 1.2 for this device.
        unsafe { query(self.physical, &mut props) };
        props.properties.vendor_id == 0x10de && driver.driver_id == vk::DriverId::NVIDIA_PROPRIETARY
    }

    /// The render node that can export output images of this kind. The device
    /// supports VK_EXT_physical_device_drm and the modifier extension.
    pub(super) fn export_node(
        &self,
        format: vk::Format,
        extent: vk::Extent2D,
    ) -> Option<(u32, u32)> {
        const MEMORY: vk::ExternalMemoryHandleTypeFlags =
            vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT;
        let mut drm = vk::PhysicalDeviceDrmPropertiesEXT::default();
        let mut props = vk::PhysicalDeviceProperties2::default().push_next(&mut drm);
        // SAFETY: the physical device belongs to the live parent instance.
        unsafe { self.properties?(self.physical, &mut props) };
        if drm.has_render != vk::TRUE {
            return None;
        }
        let mut tiling = vk::PhysicalDeviceImageDrmFormatModifierInfoEXT::default()
            .drm_format_modifier(crate::layer::dmabuf::MODIFIER)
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
        // SAFETY: as above, with both chains live for the call.
        unsafe { self.images?(self.physical, &info, &mut limits) }
            .result()
            .ok()?;
        let most = limits.image_format_properties.max_extent;
        let exportable = export
            .external_memory_properties
            .external_memory_features
            .contains(vk::ExternalMemoryFeatureFlags::EXPORTABLE);
        let node = (
            drm.render_major.try_into().ok()?,
            drm.render_minor.try_into().ok()?,
        );
        (exportable && extent.width <= most.width && extent.height <= most.height).then_some(node)
    }

    pub(super) fn check(&self, app: &vk::SwapchainCreateInfoKHR<'_>) -> Result<()> {
        // The supported flags imply no VkImageCreateFlags. The original
        // usage is already a valid application request on this surface.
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
    ) -> Result<()> {
        let mut limits = vk::ImageFormatProperties::default();
        // SAFETY: the caller supplies a 2D optimal image with no creation flags.
        unsafe {
            (self.format)(
                self.physical,
                format,
                vk::ImageType::TYPE_2D,
                vk::ImageTiling::OPTIMAL,
                usage,
                vk::ImageCreateFlags::empty(),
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

#[cfg(test)]
mod tests {
    use super::*;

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
            properties: None,
            images: None,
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
            let query: vk::PFN_vkGetPhysicalDeviceExternalSemaphoreProperties = mem::transmute(
                (instance.get_proc)(
                    instance.handle,
                    c"vkGetPhysicalDeviceExternalSemaphoreProperties".as_ptr(),
                )
                .or_else(|| {
                    (instance.get_proc)(
                        instance.handle,
                        c"vkGetPhysicalDeviceExternalSemaphorePropertiesKHR".as_ptr(),
                    )
                })?,
            );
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
