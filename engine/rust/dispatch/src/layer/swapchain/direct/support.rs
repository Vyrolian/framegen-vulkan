// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Check additions against both WSI and ordinary image creation limits.
use super::{
    first::{Ahead, Uses},
    loader, Result, FAILED, UNSUPPORTED,
};
use crate::layer::{dmabuf::Export, surface::Timing};
use ash::vk::{self, ImageUsageFlags as Usage, Result as Status};
use std::{mem, ptr, slice, time::Duration};

mod mesa;

/// One queue's requested lower swapchain and Direct budget. Only a smaller
/// retry or an unmanaged caller uses zero for the original sizing rule.
#[derive(Clone, Copy)]
pub(super) struct DisplayImages {
    pub total: u32,
    pub generated: u32,
}

impl DisplayImages {
    fn count(self, requested: u32, minimum: u32, maximum: u32, uses: Uses) -> (u32, usize) {
        let wanted = u32::from(uses.draws) * self.generated + u32::from(uses.places) * 3;
        let own = requested.max(minimum);
        // A real-only booking on Graphics keeps its automatic budget even if
        // Direct has saved overrides or fell back during creation.
        let total = if !uses.draws || self.total == 0 {
            own.saturating_add(wanted).min(8)
        } else {
            self.total
        };
        // Storage and both direct generation backends accept 64 lower images.
        // The separate game image ring still has its own limit of eight.
        let count = own.max(total.min(maximum).min(64));
        (count, reservation_count(count, minimum, wanted))
    }
}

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
    surface_modes: Option<vk::PFN_vkGetPhysicalDeviceSurfacePresentModesKHR>,
    /// Mesa can use Wayland explicit sync if the compositor offers it.
    pub(super) mesa_syncobj: bool,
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
                surface_modes: mem::transmute::<
                    vk::PFN_vkVoidFunction,
                    Option<vk::PFN_vkGetPhysicalDeviceSurfacePresentModesKHR>,
                >((instance.get_proc)(
                    instance.handle,
                    c"vkGetPhysicalDeviceSurfacePresentModesKHR".as_ptr(),
                )),
                mesa_syncobj: false,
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
            if crate::layer::LAUNCHER.get().is_some() && mesa_wayland(queries.driver()) {
                queries.mesa_syncobj = external_semaphores(instance)
                    .is_some_and(|query| exports_timeline(physical, query));
            }
            if let Ok(value) = std::env::var("MESA_VK_WSI_PRESENT_MODE") {
                queries.mesa = mesa::Override::new(
                    &value,
                    || queries.driver().map(|(_, id, _)| id),
                    || queries.surface_modes,
                );
            }
            Ok(queries)
        }
    }

    /// A declared MAILBOX is already compatible with this group. Otherwise
    /// check both the driver's mode list and the limits of the replacement.
    pub(super) fn allows_mailbox(
        &self,
        app: &vk::SwapchainCreateInfoKHR<'_>,
        declared: &[vk::PresentModeKHR],
    ) -> bool {
        use vk::PresentModeKHR as Mode;
        if self.mesa.is_some() || !self.radv() {
            return false;
        }
        if declared.contains(&Mode::MAILBOX) {
            return true;
        }
        let Some(modes) = self.surface_modes else {
            return false;
        };
        if !mesa::supported(modes, self.physical, app.surface, Mode::MAILBOX).unwrap_or(false) {
            return false;
        }
        let usage = app.image_usage | Usage::TRANSFER_DST;
        if declared.is_empty() {
            // With no dynamic modes the ordinary surface limits cover MAILBOX.
            let mut caps = vk::SurfaceCapabilitiesKHR::default();
            // SAFETY: the application owns the live surface during creation.
            return unsafe { (self.surface)(self.physical, app.surface, &mut caps) }
                == Status::SUCCESS
                && app.min_image_count >= caps.min_image_count
                && first_fits(&caps, app.min_image_count, usage);
        }
        let Some(query) = self.capabilities else {
            return false;
        };
        let mut mode = vk::SurfacePresentModeEXT::default().present_mode(Mode::MAILBOX);
        let info = vk::PhysicalDeviceSurfaceInfo2KHR::default()
            .surface(app.surface)
            .push_next(&mut mode);
        let mut compatible = [Mode::default(); 16];
        let mut list =
            vk::SurfacePresentModeCompatibilityEXT::default().present_modes(&mut compatible);
        let mut caps = vk::SurfaceCapabilities2KHR::default().push_next(&mut list);
        // SAFETY: dynamic switching requires surface maintenance. Both chains
        // and the fixed-size mode array are live throughout the query.
        let result = unsafe { query(self.physical, &info, &mut caps) };
        let caps = caps.surface_capabilities;
        let count = list.present_mode_count as usize;
        result == Status::SUCCESS
            && app.min_image_count >= caps.min_image_count
            && first_fits(&caps, app.min_image_count, usage)
            && compatible.get(..count).is_some_and(|group| {
                group.contains(&Mode::MAILBOX)
                    && declared
                        .iter()
                        .all(|m| *m == Mode::IMMEDIATE || group.contains(m))
            })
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

    pub(super) fn radv(&self) -> bool {
        matches!(self.driver(), Some((0x1002, vk::DriverId::MESA_RADV, _)))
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

    /// Bounds shared by direct reservations and optional unreserved images.
    fn image_limits(
        &self,
        app: &vk::SwapchainCreateInfoKHR<'_>,
        modes: &[vk::PresentModeKHR],
        used: vk::PresentModeKHR,
        usage: Usage,
    ) -> Option<(u32, u32)> {
        let count = app.min_image_count;
        let mut caps = vk::SurfaceCapabilitiesKHR::default();
        // SAFETY: the application owns the live surface during creation.
        unsafe { (self.surface)(self.physical, app.surface, &mut caps) }
            .result()
            .ok()?;
        if !first_fits(&caps, count, usage) {
            return None;
        }
        let mut minimum = 0;
        let mut maximum = image_limit(caps.max_image_count);
        // Giving images back needs surface maintenance, so the driver can always
        // answer for each mode. Respect all of their limits, even if a
        // particular frame uses only one. The surface alone names the largest
        // minimum of all modes, also of those that are never used here.
        let query = self.capabilities?;
        for &mode in modes.iter().chain([&used]) {
            let mut mode = vk::SurfacePresentModeEXT::default().present_mode(mode);
            let info = vk::PhysicalDeviceSurfaceInfo2KHR::default()
                .surface(app.surface)
                .push_next(&mut mode);
            let mut caps = vk::SurfaceCapabilities2KHR::default();
            // SAFETY: both chains remain live for the query. These are the
            // modes of this swapchain on the application's own surface.
            unsafe { query(self.physical, &info, &mut caps) }
                .result()
                .ok()?;
            if !first_fits(&caps.surface_capabilities, count, usage) {
                return None;
            }
            minimum = minimum.max(caps.surface_capabilities.min_image_count);
            maximum = maximum.min(image_limit(caps.surface_capabilities.max_image_count));
        }
        Some((minimum, maximum))
    }

    /// Validate the complete lower request. The game still uses the original
    /// usage and count. Leave room for the worker in every permitted mode.
    pub(super) fn ahead(
        &self,
        app: &vk::SwapchainCreateInfoKHR<'_>,
        modes: &[vk::PresentModeKHR],
        used: vk::PresentModeKHR,
        uses: Uses,
        packed: bool,
        settings: DisplayImages,
    ) -> Option<Ahead> {
        let count = app.min_image_count;
        let usage = if packed {
            app.image_usage | Usage::TRANSFER_DST | Usage::STORAGE
        } else if uses.draws {
            first_image_usage(app.image_format, app.image_usage)?
        } else {
            app.image_usage | Usage::TRANSFER_DST
        };
        let (minimum, maximum) = self.image_limits(app, modes, used, usage)?;

        // Mutable swapchains have EXTENDED_USAGE, so also check the exact
        // destination format. A compatible view alone is insufficient.
        let mut props = vk::FormatProperties2::default();
        // SAFETY: the parent instance owns this physical device.
        unsafe { self.formats?(self.physical, app.image_format, &mut props) };
        let need = if !uses.draws {
            vk::FormatFeatureFlags::TRANSFER_DST
        } else if packed {
            vk::FormatFeatureFlags::STORAGE_IMAGE | vk::FormatFeatureFlags::BLIT_DST
        } else if crate::copy::converts(app.image_format) {
            vk::FormatFeatureFlags::BLIT_DST
        } else {
            vk::FormatFeatureFlags::STORAGE_IMAGE
        };
        if !props
            .format_properties
            .optimal_tiling_features
            .contains(need)
        {
            return None;
        }
        self.check_image(
            app.image_format,
            app.image_extent,
            app.image_array_layers,
            usage,
            image_flags(app),
        )
        .ok()?;
        let (count, slots) = settings.count(count, minimum, maximum, uses);
        let automatic = app
            .min_image_count
            .max(minimum)
            .saturating_add(3 * uses.count())
            .min(8);
        (slots != 0).then_some(Ahead {
            count,
            extra: count.saturating_sub(automatic),
            usage,
            slots,
            uses,
            packed,
        })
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

fn first_image_usage(format: vk::Format, original: Usage) -> Option<Usage> {
    let transfer = original | Usage::TRANSFER_DST;
    match format {
        vk::Format::R8G8B8A8_UNORM | vk::Format::R16G16B16A16_SFLOAT => {
            Some(transfer | Usage::STORAGE)
        }
        // The generator already needs a conversion blit for these formats.
        _ if crate::copy::converts(format) => Some(transfer),
        _ => None,
    }
}

fn image_limit(maximum: u32) -> u32 {
    if maximum == 0 {
        u32::MAX
    } else {
        maximum
    }
}

/// The worker can hold one acquisition in addition to the producers.
/// Use only the requested image count and the strictest mode minimum.
fn reservation_count(count: u32, minimum: u32, wanted: u32) -> usize {
    if count < 3 || minimum == 0 || count <= minimum {
        return 0;
    }
    // Keep room for the worker even with a mode that has a larger minimum.
    (count - minimum).min(count - 2).min(wanted) as usize
}

fn first_fits(caps: &vk::SurfaceCapabilitiesKHR, count: u32, usage: Usage) -> bool {
    (caps.max_image_count == 0 || count <= caps.max_image_count)
        && caps.supported_usage_flags.contains(usage)
}

// Mirror Mesa's Wayland WSI decision only on recent AMD and Intel drivers. The factory
// already requires timeline semaphores. Older drivers can still use
// implicit synchronization even on a compositor offering syncobj.
fn mesa_wayland(driver: Option<(u32, vk::DriverId, u32)>) -> bool {
    use vk::DriverId as Id;
    matches!(driver, Some(
        (0x1002, Id::MESA_RADV, version) | (0x8086, Id::INTEL_OPEN_SOURCE_MESA, version),
    ) if vk::api_version_major(version) >= 25)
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
    fn first_output_uses_storage_only_with_matching_channels() {
        let color = Usage::COLOR_ATTACHMENT;
        let transfer = color | Usage::TRANSFER_DST;
        for format in [vk::Format::R8G8B8A8_UNORM, vk::Format::R16G16B16A16_SFLOAT] {
            assert_eq!(
                first_image_usage(format, color),
                Some(transfer | Usage::STORAGE)
            );
        }
        for format in [
            vk::Format::B8G8R8A8_UNORM,
            vk::Format::B8G8R8A8_SRGB,
            vk::Format::A2B10G10R10_UNORM_PACK32,
            vk::Format::A2R10G10B10_UNORM_PACK32,
        ] {
            assert_eq!(first_image_usage(format, color), Some(transfer));
        }
        assert_eq!(first_image_usage(vk::Format::R8G8B8A8_SRGB, color), None);
        assert_eq!(first_image_usage(vk::Format::UNDEFINED, color), None);
    }

    #[test]
    fn first_output_needs_complete_usage_support() {
        let transfer = Usage::COLOR_ATTACHMENT | Usage::TRANSFER_DST;
        let caps = vk::SurfaceCapabilitiesKHR::default()
            .min_image_count(2)
            .max_image_count(4)
            .supported_usage_flags(transfer);
        assert!(first_fits(&caps, 3, transfer));
        assert!(first_fits(&caps, 4, transfer));
        assert!(!first_fits(&caps, 5, transfer));
        assert!(!first_fits(&caps, 4, transfer | Usage::STORAGE));
        assert!(first_fits(&caps.max_image_count(0), 8, transfer));
    }

    #[test]
    fn generated_frames_leave_images_for_the_worker_and_the_display() {
        let direct_count = |requested, minimum, maximum, uses| {
            DisplayImages {
                total: 0,
                generated: 3,
            }
            .count(
                requested,
                minimum,
                maximum,
                Uses {
                    draws: true,
                    places: uses == 2,
                },
            )
        };
        assert_eq!(direct_count(3, 2, image_limit(0), 1), (6, 3));
        assert_eq!(direct_count(3, 3, image_limit(0), 1), (6, 3));
        assert_eq!(direct_count(4, 4, 8, 1), (7, 3));
        assert_eq!(direct_count(4, 2, 4, 1), (4, 2));
        assert_eq!(direct_count(5, 4, 5, 1), (5, 1));
        assert_eq!(direct_count(8, 2, 8, 1), (8, 3));
        // Without a spare, generated frames are copied.
        assert_eq!(direct_count(4, 4, 4, 1), (4, 0));
        assert_eq!(direct_count(3, 3, 3, 1), (3, 0));
        assert_eq!(direct_count(2, 1, 2, 1), (2, 0));
        // Real frames on the game's queue need images of their own.
        assert_eq!(direct_count(3, 2, image_limit(0), 2), (8, 6));
        assert_eq!(direct_count(4, 3, image_limit(0), 2), (8, 5));
        assert_eq!(direct_count(2, 2, 8, 2), (8, 6));
        assert_eq!(direct_count(3, 2, 7, 2), (7, 5));
        for uses in 1..=2 {
            for minimum in 1..=7 {
                for requested in (minimum + 1).max(3)..=8 {
                    for maximum in requested..=8 {
                        let (count, reserved) = direct_count(requested, minimum, maximum, uses);
                        assert!((requested..=maximum).contains(&count));
                        assert!((1..=3 * uses as usize).contains(&reserved));
                        assert!(reserved as u32 <= count - minimum);
                        assert!(reserved as u32 <= count - 2);
                    }
                }
            }
        }
    }

    #[test]
    fn total_includes_generated_reservations_and_leaves_room_for_the_worker() {
        let direct = Uses {
            draws: true,
            places: false,
        };
        let manual = DisplayImages {
            total: 8,
            generated: 3,
        };
        assert_eq!(manual.count(4, 3, 8, direct), (8, 3));
        assert_eq!(manual.count(4, 3, 8, Uses::default()), (4, 0));
        assert_eq!(manual.count(4, 3, 5, direct), (5, 2));
        for minimum in 1..=8 {
            for base in minimum.max(2)..=8 {
                for total in 2..=64 {
                    for generated in 0..=6 {
                        let requested = DisplayImages { total, generated };
                        let (count, slots) = requested.count(base, minimum, image_limit(0), direct);
                        assert_eq!(count, base.max(total));
                        assert_eq!(slots as u32, generated.min(count - minimum.max(2)));
                    }
                }
            }
        }
    }

    #[test]
    fn copy_ignores_saved_direct_counts_even_when_graphics_places_reals() {
        let graphics = Uses {
            draws: false,
            places: true,
        };
        for total in [2, 4, 7, 9, 64] {
            for generated in [0, 3, 6] {
                let saved = DisplayImages { total, generated };
                assert_eq!(saved.count(4, 3, 64, Uses::default()), (4, 0));
                assert_eq!(saved.count(4, 3, 64, graphics), (7, 3));
                assert_eq!(saved.count(4, 3, 5, graphics), (5, 2));
            }
        }
    }

    #[test]
    fn reservations_respect_the_worker_and_the_strictest_mode() {
        for (images, minimum, n) in [
            (2, 1, 0),
            (3, 2, 1),
            (4, 2, 2),
            (4, 3, 1),
            (4, 4, 0),
            (5, 4, 1),
            (6, 4, 2),
            (5, 2, 3),
            (5, 3, 2),
            (7, 4, 3),
            (8, 1, 3),
            (4, 0, 0),
        ] {
            assert_eq!(reservation_count(images, minimum, 3), n);
            let both = reservation_count(images, minimum, 6);
            assert!((n..=2 * n).contains(&both), "{images} {minimum} {both}");
        }
    }

    #[test]
    fn only_recent_amd_and_intel_drivers_use_the_wayland_syncobj_rule() {
        let version = vk::make_api_version(0, 25, 0, 0);
        for (vendor, driver) in [
            (0x1002, vk::DriverId::MESA_RADV),
            (0x8086, vk::DriverId::INTEL_OPEN_SOURCE_MESA),
        ] {
            assert!(mesa_wayland(Some((vendor, driver, version))));
            assert!(!mesa_wayland(Some((vendor, driver, version - 1))));
        }
        for driver in [
            None,
            Some((0x1002, vk::DriverId::AMD_PROPRIETARY, version)),
            Some((0x10de, vk::DriverId::NVIDIA_PROPRIETARY, version)),
            Some((0x10de, vk::DriverId::MESA_RADV, version)),
        ] {
            assert!(!mesa_wayland(driver));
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
            surface_modes: None,
            mesa_syncobj: false,
            properties: None,
            images: None,
            formats: None,
            capabilities: None,
            surface,
            format,
        }
    }

    #[test]
    fn mailbox_preference_needs_support_and_respects_the_driver_override() {
        use vk::PresentModeKHR as Mode;
        unsafe extern "system" fn radv(
            _: vk::PhysicalDevice,
            out: *mut vk::PhysicalDeviceProperties2<'_>,
        ) {
            // SAFETY: driver() provides the chain and the output structure.
            unsafe {
                (*out).properties.vendor_id = 0x1002;
                (*(*out)
                    .p_next
                    .cast::<vk::PhysicalDeviceDriverProperties<'_>>())
                .driver_id = vk::DriverId::MESA_RADV;
            }
        }
        unsafe extern "system" fn modes(
            _: vk::PhysicalDevice,
            _: vk::SurfaceKHR,
            count: *mut u32,
            out: *mut Mode,
        ) -> Status {
            // SAFETY: supported() has space for at least one mode.
            unsafe {
                *out = Mode::MAILBOX;
                *count = 1;
            }
            Status::SUCCESS
        }
        let mut support = queries();
        let app = vk::SwapchainCreateInfoKHR::default()
            .present_mode(Mode::IMMEDIATE)
            .min_image_count(3);
        let all = [Mode::FIFO, Mode::IMMEDIATE, Mode::MAILBOX];
        assert!(!support.allows_mailbox(&app, &all));
        support.properties = Some(radv);
        assert!(!support.allows_mailbox(&app, &[]));
        support.surface_modes = Some(modes);
        assert!(support.allows_mailbox(&app, &[]));
        assert!(support.allows_mailbox(&app, &all));
        // The pair needs a compatibility query, unavailable on this mock.
        assert!(!support.allows_mailbox(&app, &all[..2]));
        support.mesa =
            mesa::Override::new("fifo", || Some(vk::DriverId::MESA_RADV), || Some(modes));
        assert!(!support.allows_mailbox(&app, &all));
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
