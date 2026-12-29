// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Lower device discovery. The dispatch table is specific to one instance.
use crate::{device::Setup, extensions::SurfaceSupport, loader::Instance, queues::Settings};
use ash::vk::{self, Result as Status};
use std::{ffi::CStr, mem, ptr};

const FAILED: Status = Status::ERROR_INITIALIZATION_FAILED;
const OOM: Status = Status::ERROR_OUT_OF_HOST_MEMORY;

mod sleet;

pub struct Commands {
    families: vk::PFN_vkGetPhysicalDeviceQueueFamilyProperties,
    families2: Option<vk::PFN_vkGetPhysicalDeviceQueueFamilyProperties2>,
    extensions: vk::PFN_vkEnumerateDeviceExtensionProperties,
    properties: Option<vk::PFN_vkGetPhysicalDeviceProperties2>,
    features: Option<vk::PFN_vkGetPhysicalDeviceFeatures2>,
    pub(crate) create: vk::PFN_vkCreateDevice,
}

/// What one card and its driver say about themselves.
#[derive(Default)]
pub struct Physical {
    pub handle: vk::PhysicalDevice,
    pub name: Option<String>,
    pub vendor: u32,
    pub device: u32,
    pub driver: vk::DriverId,
    pub driver_version: u32,
    pub api_version: u32,
    pub families: Vec<vk::QueueFamilyProperties>,
    pub extensions: Vec<vk::ExtensionProperties>,
    pub features: Features,
}

/// The features that the layer asks about. All false below Vulkan 1.2.
#[derive(Clone, Copy, Debug, Default)]
pub struct Features {
    pub extended_storage: bool,
    pub timeline: bool,
    pub float16: bool,
    pub host_query_reset: bool,
    pub maintenance: bool,
    /// Both controls of COMPRESSION.
    pub compression: bool,
}

pub(crate) enum NvidiaOutput {
    Graphics,
    Proprietary,
}

impl Physical {
    /// What the renderer cannot do without.
    pub(crate) fn supported(&self, fp16: bool) -> bool {
        let f = &self.features;
        f.extended_storage && f.timeline && (!fp16 || f.float16)
    }

    /// None with Mesa's driver, except on the old chips that keep to graphics.
    pub(crate) fn nvidia_output(&self) -> Option<NvidiaOutput> {
        if self.vendor != 0x10de || self.api_version < vk::API_VERSION_1_2 {
            return None;
        }
        if Settings::legacy_nvidia(self.device) {
            return Some(NvidiaOutput::Graphics);
        }
        (self.driver == vk::DriverId::NVIDIA_PROPRIETARY).then_some(NvidiaOutput::Proprietary)
    }

    /// Whether Mesa's transfer queue can copy into display images, and if so
    /// whether they have to be created without compression.
    pub(crate) fn mesa_copy(&self) -> Option<bool> {
        if self.api_version < vk::API_VERSION_1_2 {
            return None;
        }
        match (self.vendor, self.driver) {
            (0x8086, vk::DriverId::INTEL_OPEN_SOURCE_MESA) | (0x10de, vk::DriverId::MESA_NVK) => {
                Some(false)
            }
            (0x1002, vk::DriverId::MESA_RADV) => {
                let named = crate::device::COMPRESSION
                    .map(|name| crate::extensions::has(&self.extensions, name));
                radv_uncompressed(vk::api_version_major(self.driver_version), named)
                    .filter(|uncompressed| !uncompressed || self.features.compression)
            }
            _ => None,
        }
    }
}

/// RADV's copy engine leaves the display metadata of a compressed image stale
/// up to RDNA3, so display images need the control for swapchains there. From
/// RDNA4 on it reads and writes compressed images itself. Since version 26 the
/// driver tells these cards apart by not offering any control for them.
/// `named` are the extensions of COMPRESSION, in that order.
fn radv_uncompressed(major: u32, named: [bool; 2]) -> Option<bool> {
    match named {
        [true, true] => Some(true),
        [false, false] if major >= 26 => Some(false),
        _ => None,
    }
}

impl Commands {
    /// # Safety
    /// The instance must be live and its lower resolver must return the
    /// function type corresponding to each requested Vulkan command.
    /// Pass the instance's requested Vulkan API version, or zero if omitted.
    pub unsafe fn load(instance: &Instance, api_version: u32) -> Result<Self, Status> {
        let resolve = |name: &CStr| {
            // SAFETY: lookup through the owning instance with a C string.
            unsafe { (instance.get_proc)(instance.handle, name.as_ptr()) }
        };
        let promoted = |core: &CStr, khr: &CStr| {
            if api_version >= vk::API_VERSION_1_1 {
                resolve(core).or_else(|| resolve(khr))
            } else {
                resolve(khr)
            }
        };
        // SAFETY: each cast matches the named command, including its promoted alias.
        unsafe {
            Ok(Self {
                families: mem::transmute::<
                    unsafe extern "system" fn(),
                    vk::PFN_vkGetPhysicalDeviceQueueFamilyProperties,
                >(
                    resolve(c"vkGetPhysicalDeviceQueueFamilyProperties").ok_or(FAILED)?
                ),
                families2: mem::transmute::<
                    vk::PFN_vkVoidFunction,
                    Option<vk::PFN_vkGetPhysicalDeviceQueueFamilyProperties2>,
                >(promoted(
                    c"vkGetPhysicalDeviceQueueFamilyProperties2",
                    c"vkGetPhysicalDeviceQueueFamilyProperties2KHR",
                )),
                extensions: mem::transmute::<
                    unsafe extern "system" fn(),
                    vk::PFN_vkEnumerateDeviceExtensionProperties,
                >(
                    resolve(c"vkEnumerateDeviceExtensionProperties").ok_or(FAILED)?
                ),
                properties: mem::transmute::<
                    vk::PFN_vkVoidFunction,
                    Option<vk::PFN_vkGetPhysicalDeviceProperties2>,
                >(promoted(
                    c"vkGetPhysicalDeviceProperties2",
                    c"vkGetPhysicalDeviceProperties2KHR",
                )),
                features: mem::transmute::<
                    vk::PFN_vkVoidFunction,
                    Option<vk::PFN_vkGetPhysicalDeviceFeatures2>,
                >(promoted(
                    c"vkGetPhysicalDeviceFeatures2",
                    c"vkGetPhysicalDeviceFeatures2KHR",
                )),
                create: mem::transmute::<unsafe extern "system" fn(), vk::PFN_vkCreateDevice>(
                    resolve(c"vkCreateDevice").ok_or(FAILED)?,
                ),
            })
        }
    }

    /// # Safety
    /// The physical device and the instance used for lookup must still be
    /// live, and the handle must have been enumerated by that instance.
    pub unsafe fn inspect(&self, handle: vk::PhysicalDevice) -> Result<Physical, Status> {
        let mut count = 0;
        // SAFETY: lower count query for the supplied physical device.
        unsafe { (self.families)(handle, &mut count, ptr::null_mut()) };
        if count == 0 {
            return Err(FAILED);
        }
        let mut families = Vec::new();
        families
            .try_reserve_exact(count as usize)
            .map_err(|_| OOM)?;
        families.resize(count as usize, vk::QueueFamilyProperties::default());
        // SAFETY: storage spans the entire lower count.
        unsafe { (self.families)(handle, &mut count, families.as_mut_ptr()) };
        if count == 0 || count as usize > families.len() {
            return Err(FAILED);
        }
        families.truncate(count as usize);
        let mut card = Physical {
            handle,
            families,
            ..Physical::default()
        };
        if let Some(query) = self.properties {
            let mut driver = vk::PhysicalDeviceDriverProperties::default();
            let mut props = vk::PhysicalDeviceProperties2::default().push_next(&mut driver);
            // SAFETY: a live physical device and an initialized output chain.
            // A driver that does not know the node leaves it alone.
            unsafe { query(handle, &mut props) };
            let props = props.properties;
            let name = props.device_name_as_c_str().ok();
            card.name = name.and_then(|s| s.to_str().ok()).map(str::to_owned);
            card.vendor = props.vendor_id;
            card.device = props.device_id;
            card.driver = driver.driver_id;
            card.driver_version = props.driver_version;
            card.api_version = props.api_version;
        }
        if let Some(query) = self
            .features
            .filter(|_| card.api_version >= vk::API_VERSION_1_2)
        {
            let mut core = vk::PhysicalDeviceVulkan12Features::default();
            let mut maintenance = vk::PhysicalDeviceSwapchainMaintenance1FeaturesEXT::default();
            let mut images = vk::PhysicalDeviceImageCompressionControlFeaturesEXT::default();
            let mut swapchains =
                vk::PhysicalDeviceImageCompressionControlSwapchainFeaturesEXT::default();
            let mut all = vk::PhysicalDeviceFeatures2::default()
                .push_next(&mut swapchains)
                .push_next(&mut images)
                .push_next(&mut maintenance)
                .push_next(&mut core);
            // SAFETY: as for the properties. A feature of an extension that
            // the device does not have stays false.
            unsafe { query(handle, &mut all) };
            card.features = Features {
                extended_storage: all.features.shader_storage_image_extended_formats == vk::TRUE,
                timeline: core.timeline_semaphore == vk::TRUE,
                float16: core.shader_float16 == vk::TRUE,
                host_query_reset: core.host_query_reset == vk::TRUE,
                maintenance: maintenance.swapchain_maintenance1 == vk::TRUE,
                compression: images.image_compression_control == vk::TRUE
                    && swapchains.image_compression_control_swapchain == vk::TRUE,
            };
        }
        // SAFETY: device and extension query share the same parent.
        card.extensions = unsafe { enumerate(handle, self.extensions)? };
        Ok(card)
    }

    /// Answer the application's queue family query, less the private queue
    /// that [`Settings::advertise`] holds back. Device creation reads the
    /// unmodified lower counts through inspect.
    ///
    /// # Safety
    /// Same contract as vkGetPhysicalDeviceQueueFamilyProperties.
    pub(crate) unsafe fn advertise(
        &self,
        handle: vk::PhysicalDevice,
        count: *mut u32,
        data: *mut vk::QueueFamilyProperties,
        settings: impl FnOnce(&Physical) -> Settings,
    ) {
        // SAFETY: forwarded unchanged. The driver returns the length of the
        // prefix it wrote in count.
        unsafe {
            (self.families)(handle, count, data);
            if data.is_null() || *count == 0 {
                return;
            }
            if let Ok(card) = self.inspect(handle) {
                let families = std::slice::from_raw_parts_mut(data, *count as usize);
                settings(&card).advertise(card.vendor, families);
            }
        }
    }

    /// # Safety
    /// Same contract as vkGetPhysicalDeviceQueueFamilyProperties2.
    pub(crate) unsafe fn advertise2(
        &self,
        handle: vk::PhysicalDevice,
        count: *mut u32,
        data: *mut vk::QueueFamilyProperties2<'_>,
        settings: impl FnOnce(&Physical) -> Settings,
    ) {
        let Some(query) = self.families2 else { return };
        // SAFETY: as in advertise. The output chains are left alone.
        unsafe {
            query(handle, count, data.cast());
            if data.is_null() || *count == 0 {
                return;
            }
            if let Ok(card) = self.inspect(handle) {
                let families = std::slice::from_raw_parts_mut(data, *count as usize);
                settings(&card).advertise(
                    card.vendor,
                    families.iter_mut().map(|f| &mut f.queue_family_properties),
                );
            }
        }
    }

    pub(crate) fn has_families2(&self) -> bool {
        self.families2.is_some()
    }

    pub fn setup<'a>(
        &self,
        device: &'a Physical,
        surface: SurfaceSupport,
        active: bool,
        settings: Settings,
    ) -> Setup<'a> {
        Setup {
            parent_create: Some(self.create),
            physical: device.handle,
            active,
            settings,
            vendor: device.vendor,
            families: &device.families,
            extensions: &device.extensions,
            surface,
        }
    }
}

unsafe fn enumerate(
    physical: vk::PhysicalDevice,
    query: vk::PFN_vkEnumerateDeviceExtensionProperties,
) -> Result<Vec<vk::ExtensionProperties>, Status> {
    for _ in 0..3 {
        let mut count = 0;
        // SAFETY: lower query for all device extensions without a layer filter.
        let result = unsafe { query(physical, ptr::null(), &mut count, ptr::null_mut()) };
        if result != Status::SUCCESS {
            return Err(result);
        }
        if count > 4096 {
            return Err(FAILED);
        }
        let mut entries = Vec::new();
        if count == 0 {
            return Ok(entries);
        }
        entries.try_reserve_exact(count as usize).map_err(|_| OOM)?;
        entries.resize(count as usize, vk::ExtensionProperties::default());
        // SAFETY: the whole reported capacity is initialized.
        let result = unsafe { query(physical, ptr::null(), &mut count, entries.as_mut_ptr()) };
        match result {
            Status::SUCCESS if count as usize <= entries.len() => {
                entries.truncate(count as usize);
                return Ok(entries);
            }
            Status::SUCCESS => return Err(FAILED),
            Status::INCOMPLETE => continue,
            error => return Err(error),
        }
    }
    Err(Status::INCOMPLETE)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ash::vk::Handle;
    use std::{cell::Cell, ffi::c_char};

    thread_local! {
        static ATTEMPTS: Cell<u32> = const { Cell::new(0) };
        static INCOMPLETE: Cell<u32> = const { Cell::new(0) };
        static LIMIT: Cell<u32> = const { Cell::new(2) };
        static FAIL: Cell<Status> = const { Cell::new(Status::SUCCESS) };
        static OPTIONAL: Cell<bool> = const { Cell::new(true) };
        static CORE_QUERIES: Cell<u32> = const { Cell::new(0) };
        static FAMILY_COUNT: Cell<u32> = const { Cell::new(1) };
        static API: Cell<u32> = const { Cell::new(vk::API_VERSION_1_2) };
    }

    #[test]
    fn only_cards_without_any_control_copy_into_compressed_display_images() {
        // RDNA3 and older: both controls from Mesa 26.2, one before.
        assert_eq!(radv_uncompressed(26, [true, true]), Some(true));
        assert_eq!(radv_uncompressed(26, [true, false]), None);
        assert_eq!(radv_uncompressed(25, [true, false]), None);
        // RDNA4 has none. An older driver without them can be any card.
        assert_eq!(radv_uncompressed(26, [false, false]), Some(false));
        assert_eq!(radv_uncompressed(25, [false, false]), None);
        assert_eq!(radv_uncompressed(26, [false, true]), None);
    }

    unsafe extern "system" fn extensions(
        _: vk::PhysicalDevice,
        layer: *const c_char,
        count: *mut u32,
        entries: *mut vk::ExtensionProperties,
    ) -> Status {
        if !layer.is_null() {
            return Status::ERROR_LAYER_NOT_PRESENT;
        }
        // SAFETY: the helper supplies a writable count and a matching array.
        unsafe {
            if entries.is_null() {
                ATTEMPTS.set(ATTEMPTS.get() + 1);
                *count = LIMIT.get();
                return Status::SUCCESS;
            }
            if ATTEMPTS.get() <= INCOMPLETE.get() {
                return Status::INCOMPLETE;
            }
            if FAIL.get() != Status::SUCCESS {
                return FAIL.get();
            }
            if *count < 1 {
                return Status::INCOMPLETE;
            }
            *count = 1;
            (*entries).spec_version = 7;
        }
        Status::SUCCESS
    }

    unsafe extern "system" fn families(
        _: vk::PhysicalDevice,
        count: *mut u32,
        data: *mut vk::QueueFamilyProperties,
    ) {
        // SAFETY: only the first allocated entry is touched, even for the
        // deliberate invalid returned count.
        unsafe {
            if data.is_null() {
                *count = 2;
            } else {
                (*data).queue_count = 4;
                *count = FAMILY_COUNT.get();
            }
        }
    }

    unsafe extern "system" fn properties(
        _: vk::PhysicalDevice,
        props: *mut vk::PhysicalDeviceProperties2<'_>,
    ) {
        // SAFETY: a valid output was supplied by inspect.
        unsafe {
            (*props).properties.vendor_id = 0x1002;
            (*props).properties.api_version = API.get();
        }
    }

    unsafe extern "system" fn features(
        _: vk::PhysicalDevice,
        features: *mut vk::PhysicalDeviceFeatures2<'_>,
    ) {
        // SAFETY: every node starts with the common header, and its tag fixes
        // the type.
        unsafe {
            (*features).features.shader_storage_image_extended_formats = vk::TRUE;
            let mut node = (*features).p_next.cast::<vk::BaseOutStructure<'_>>();
            while !node.is_null() {
                match (*node).s_type {
                    vk::StructureType::PHYSICAL_DEVICE_VULKAN_1_2_FEATURES => {
                        (*node.cast::<vk::PhysicalDeviceVulkan12Features<'_>>())
                            .timeline_semaphore = vk::TRUE;
                    }
                    vk::StructureType::PHYSICAL_DEVICE_SWAPCHAIN_MAINTENANCE_1_FEATURES_EXT => {
                        (*node.cast::<vk::PhysicalDeviceSwapchainMaintenance1FeaturesEXT<'_>>())
                            .swapchain_maintenance1 = vk::TRUE;
                    }
                    _ => {}
                }
                node = (*node).p_next;
            }
        };
    }

    unsafe extern "system" fn amd_families(
        _: vk::PhysicalDevice,
        count: *mut u32,
        data: *mut vk::QueueFamilyProperties,
    ) {
        // SAFETY: the test supplies two entries.
        unsafe {
            *count = 2;
            if !data.is_null() {
                for (i, (flags, queues)) in
                    [(vk::QueueFlags::GRAPHICS, 1), (vk::QueueFlags::COMPUTE, 4)]
                        .into_iter()
                        .enumerate()
                {
                    let family = &mut *data.add(i);
                    family.queue_flags = flags;
                    family.queue_count = queues;
                    family.timestamp_valid_bits = 64;
                }
            }
        }
    }

    unsafe extern "system" fn amd_families2(
        device: vk::PhysicalDevice,
        count: *mut u32,
        data: *mut vk::QueueFamilyProperties2<'_>,
    ) {
        let mut plain = [vk::QueueFamilyProperties::default(); 2];
        // SAFETY: the test supplies two entries.
        unsafe {
            amd_families(device, count, plain.as_mut_ptr());
            if !data.is_null() {
                for (i, family) in plain.into_iter().enumerate() {
                    (*data.add(i)).queue_family_properties = family;
                }
            }
        }
    }

    #[test]
    fn the_application_sees_one_amd_compute_queue_less() {
        let commands = Commands {
            families: amd_families,
            families2: Some(amd_families2),
            extensions,
            properties: Some(properties),
            features: None,
            create,
        };
        let settings = Settings {
            provisioned: true,
            worker_requested: true,
            compute_present: true,
            ..Settings::default()
        };
        let device = vk::PhysicalDevice::from_raw(2);
        let mut plain = [vk::QueueFamilyProperties::default(); 2];
        let mut extended = [vk::QueueFamilyProperties2::default(); 2];
        let mut count = 0;
        // SAFETY: the fake commands write at most two entries.
        unsafe {
            commands.advertise(device, &mut count, ptr::null_mut(), |_| panic!("a count"));
            assert_eq!(count, 2);
            commands.advertise(device, &mut count, plain.as_mut_ptr(), |_| settings);
            commands.advertise2(device, &mut count, extended.as_mut_ptr(), |_| settings);
        }
        assert_eq!(plain.map(|f| f.queue_count), [1, 3]);
        assert_eq!(
            extended.map(|f| f.queue_family_properties.queue_count),
            [1, 3]
        );
    }

    unsafe extern "system" fn create(
        _: vk::PhysicalDevice,
        _: *const vk::DeviceCreateInfo<'_>,
        _: *const vk::AllocationCallbacks<'_>,
        _: *mut vk::Device,
    ) -> Status {
        FAILED
    }

    unsafe extern "system" fn resolve(
        instance: vk::Instance,
        name: *const c_char,
    ) -> vk::PFN_vkVoidFunction {
        if instance.as_raw() != 1 {
            return None;
        }
        // SAFETY: lookup passes static names and restores the named type.
        unsafe {
            match CStr::from_ptr(name).to_bytes() {
                b"vkGetPhysicalDeviceQueueFamilyProperties" => Some(mem::transmute::<
                    vk::PFN_vkGetPhysicalDeviceQueueFamilyProperties,
                    unsafe extern "system" fn(),
                >(families)),
                b"vkEnumerateDeviceExtensionProperties" => Some(mem::transmute::<
                    vk::PFN_vkEnumerateDeviceExtensionProperties,
                    unsafe extern "system" fn(),
                >(extensions)),
                b"vkGetPhysicalDeviceProperties2" | b"vkGetPhysicalDeviceFeatures2" => {
                    CORE_QUERIES.set(CORE_QUERIES.get() + 1);
                    None
                }
                b"vkGetPhysicalDeviceProperties2KHR" if OPTIONAL.get() => {
                    Some(mem::transmute::<
                        vk::PFN_vkGetPhysicalDeviceProperties2,
                        unsafe extern "system" fn(),
                    >(properties))
                }
                b"vkGetPhysicalDeviceFeatures2KHR" if OPTIONAL.get() => {
                    Some(mem::transmute::<
                        vk::PFN_vkGetPhysicalDeviceFeatures2,
                        unsafe extern "system" fn(),
                    >(features))
                }
                b"vkCreateDevice" => Some(mem::transmute::<
                    vk::PFN_vkCreateDevice,
                    unsafe extern "system" fn(),
                >(create)),
                _ => None,
            }
        }
    }

    #[test]
    fn attached_requires_physical_12_and_checks_fp16_independently() {
        let parent = Instance {
            handle: vk::Instance::from_raw(1),
            get_proc: resolve,
        };
        OPTIONAL.set(true);
        // SAFETY: the fake device exposes timelines and extended storage only.
        unsafe {
            let commands = Commands::load(&parent, vk::API_VERSION_1_2).unwrap();
            let inspect = || commands.inspect(vk::PhysicalDevice::from_raw(7)).unwrap();
            let mut physical = inspect();
            assert!(physical.supported(false));
            assert!(!physical.supported(true));
            physical.features.float16 = true;
            assert!(physical.supported(true));
            API.set(vk::API_VERSION_1_1);
            assert!(!inspect().supported(false));
            API.set(vk::API_VERSION_1_2);
        }
    }

    #[test]
    fn version_one_clients_only_request_enabled_extension_aliases() {
        let parent = Instance {
            handle: vk::Instance::from_raw(1),
            get_proc: resolve,
        };
        OPTIONAL.set(true);
        for (api, expected) in [(0, 0), (vk::API_VERSION_1_0, 0), (vk::API_VERSION_1_1, 2)] {
            CORE_QUERIES.set(0);
            // SAFETY: fake resolver exposes both KHR aliases.
            let commands = unsafe { Commands::load(&parent, api) }.unwrap();
            assert!(commands.features.is_some() && commands.properties.is_some());
            assert_eq!(CORE_QUERIES.get(), expected);
        }
    }

    #[test]
    fn retry_discards_partial_answers_and_honors_limits() {
        let handle = vk::PhysicalDevice::from_raw(9);
        for (limit, incomplete, failure, attempts, expected) in [
            (0, 0, Status::SUCCESS, 1, Ok(0)),
            (2, 2, Status::SUCCESS, 3, Ok(1)),
            (2, 3, Status::SUCCESS, 3, Err(Status::INCOMPLETE)),
            (4097, 0, Status::SUCCESS, 1, Err(FAILED)),
            (
                2,
                0,
                Status::ERROR_DEVICE_LOST,
                1,
                Err(Status::ERROR_DEVICE_LOST),
            ),
        ] {
            ATTEMPTS.set(0);
            INCOMPLETE.set(incomplete);
            LIMIT.set(limit);
            FAIL.set(failure);
            // SAFETY: simulated device and query only.
            let result = unsafe { enumerate(handle, extensions) };
            assert_eq!(result.map(|v| v.len()), expected);
            assert_eq!(ATTEMPTS.get(), attempts);
        }
    }

    #[test]
    fn uses_the_owning_instance_and_optional_khr_aliases() {
        let mut parent = Instance {
            handle: vk::Instance::null(),
            get_proc: resolve,
        };
        let handle = vk::PhysicalDevice::from_raw(7);
        // SAFETY: all resolutions and physical device queries are fake.
        unsafe {
            assert!(Commands::load(&parent, vk::API_VERSION_1_1).is_err());
            parent.handle = vk::Instance::from_raw(1);
            for optional in [true, false] {
                OPTIONAL.set(optional);
                let commands = Commands::load(&parent, vk::API_VERSION_1_1).unwrap();
                let physical = commands.inspect(handle).unwrap();
                assert_eq!(physical.families.len(), 1);
                assert_eq!(physical.families[0].queue_count, 4);
                assert_eq!(physical.extensions[0].spec_version, 7);
                assert_eq!(
                    physical.api_version,
                    if optional { vk::API_VERSION_1_2 } else { 0 }
                );
                assert_eq!(physical.vendor, if optional { 0x1002 } else { 0 });
                assert_eq!(physical.features.maintenance, optional);
            }
            let commands = Commands::load(&parent, vk::API_VERSION_1_1).unwrap();
            for count in [0, 3] {
                FAMILY_COUNT.set(count);
                assert_eq!(commands.inspect(handle).err(), Some(FAILED));
            }
        }
    }
}
