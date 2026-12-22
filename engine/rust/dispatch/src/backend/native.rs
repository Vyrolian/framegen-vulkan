// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Opens the Rust backend on the handles the adapter interface describes.
use super::*;

pub fn report(error: fgvk_backend::Error) -> Status {
    let _ = writeln!(
        std::io::stderr(),
        "framegen-vulkan: generation failed ({error})"
    );
    error.status
}

/// Split outputs were measured on RADV only. Register allocation and dead
/// code removal differ too much between compilers to assume a gain.
unsafe fn split_outputs(info: &Attach) -> bool {
    // SAFETY: core physical device queries on the caller's live handles.
    unsafe {
        let Some(query) =
            (info.instance_proc)(info.instance, c"vkGetPhysicalDeviceProperties2".as_ptr())
        else {
            return false;
        };
        let query = mem::transmute::<
            unsafe extern "system" fn(),
            vk::PFN_vkGetPhysicalDeviceProperties2,
        >(query);
        let mut driver = vk::PhysicalDeviceDriverProperties::default();
        let mut properties = vk::PhysicalDeviceProperties2::default().push_next(&mut driver);
        query(info.physical, &mut properties);
        let amd = properties.properties.vendor_id == 0x1002;
        amd && driver.driver_id == vk::DriverId::MESA_RADV
    }
}

/// None leaves the request to the C++ adapter.
pub unsafe fn open(
    info: &Attach,
    options: Options<'_>,
) -> Result<Option<fgvk_backend::Context>, Status> {
    let Algorithm::Lossless(dll) = options.algorithm else {
        return Ok(None);
    };
    options.parameters()?;
    let images = (info.capacity * info.sets) as usize;
    if info.size != Attach::SIZE
        || !(1..=4).contains(&info.capacity)
        || !(1..=3).contains(&info.sets)
        || info.extent.width == 0
        || info.extent.height == 0
    {
        return Err(Status::ERROR_INITIALIZATION_FAILED);
    }
    let model = match Model::open(dll, options.allow_fp16) {
        Ok(model) => model,
        // The DLL has no FP16 stages of its own. A C++ adapter built with
        // the experimental conversion may still provide them.
        Err(error) if options.allow_fp16 => {
            let _ = writeln!(
                std::io::stderr(),
                "framegen-vulkan: no native FP16 model ({error}), trying the C++ adapter"
            );
            return Ok(None);
        }
        Err(error) => return Err(report(error)),
    };
    // SAFETY: the caller supplies matching live handles and resolvers.
    unsafe {
        let query = (info.instance_proc)(
            info.instance,
            c"vkGetPhysicalDeviceMemoryProperties".as_ptr(),
        )
        .ok_or(Status::ERROR_INITIALIZATION_FAILED)?;
        let query = mem::transmute::<
            unsafe extern "system" fn(),
            vk::PFN_vkGetPhysicalDeviceMemoryProperties,
        >(query);
        let mut memory = vk::PhysicalDeviceMemoryProperties::default();
        query(info.physical, &mut memory);
        let device = ash::Device::load_with(
            |name| {
                (info.device_proc)(info.device, name.as_ptr())
                    .map_or(ptr::null(), |f| f as *const _)
            },
            info.device,
        );
        let exchange = Exchange {
            device: &device,
            memory: &memory,
            set_data: info.set_data,
            family: info.family,
            sources: info.sources,
            destinations: &info.destinations[..images],
            outputs: info.capacity as usize,
            timeline: info.timeline,
            extent: info.extent,
            encoding: options.encoding,
        };
        let quality = Quality {
            inverse_scale: info.flow,
            performance: info.performance != 0,
            split_outputs: model.native_fp16() && split_outputs(info),
        };
        let started = std::time::Instant::now();
        let context = lossless::open(&exchange, &model, quality).map_err(report)?;
        let _ = writeln!(
            std::io::stderr(),
            "framegen-vulkan: model DLL inspected: component=lsfg; {}; setup_ms={}",
            model.describe(),
            started.elapsed().as_millis()
        );
        Ok(Some(context))
    }
}
