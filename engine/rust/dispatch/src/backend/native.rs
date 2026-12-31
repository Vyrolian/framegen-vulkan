// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Opens the backend on the handles that the layer hands over.
use super::*;
use std::{ffi::OsString, path::PathBuf};

pub fn report(error: fgvk_backend::Error) -> Status {
    log!("framegen-vulkan: generation failed ({error})");
    error.status
}

/// Split outputs were measured on RADV only. Intel's driver is treated like it.
/// Register allocation and dead code removal differ too much between compilers
/// to assume a gain on others.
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
        matches!(
            (properties.properties.vendor_id, driver.driver_id),
            (0x1002, vk::DriverId::MESA_RADV) | (0x8086, vk::DriverId::INTEL_OPEN_SOURCE_MESA)
        )
    }
}

/// Renderers before 2.0.0 used the name without `rust` for their own format.
fn cache_file(variable: impl Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    let folder = |name| {
        let path = PathBuf::from(variable(name)?);
        path.is_absolute().then_some(path)
    };
    let caches = folder("XDG_CACHE_HOME").or_else(|| Some(folder("HOME")?.join(".cache")))?;
    Some(caches.join("fgvk_rust_pipeline_cache.bin"))
}

#[cfg(test)]
#[test]
fn the_cache_file_needs_an_absolute_folder() {
    let find = |set: &'static [(&str, &str)]| {
        cache_file(|name| {
            let found = set.iter().find(|(known, _)| *known == name);
            found.map(|(_, value)| value.into())
        })
    };
    let expect = |path: &str| Some(PathBuf::from(path));
    let both = &[("XDG_CACHE_HOME", "/x"), ("HOME", "/h")];
    assert_eq!(find(both), expect("/x/fgvk_rust_pipeline_cache.bin"));
    let home = &[("XDG_CACHE_HOME", ""), ("HOME", "/h")];
    assert_eq!(find(home), expect("/h/.cache/fgvk_rust_pipeline_cache.bin"));
    assert_eq!(find(&[("HOME", "relative")]), None);
}

/// # Safety
/// The contract of `attach_direct`.
pub unsafe fn open(
    info: &Attach,
    options: Options<'_>,
    direct: &[vk::Image],
) -> Result<fgvk_backend::Context, Status> {
    options.check()?;
    let images = (info.capacity * info.sets) as usize;
    if !(1..=4).contains(&info.capacity)
        || !(1..=4).contains(&info.sets)
        || info.extent.width == 0
        || info.extent.height == 0
    {
        return Err(Status::ERROR_INITIALIZATION_FAILED);
    }
    let model = match options.algorithm {
        Algorithm::Lossless(dll) => Ok(Model::open(dll, options.allow_fp16).map_err(report)?),
        Algorithm::OpticalFlow { support } => Err(support),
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
        let cache = cache_file(|name| std::env::var_os(name));
        let exchange = Exchange {
            device: &device,
            memory: &memory,
            set_data: info.set_data,
            family: info.family,
            sources: info.sources,
            destinations: &info.destinations[..images],
            outputs: info.capacity as usize,
            converted: options.converted,
            timeline: info.timeline,
            extent: info.extent,
            encoding: options.encoding,
            cache: cache.as_deref(),
        };
        let started = std::time::Instant::now();
        let model = match model {
            Ok(model) => model,
            Err(support) => return open_flow(&exchange, support, options, direct),
        };
        let quality = Quality {
            inverse_scale: info.flow,
            performance: info.performance != 0,
            split_outputs: model.native_fp16() && split_outputs(info),
        };
        let context = if options.packed_output {
            lossless::open_packed_hdr10(&exchange, &model, quality, direct)
        } else {
            lossless::open(&exchange, &model, quality)
        }
        .map_err(report)?;
        log!(
            "framegen-vulkan: model DLL inspected: component=lsfg; {}; setup_ms={}",
            model.describe(),
            started.elapsed().as_millis()
        );
        if !model.vulkan() {
            log!("framegen-vulkan: this Lossless.dll has no Vulkan models, use the lsfg-vk branch of Lossless Scaling in Steam");
        } else if options.allow_fp16 && !model.native_fp16() {
            log!("framegen-vulkan: this Lossless.dll has no FP16 models, using FP32");
        }
        Ok(context)
    }
}

/// # Safety
/// The contract of flow::Prepared::open.
unsafe fn open_flow(
    exchange: &Exchange<'_>,
    support: Support,
    options: Options<'_>,
    direct: &[vk::Image],
) -> Result<fgvk_backend::Context, Status> {
    let started = std::time::Instant::now();
    let model = flow::Model::select(support, |name| std::env::var(name).ok());
    let half = options.allow_fp16;
    let prepared = match flow::prepare_direct(
        exchange,
        model,
        half,
        direct,
        options.packed_sources,
        options.packed_output,
    ) {
        Ok(prepared) => prepared,
        Err(error) => {
            log!("framegen-vulkan: no native optical flow ({error})");
            return Err(Status::ERROR_FEATURE_NOT_PRESENT);
        }
    };
    // SAFETY: forwarded from the caller.
    let context = unsafe { prepared.open(exchange) }.map_err(report)?;
    log!(
        "framegen-vulkan: optical flow: {} setup_ms={}",
        model.describe(half, exchange.outputs),
        started.elapsed().as_millis()
    );
    Ok(context)
}
