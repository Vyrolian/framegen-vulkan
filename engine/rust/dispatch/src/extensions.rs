// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Instance negotiation. Only the global loader can enumerate extensions
//! before there is a live lower instance.
use crate::{contain, loader};
use ash::vk::{self, Result as Status};
use std::{
    ffi::{c_char, CStr},
    marker::PhantomData,
    ptr, slice,
};

const SURFACE: &CStr = c"VK_KHR_surface";
const CAPS: &CStr = c"VK_KHR_get_surface_capabilities2";
const KHR: &CStr = c"VK_KHR_surface_maintenance1";
const EXT: &CStr = c"VK_EXT_surface_maintenance1";
const REQUIRED: [&CStr; 3] = [
    c"VK_KHR_get_physical_device_properties2",
    c"VK_KHR_external_memory_capabilities",
    c"VK_KHR_external_semaphore_capabilities",
];
const FAILED: Status = Status::ERROR_INITIALIZATION_FAILED;
const OOM: Status = Status::ERROR_OUT_OF_HOST_MEMORY;

/// Owned pointer list. String storage belongs to the application or is static.
pub(crate) struct Names<'a> {
    pointers: Vec<*const c_char>,
    lifetime: PhantomData<&'a CStr>,
}

impl<'a> Names<'a> {
    /// Input must span count names. Their strings must be valid through 'a.
    pub(crate) unsafe fn copy(input: *const *const c_char, count: u32) -> Result<Self, Status> {
        let mut pointers = Vec::new();
        if count > 0 {
            if input.is_null() {
                return Err(FAILED);
            }
            // SAFETY: the caller supplies a readable array of valid C strings.
            let requested = unsafe { slice::from_raw_parts(input, count as usize) };
            if requested.iter().any(|p| p.is_null()) {
                return Err(FAILED);
            }
            pointers
                .try_reserve_exact(requested.len())
                .map_err(|_| OOM)?;
            pointers.extend_from_slice(requested);
        }
        Ok(Self {
            pointers,
            lifetime: PhantomData,
        })
    }

    pub(crate) fn has(&self, name: &CStr) -> bool {
        // SAFETY: the constructor guarantees the input lifetime. Appended names are static.
        self.pointers
            .iter()
            .any(|&p| unsafe { CStr::from_ptr(p) == name })
    }

    pub(crate) fn append(
        &mut self,
        names: impl IntoIterator<Item = &'static CStr>,
    ) -> Result<(), Status> {
        for name in names {
            if !self.has(name) {
                if self.pointers.len() == u32::MAX as usize {
                    return Err(OOM);
                }
                self.pointers.try_reserve(1).map_err(|_| OOM)?;
                self.pointers.push(name.as_ptr());
            }
        }
        Ok(())
    }

    pub(crate) fn as_slice(&self) -> &[*const c_char] {
        &self.pointers
    }
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct SurfaceSupport {
    pub capabilities2: bool,
    pub khr: bool,
    pub ext: bool,
}

pub(crate) fn has(properties: &[vk::ExtensionProperties], name: &CStr) -> bool {
    properties
        .iter()
        .any(|entry| entry.extension_name_as_c_str() == Ok(name))
}

impl SurfaceSupport {
    #[cfg(feature = "layer-probe")]
    pub(crate) fn requested(names: &Names<'_>) -> Option<Self> {
        if !names.has(SURFACE) {
            return None;
        }
        let capabilities2 = names.has(CAPS);
        Some(Self {
            capabilities2,
            khr: capabilities2 && names.has(KHR),
            ext: capabilities2 && names.has(EXT),
        })
    }

    fn advertised(properties: &[vk::ExtensionProperties]) -> Self {
        let capabilities2 = has(properties, CAPS);
        let maintenance = capabilities2 && has(properties, SURFACE);
        Self {
            capabilities2,
            khr: maintenance && has(properties, KHR),
            ext: maintenance && has(properties, EXT),
        }
    }

    pub fn intersection(self, other: Self) -> Self {
        Self {
            capabilities2: self.capabilities2 && other.capabilities2,
            khr: self.khr && other.khr,
            ext: self.ext && other.ext,
        }
    }

    pub fn device_maintenance(
        self,
        provisioned_presentation: bool,
        available: &[vk::ExtensionProperties],
        feature_supported: impl FnOnce() -> bool,
    ) -> Option<&'static CStr> {
        if !provisioned_presentation || !self.capabilities2 {
            return None;
        }
        let khr = c"VK_KHR_swapchain_maintenance1";
        let ext = c"VK_EXT_swapchain_maintenance1";
        let name = if self.khr && has(available, khr) {
            khr
        } else if self.ext && has(available, ext) {
            ext
        } else {
            return None;
        };
        feature_supported().then_some(name)
    }

    fn additions(self) -> impl Iterator<Item = &'static CStr> {
        [
            self.capabilities2.then_some(SURFACE),
            self.capabilities2.then_some(CAPS),
            self.khr.then_some(KHR),
            self.ext.then_some(EXT),
        ]
        .into_iter()
        .flatten()
        .chain(REQUIRED)
    }
}

unsafe fn query(
    enumerate: Option<vk::PFN_vkEnumerateInstanceExtensionProperties>,
) -> Result<SurfaceSupport, Status> {
    let Some(enumerate) = enumerate else {
        return Ok(SurfaceSupport::default());
    };
    let mut count = 0;
    // SAFETY: use the loader's global count query without a layer name.
    if unsafe { enumerate(ptr::null(), &mut count, ptr::null_mut()) } != Status::SUCCESS
        || count == 0
    {
        return Ok(SurfaceSupport::default());
    }
    let mut entries = Vec::new();
    entries.try_reserve_exact(count as usize).map_err(|_| OOM)?;
    entries.resize(count as usize, vk::ExtensionProperties::default());
    // SAFETY: storage is initialized for the full count, which may shrink.
    let result = unsafe { enumerate(ptr::null(), &mut count, entries.as_mut_ptr()) };
    if result != Status::SUCCESS || count as usize > entries.len() {
        return Ok(SurfaceSupport::default());
    }
    Ok(SurfaceSupport::advertised(&entries[..count as usize]))
}

/// # Safety
/// The requirements of [loader::create_instance] apply. All requested
/// extension names must be live, nul-terminated C strings. If supplied,
/// enumerate must be the loader's global enumeration command.
pub unsafe fn create_instance(
    info: *const vk::InstanceCreateInfo<'_>,
    allocator: *const vk::AllocationCallbacks<'_>,
    output: *mut vk::Instance,
    provisioned: bool,
    enumerate: Option<vk::PFN_vkEnumerateInstanceExtensionProperties>,
    publish: impl FnOnce(loader::Instance, SurfaceSupport) -> Status,
) -> Status {
    contain(FAILED, || {
        if info.is_null() || output.is_null() {
            return FAILED;
        }
        if !provisioned {
            // SAFETY: preserve the original request and loader slot.
            return unsafe {
                loader::create_instance(info, allocator, output, |i| {
                    publish(i, SurfaceSupport::default())
                })
            };
        }
        // SAFETY: the caller provides a live input description and global resolver.
        let mut request = unsafe { info.read() };
        // SAFETY: all names are valid for this synchronous creation.
        let mut names = match unsafe {
            Names::copy(
                request.pp_enabled_extension_names,
                request.enabled_extension_count,
            )
        } {
            Ok(names) => names,
            Err(error) => return error,
        };
        // SAFETY: no use of the lower instance resolver during enumeration.
        let support = match unsafe { query(enumerate) } {
            Ok(support) => support,
            Err(error) => return error,
        };
        if let Err(error) = names.append(support.additions()) {
            return error;
        }
        request = request.enabled_extension_names(names.as_slice());
        // SAFETY: the loader borrows the local request and names synchronously.
        unsafe { loader::create_instance(&request, allocator, output, |i| publish(i, support)) }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn properties(names: &[&CStr]) -> Vec<vk::ExtensionProperties> {
        names
            .iter()
            .map(|n| {
                vk::ExtensionProperties::default()
                    .extension_name(n)
                    .unwrap()
            })
            .collect()
    }

    #[cfg(feature = "layer-probe")]
    #[test]
    fn distinguish_no_surface_from_a_surface_needing_provisioning() {
        // SAFETY: the original list is empty, appended names are static.
        let mut names = unsafe { Names::copy(ptr::null(), 0) }.unwrap();
        assert_eq!(SurfaceSupport::requested(&names), None);
        names.append([SURFACE]).unwrap();
        assert_eq!(
            SurfaceSupport::requested(&names),
            Some(SurfaceSupport::default())
        );
        names.append([CAPS, EXT]).unwrap();
        let requested = SurfaceSupport::requested(&names).unwrap();
        assert!(requested.ext && !requested.khr);
        names.append([KHR]).unwrap();
        let requested = SurfaceSupport::requested(&names).unwrap();
        assert!(requested.ext && requested.khr);
    }

    #[test]
    fn surface_maintenance_requires_both_prerequisites() {
        for bits in 0..16 {
            let selected: Vec<_> = [SURFACE, CAPS, KHR, EXT]
                .into_iter()
                .enumerate()
                .filter_map(|(i, n)| (bits & (1 << i) != 0).then_some(n))
                .collect();
            let support = SurfaceSupport::advertised(&properties(&selected));
            assert_eq!(support.capabilities2, bits & 2 != 0);
            assert_eq!(support.khr, bits & 7 == 7);
            assert_eq!(support.ext, bits & 11 == 11);
        }
    }

    #[test]
    fn shared_instances_and_devices_require_the_same_spelling() {
        let both = SurfaceSupport::advertised(&properties(&[SURFACE, CAPS, KHR, EXT]));
        let ext = both.intersection(SurfaceSupport::advertised(&properties(&[
            SURFACE, CAPS, EXT,
        ])));
        let khr = c"VK_KHR_swapchain_maintenance1";
        let old = c"VK_EXT_swapchain_maintenance1";
        let all = properties(&[old, khr]);
        assert_eq!(both.device_maintenance(true, &all, || true), Some(khr));
        assert_eq!(ext.device_maintenance(true, &all, || true), Some(old));
        assert_eq!(both.device_maintenance(true, &all, || false), None);
        assert_eq!(
            both.device_maintenance(false, &all, || panic!("compute only")),
            None
        );
        assert_eq!(
            ext.device_maintenance(true, &properties(&[khr]), || panic!("mismatched")),
            None
        );
    }
}
