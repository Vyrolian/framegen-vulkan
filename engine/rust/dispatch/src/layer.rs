// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Attached launcher and explicit loader probe. Each live object retains its own downstream dispatch.
use crate::{
    contain,
    device::{Attached, Created, Setup},
    extensions::SurfaceSupport,
    loader,
    physical::{Commands, Physical},
    private::Timeline,
    queues::{Reservation, Wish},
};
use ash::vk::{self, Handle, PFN_vkVoidFunction as Proc, Result as Status};
use fgvk_policy::profile::CopyMode;
use std::{
    ffi::{c_char, CStr},
    mem,
    sync::{Arc, Mutex},
};

const FAILED: Status = Status::ERROR_INITIALIZATION_FAILED;
type Alloc<'a> = *const vk::AllocationCallbacks<'a>;

struct Instance {
    lower: loader::Instance,
    origins: surface::Origins,
    private_probe: bool,
    independent: bool,
    profiles: Option<swapchain::Profiles>,
    surface: SurfaceSupport,
    commands: Commands,
    destroy: vk::PFN_vkDestroyInstance,
}
struct Device {
    barriers: barrier::Commands,
    swapchains: Option<swapchain::State>,
    created: Created,
    destroy: vk::PFN_vkDestroyDevice,
    device_idle: vk::PFN_vkDeviceWaitIdle,
    queue_idle: vk::PFN_vkQueueWaitIdle,
}

// Small instance and device tables. Never run a
// resolver or lower call under the table lock. Free storage before dlclose.
struct Table<T>(Mutex<Vec<(u64, Arc<T>)>>);
impl<T> Table<T> {
    const fn new() -> Self {
        Self(Mutex::new(Vec::new()))
    }

    fn publish(&self, key: u64, object: T) -> Status {
        let mut entries = self.0.lock().unwrap();
        if key == 0 || entries.iter().any(|(k, _)| *k == key) {
            return FAILED;
        }
        if entries.try_reserve(1).is_err() {
            return Status::ERROR_OUT_OF_HOST_MEMORY;
        }
        entries.push((key, Arc::new(object)));
        Status::SUCCESS
    }

    fn get(&self, key: u64) -> Option<Arc<T>> {
        let entries = self.0.lock().unwrap();
        entries
            .iter()
            .find(|(k, _)| *k == key)
            .map(|(_, v)| v.clone())
    }

    fn remove(&self, key: u64) -> Option<Arc<T>> {
        let mut entries = self.0.lock().unwrap();
        let index = entries.iter().position(|(k, _)| *k == key)?;
        let (_, object) = entries.swap_remove(index);
        if entries.is_empty() {
            *entries = Vec::new();
        }
        Some(object)
    }
}

// The build's name. Only the launcher cdylib sets it, every other build is a probe.
static LAUNCHER: std::sync::OnceLock<&'static str> = std::sync::OnceLock::new();

/// # Safety
/// Same contract as negotiate.
pub unsafe fn negotiate_launcher(
    interface: *mut loader::Interface,
    identity: &'static str,
) -> Status {
    LAUNCHER.get_or_init(|| identity);
    // SAFETY: forwarded unchanged from the layer entry point.
    unsafe { negotiate(interface) }
}

static INSTANCES: Table<Instance> = Table::new();
static DEVICES: Table<Device> = Table::new();

unsafe fn dispatch_key(handle: u64) -> u64 {
    if handle == 0 {
        return 0;
    }
    // SAFETY: a dispatchable handle starts with the loader dispatch pointer.
    // Physical devices share the instance key and queues share the device key.
    unsafe { (handle as *const usize).read() as u64 }
}

/// # Safety
/// The pointer must satisfy the Vulkan loader's layer negotiation ABI.
pub unsafe fn negotiate(interface: *mut loader::Interface) -> Status {
    // SAFETY: both resolvers are static and use the system calling convention.
    unsafe { loader::negotiate(interface, instance_proc, device_proc, || true) }
}

// Check the full named signature before erasing it for the Vulkan ABI.
macro_rules! proc_address {
    ($callback:ident, $ty:ty) => {{
        let function: $ty = $callback;
        // SAFETY: Vulkan's generic command pointer is never called until
        // cast back to its named signature by the loader or next layer.
        Some(unsafe { mem::transmute::<$ty, unsafe extern "system" fn()>(function) })
    }};
}

mod barrier;
mod dmabuf;
mod settings;
mod surface;
mod swapchain;

unsafe extern "system" fn instance_proc(instance: vk::Instance, name: *const c_char) -> Proc {
    contain(None, || {
        if name.is_null() {
            return None;
        }
        // SAFETY: loader command names are NUL terminated.
        match unsafe { CStr::from_ptr(name) }.to_bytes() {
            b"vkGetInstanceProcAddr" => proc_address!(instance_proc, vk::PFN_vkGetInstanceProcAddr),
            b"vkCreateInstance" => proc_address!(create_instance, vk::PFN_vkCreateInstance),
            _ if instance == vk::Instance::null() => None,
            b"vkGetDeviceProcAddr" => proc_address!(device_proc, vk::PFN_vkGetDeviceProcAddr),
            b"vkDestroyInstance" => proc_address!(destroy_instance, vk::PFN_vkDestroyInstance),
            b"vkCreateDevice" => proc_address!(create_device, vk::PFN_vkCreateDevice),
            b"vkDestroyDevice" => proc_address!(destroy_device, vk::PFN_vkDestroyDevice),
            command => {
                // SAFETY: the instance is live and belongs to this chain.
                unsafe {
                    let state = INSTANCES.get(dispatch_key(instance.as_raw()))?;
                    let lower = (state.lower.get_proc)(instance, name);
                    if LAUNCHER.get().is_some() && !state.independent {
                        return lower;
                    }
                    if swapchain::watching() {
                        return state
                            .origins
                            .wrap(command, swapchain::watch_command(command, lower));
                    }
                    if lower.is_some() && state.independent {
                        let query = queue_query(command, state.commands.has_families2());
                        if query.is_some() {
                            return query;
                        }
                    }
                    state.origins.wrap(
                        command,
                        swapchain::wrap(command, barrier::wrap(command, lower)),
                    )
                }
            }
        }
    })
}

unsafe extern "system" fn device_proc(device: vk::Device, name: *const c_char) -> Proc {
    contain(None, || {
        if name.is_null() || device == vk::Device::null() {
            return None;
        }
        // SAFETY: loader command names are NUL terminated.
        match unsafe { CStr::from_ptr(name) }.to_bytes() {
            b"vkGetDeviceProcAddr" => proc_address!(device_proc, vk::PFN_vkGetDeviceProcAddr),
            b"vkDestroyDevice" => proc_address!(destroy_device, vk::PFN_vkDestroyDevice),
            command => {
                // SAFETY: preserve the device-specific lower query.
                unsafe {
                    let state = DEVICES.get(dispatch_key(device.as_raw()))?;
                    let lower = (state.created.device.get_proc)(device, name);
                    if swapchain::watching() && state.swapchains.is_some() {
                        return swapchain::watch_command(command, lower);
                    }
                    if LAUNCHER.get().is_some() && state.created.queues.is_none() {
                        if matches!(command, b"vkCreateSwapchainKHR" | b"vkDestroySwapchainKHR")
                            && state
                                .swapchains
                                .as_ref()
                                .is_some_and(|s| s.mismatch.is_some())
                        {
                            return swapchain::wrap(command, lower);
                        }
                        return lower;
                    }
                    let lower = barrier::wrap(command, lower);
                    if state.swapchains.is_some() {
                        swapchain::wrap(command, lower)
                    } else {
                        lower
                    }
                }
            }
        }
    })
}

fn queue_query(command: &[u8], extended: bool) -> Proc {
    match command {
        b"vkGetPhysicalDeviceQueueFamilyProperties" => proc_address!(
            queue_families,
            vk::PFN_vkGetPhysicalDeviceQueueFamilyProperties
        ),
        b"vkGetPhysicalDeviceQueueFamilyProperties2"
        | b"vkGetPhysicalDeviceQueueFamilyProperties2KHR"
            if extended =>
        {
            proc_address!(
                queue_families2,
                vk::PFN_vkGetPhysicalDeviceQueueFamilyProperties2
            )
        }
        _ => None,
    }
}

/// What to do with this card's queues. Nothing in here changes while the
/// process runs, so the queries and device creation agree.
fn for_card(state: &Instance, card: &Physical) -> Wish {
    if LAUNCHER.get().is_none() {
        // The probes ask for compute without a startup profile.
        return Wish {
            copies: Some(CopyMode::Compute),
            ..Wish::default()
        };
    }
    let profile = state
        .profiles
        .as_ref()
        .and_then(|p| p.for_gpu(card.name.as_deref()).ok());
    let output = profile
        .as_ref()
        .map(|p| p.startup.startup.output)
        .unwrap_or_default();
    wish(
        profile.as_ref().map(swapchain::Profiles::copy_queue),
        surface::compute_output(output),
        surface::compute_remains(),
        surface::direct_output(output),
        swapchain::gamescope(),
        std::env::var_os("FGVK_RADV_TRANSFER").is_some_and(|v| v == "1"),
    )
}

fn wish(
    profile: Option<CopyMode>,
    compute: bool,
    compute_fallback: bool,
    direct: bool,
    gamescope: bool,
    hidden_transfer: bool,
) -> Wish {
    let dma_buf = profile.is_some() && direct && !gamescope;
    Wish {
        copies: profile.map(|mode| if compute { mode } else { CopyMode::Compute }),
        dma_buf,
        graphics_only: !compute && !compute_fallback && !dma_buf,
        hidden_transfer,
    }
}

unsafe extern "system" fn queue_families(
    physical: vk::PhysicalDevice,
    count: *mut u32,
    data: *mut vk::QueueFamilyProperties,
) {
    contain((), || {
        // SAFETY: the physical device belongs to a live instance of this
        // layer, and the application's output is forwarded unchanged.
        unsafe {
            if let Some(state) = INSTANCES.get(dispatch_key(physical.as_raw())) {
                let wish = |card: &_| for_card(&state, card);
                state.commands.advertise(physical, count, data, wish);
            }
        }
    });
}

unsafe extern "system" fn queue_families2(
    physical: vk::PhysicalDevice,
    count: *mut u32,
    data: *mut vk::QueueFamilyProperties2<'_>,
) {
    contain((), || {
        // SAFETY: as in queue_families.
        unsafe {
            if let Some(state) = INSTANCES.get(dispatch_key(physical.as_raw())) {
                let wish = |card: &_| for_card(&state, card);
                state.commands.advertise2(physical, count, data, wish);
            }
        }
    });
}

unsafe extern "system" fn create_instance(
    info: *const vk::InstanceCreateInfo<'_>,
    alloc: Alloc<'_>,
    output: *mut vk::Instance,
) -> Status {
    contain(FAILED, || {
        if info.is_null() || output.is_null() {
            return FAILED;
        }
        // SAFETY: the loader supplies a live create description, names and
        // application metadata, a writable link cursor and the output slot.
        unsafe {
            let mut version = (*info)
                .p_application_info
                .as_ref()
                .map_or(0, |app| app.api_version);
            let launcher = LAUNCHER.get().is_some();
            if let Some(identity) = LAUNCHER.get() {
                log!("{identity}");
            }
            let private_probe = !launcher
                && version >= vk::API_VERSION_1_3
                && std::env::var_os("FGVK_RUST_PROBE_PRIVATE").as_deref()
                    == Some(std::ffi::OsStr::new("1"))
                && (*info).p_application_info.as_ref().is_some_and(|app| {
                    !app.p_application_name.is_null()
                        && CStr::from_ptr(app.p_application_name) == c"fgvk-private-probe"
                });
            let independent = !private_probe
                && (launcher
                    || std::env::var_os("FGVK_RUST_CLIENT").is_some_and(|path| {
                        std::env::current_exe().is_ok_and(|exe| exe.as_os_str() == path)
                    }));
            let requested = if independent {
                let names = match crate::extensions::Names::copy(
                    (*info).pp_enabled_extension_names,
                    (*info).enabled_extension_count,
                ) {
                    Ok(names) => names,
                    Err(error) => return error,
                };
                SurfaceSupport::requested(&names)
            } else {
                None
            };
            let profiles = if launcher && requested.is_some() {
                match swapchain::Profiles::system() {
                    Ok(p) => Some(p),
                    Err(error) => {
                        log!("framegen-vulkan: Rust native, no usable profile ({error:?})");
                        None
                    }
                }
            } else {
                None
            };
            let independent = independent && (!launcher || profiles.is_some());
            let rendering = independent && !swapchain::watching();
            let requested = requested.filter(|_| rendering);
            // The built-in model needs Vulkan 1.3 from the device. The game
            // may ask for less or say nothing, which means 1.0. So ask for it
            // in the game's place.
            let mut request = *info;
            let mut application = (*info).p_application_info.as_ref().copied();
            if rendering {
                let app = application.get_or_insert_default();
                app.api_version = version.max(vk::API_VERSION_1_3);
                version = app.api_version;
                request.p_application_info = app;
            }
            // Global enumeration is not a command on the next layer's
            // partially initialized instance. Borrow the loader directly and
            // keep its handle alive throughout synchronous creation.
            let global = if requested.is_some_and(|s| !s.khr && !s.ext) {
                libloading::Library::new("libvulkan.so.1").ok()
            } else {
                None
            };
            let enumerate = global.as_ref().and_then(|loader| {
                loader
                    .get::<vk::PFN_vkEnumerateInstanceExtensionProperties>(
                        b"vkEnumerateInstanceExtensionProperties\0",
                    )
                    .ok()
                    .map(|symbol| *symbol)
            });
            crate::extensions::create_instance(
                &request,
                alloc,
                output,
                !launcher || rendering,
                enumerate,
                |lower, negotiated| {
                    let surface = requested.filter(|s| s.khr || s.ext).unwrap_or(negotiated);
                    let Some(raw) = (lower.get_proc)(lower.handle, c"vkDestroyInstance".as_ptr())
                    else {
                        return FAILED;
                    };
                    let destroy = mem::transmute::<
                        unsafe extern "system" fn(),
                        vk::PFN_vkDestroyInstance,
                    >(raw);
                    let commands = match Commands::load(&lower, version) {
                        Ok(c) => c,
                        Err(error) => return error,
                    };
                    let key = dispatch_key(lower.handle.as_raw());
                    if LAUNCHER.get().is_none() {
                        log!("framegen-vulkan: probe instance create");
                    }
                    INSTANCES.publish(
                        key,
                        Instance {
                            lower,
                            origins: surface::Origins::new(
                                independent,
                                profiles.as_ref().and_then(|p| p.live_readings),
                            ),
                            private_probe,
                            independent,
                            profiles,
                            surface,
                            commands,
                            destroy,
                        },
                    )
                },
            )
        }
    })
}

unsafe extern "system" fn destroy_instance(instance: vk::Instance, alloc: Alloc<'_>) {
    contain((), || {
        // SAFETY: the application has drained this instance's children.
        unsafe {
            if let Some(state) = INSTANCES.remove(dispatch_key(instance.as_raw())) {
                state.origins.clear();
                (state.destroy)(instance, alloc);
                if LAUNCHER.get().is_none() {
                    log!("framegen-vulkan: probe instance destroy");
                }
            }
        }
    });
}

unsafe extern "system" fn create_device(
    physical: vk::PhysicalDevice,
    info: *const vk::DeviceCreateInfo<'_>,
    alloc: Alloc<'_>,
    output: *mut vk::Device,
) -> Status {
    contain(FAILED, || {
        // SAFETY: the physical device belongs to this instance. Lower
        // commands and the loader link are live through creation.
        unsafe {
            let Some(state) = INSTANCES.get(dispatch_key(physical.as_raw())) else {
                return FAILED;
            };
            let launcher = LAUNCHER.get().is_some();
            let native = |wsi, mismatch| {
                loader::create_device(
                    Some(state.commands.create),
                    physical,
                    info,
                    alloc,
                    output,
                    |device| {
                        publish_device(
                            &state,
                            physical,
                            Created::native(device),
                            None,
                            wsi,
                            mismatch,
                        )
                    },
                )
            };
            if launcher {
                if !state.independent {
                    return native(false, None);
                }
                let Some(request) = info.as_ref() else {
                    return FAILED;
                };
                let names = match crate::extensions::Names::copy(
                    request.pp_enabled_extension_names,
                    request.enabled_extension_count,
                ) {
                    Ok(names) => names,
                    Err(error) => return error,
                };
                if !names.has(c"VK_KHR_swapchain") {
                    return native(false, None);
                }
                if swapchain::watching() {
                    log!("framegen-vulkan: Rust recorder, the presents are only watched");
                    return native(true, None);
                }
            }
            let caps = match state.commands.inspect(physical) {
                Ok(caps) => caps,
                Err(error) => return error,
            };
            let managed = state.independent || state.private_probe;
            let mut profiles = if launcher {
                let Some(profile) = &state.profiles else {
                    return native(true, None);
                };
                let actual = caps.name.as_deref().unwrap_or("Unknown GPU");
                match profile.for_gpu(caps.name.as_deref()) {
                    Ok(device) => {
                        let options = device.startup.startup;
                        log!(
                            "framegen-vulkan: Rust GPU={actual:?} output={:?} compatibility={}",
                            options.output,
                            options.compatibility
                        );
                        Some(device)
                    }
                    Err(required) => {
                        log!("framegen-vulkan: Rust native, GPU mismatch required={required:?} actual={actual:?}");
                        return native(
                            true,
                            Some(surface::Mismatch::new(profile.id, required, actual)),
                        );
                    }
                }
            } else if managed {
                match swapchain::Profiles::requested(state.independent) {
                    Ok(p) => p,
                    Err(error) => return error,
                }
            } else {
                None
            };
            let mut fp16 = profiles.as_ref().is_some_and(swapchain::Profiles::fp16);
            if let Some(profile) = profiles.as_mut().filter(|_| fp16) {
                if !caps.supported(true) && caps.supported(false) {
                    log!("framegen-vulkan: this GPU has no FP16, using FP32");
                    profile.startup.startup.allow_fp16 = false;
                    fp16 = false;
                }
            }
            if managed && !caps.supported(fp16) {
                if launcher {
                    return native(true, None);
                }
                return Status::ERROR_FEATURE_NOT_PRESENT;
            }
            // A game that starts with Lossless Scaling can change to it later.
            let sleet = managed
                .then(|| state.commands.sleet_support(&state.lower, &caps, fp16))
                .flatten();
            if let Some(profile) = profiles.as_mut() {
                profile.sleet = sleet;
            }
            let queues = Reservation::new(&caps, for_card(&state, &caps));
            if queues.graphics_only {
                log!("framegen-vulkan: using graphics output only");
            }
            let setup = Setup {
                create: state.commands.create,
                queues,
                surface: if state.independent {
                    state.surface
                } else {
                    SurfaceSupport::default()
                },
                attached: managed.then_some(Attached {
                    fp16,
                    time_first: surface::Trace::log_gpu()
                        || profiles.as_ref().is_some_and(|p| {
                            p.startup.reserved() > 0
                                && (p.startup.resources.target != 0
                                    || p.startup.startup.tuning.cadence_history != 0)
                        }),
                    sleet,
                    host_query_reset: state.origins.gpu_enabled(),
                    native_fallback: launcher,
                }),
            };
            setup.create(info, alloc, output, |created| {
                let native_wsi = launcher && created.queues.is_none();
                if native_wsi {
                    log!("framegen-vulkan: Rust native, required queues or extensions unavailable");
                }
                publish_device(&state, physical, created, profiles, native_wsi, None)
            })
        }
    })
}

unsafe fn check_timeline(lower: &loader::Device) -> Result<(), Status> {
    let resolve = |name: &CStr| {
        // SAFETY: the live device supplied this resolver.
        unsafe { (lower.get_proc)(lower.handle, name.as_ptr()) }.ok_or(FAILED)
    };
    // SAFETY: the requested names match the types, including the KHR alias.
    // No command uses this timeline after the synchronous counter query.
    unsafe {
        let timeline = Timeline {
            create: mem::transmute::<unsafe extern "system" fn(), vk::PFN_vkCreateSemaphore>(
                resolve(c"vkCreateSemaphore")?,
            ),
            destroy: mem::transmute::<unsafe extern "system" fn(), vk::PFN_vkDestroySemaphore>(
                resolve(c"vkDestroySemaphore")?,
            ),
        };
        let query = mem::transmute::<unsafe extern "system" fn(), vk::PFN_vkGetSemaphoreCounterValue>(
            resolve(c"vkGetSemaphoreCounterValueKHR")?,
        );
        let semaphore = timeline.allocate(lower.handle)?;
        let mut value = u64::MAX;
        let result = query(lower.handle, semaphore, &mut value);
        (timeline.destroy)(lower.handle, semaphore, std::ptr::null());
        result.result()?;
        if value != 0 {
            return Err(FAILED);
        }
        Ok(())
    }
}

fn publish_device(
    instance: &Instance,
    physical: vk::PhysicalDevice,
    created: Created,
    profiles: Option<swapchain::Profiles>,
    native_wsi: bool,
    mismatch: Option<surface::Mismatch>,
) -> Status {
    let lower = &created.device;
    // SAFETY: called synchronously with a successful lower device creation.
    let Some(raw) = (unsafe { (lower.get_proc)(lower.handle, c"vkDestroyDevice".as_ptr()) }) else {
        return FAILED;
    };
    // SAFETY: the command was looked up by its matching name.
    let destroy =
        unsafe { mem::transmute::<unsafe extern "system" fn(), vk::PFN_vkDestroyDevice>(raw) };
    if let Some(q) = &created.queues {
        let Some(present) = q.private_present() else {
            return Status::ERROR_FEATURE_NOT_PRESENT;
        };
        let worker = q.worker.unwrap_or(present);
        if !created.timeline
            || q.graphics.is_some() && q.worker.is_some() && present.handle == worker.handle
            || q.application
                .iter()
                .any(|a| a.handle == present.handle || a.handle == worker.handle)
        {
            return FAILED;
        }
        if LAUNCHER.get().is_none() {
            // SAFETY: the provisioned device enabled the timeline feature and extension.
            if let Err(error) = unsafe { check_timeline(lower) } {
                return error;
            }
        }
        log!(
            "framegen-vulkan: {} queues application={} graphics={} worker={}/{} timeline=true",
            if LAUNCHER.get().is_some() {
                "Rust"
            } else {
                "probe"
            },
            q.application.len(),
            q.graphics.map_or("none".into(), |g| format!(
                "{}/{}",
                g.location.family, g.location.index
            )),
            worker.location.family,
            worker.location.index
        );
        if let Some(copy) = q.copy {
            log!(
                "framegen-vulkan: private copy queue={}/{}",
                copy.location.family,
                copy.location.index
            );
        }
    }
    if LAUNCHER.get().is_none() {
        log!("framegen-vulkan: probe device create");
    }
    // SAFETY: all live handles are from this newly created device.
    let key = unsafe { dispatch_key(lower.handle.as_raw()) };
    let multiple_families = created.queues.as_ref().is_some_and(|queues| {
        queues
            .families
            .iter()
            .any(|q| q.family != queues.work.location.family)
    });
    // SAFETY: all recording hooks use this device's lower resolver.
    let barriers = unsafe {
        barrier::Commands::load(
            lower,
            instance.private_probe || instance.independent,
            multiple_families,
        )
    };
    let swapchains = if created.queues.is_some() || native_wsi {
        // SAFETY: the swapchain extension is enabled for this device.
        match unsafe {
            swapchain::State::load(instance, physical, &created, &barriers, profiles, mismatch)
        } {
            Ok(state) => Some(state),
            Err(error) => return error,
        }
    } else {
        None
    };
    // SAFETY: mandatory core functions, resolved on the device whose
    // dispatch key also identifies its queues.
    let (device_idle, queue_idle) = unsafe {
        let resolve = |name: &CStr| (lower.get_proc)(lower.handle, name.as_ptr());
        let (Some(device), Some(queue)) =
            (resolve(c"vkDeviceWaitIdle"), resolve(c"vkQueueWaitIdle"))
        else {
            return FAILED;
        };
        (
            mem::transmute::<unsafe extern "system" fn(), vk::PFN_vkDeviceWaitIdle>(device),
            mem::transmute::<unsafe extern "system" fn(), vk::PFN_vkQueueWaitIdle>(queue),
        )
    };
    DEVICES.publish(
        key,
        Device {
            barriers,
            queue_idle,
            device_idle,
            created,
            destroy,
            swapchains,
        },
    )
}

unsafe extern "system" fn destroy_device(device: vk::Device, alloc: Alloc<'_>) {
    contain((), || {
        // SAFETY: the device remains live through removal.
        if let Some(state) = DEVICES.remove(unsafe { dispatch_key(device.as_raw()) }) {
            if let Some(wsi) = &state.swapchains {
                wsi.shutdown(state.queue_idle);
                wsi.summary();
            }
            // SAFETY: only the caller owning the device can retire it.
            unsafe { (state.destroy)(device, alloc) };
            if LAUNCHER.get().is_none() {
                log!("framegen-vulkan: probe device destroy");
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gamescope_disables_dma_buf_without_changing_the_copy_queue() {
        for compute in [true, false] {
            for direct in [true, false] {
                for gamescope in [true, false] {
                    let mode = Some(CopyMode::Transfer);
                    let selected = wish(mode, compute, true, direct, gamescope, false);
                    assert!(!selected.graphics_only);
                    let forced = wish(mode, compute, false, direct, gamescope, false);
                    assert_eq!(forced.graphics_only, !compute && !selected.dma_buf);
                    assert_eq!(selected.dma_buf, direct && !gamescope);
                    assert_eq!(
                        selected.copies,
                        if compute {
                            mode
                        } else {
                            Some(CopyMode::Compute)
                        }
                    );
                    assert!(!selected.hidden_transfer);

                    // The launcher can expose a transfer queue even on a
                    // card that the profile leaves to the game.
                    let other = wish(None, compute, true, direct, gamescope, true);
                    assert_eq!(other.copies, None);
                    assert!(!other.dma_buf && other.hidden_transfer);
                }
            }
        }
    }

    #[test]
    fn recording_keeps_the_lower_queue_queries_and_submissions() {
        unsafe extern "system" fn lower() {}
        let hooked = |name| {
            let proc = swapchain::watch_command(name, Some(lower)).unwrap();
            !std::ptr::fn_addr_eq(proc, lower as unsafe extern "system" fn())
        };
        assert!(!hooked(b"vkGetPhysicalDeviceQueueFamilyProperties"));
        assert!(!hooked(b"vkGetPhysicalDeviceQueueFamilyProperties2KHR"));
        assert!(!hooked(b"vkQueueSubmit2"));
        assert!(!hooked(b"vkWaitSemaphores"));
        assert!(hooked(b"vkQueuePresentKHR"));
        assert!(hooked(b"vkSetLatencyMarkerNV"));
    }

    #[test]
    fn queue_family_queries_go_through_the_layer() {
        for (name, extended, hooked) in [
            ("vkGetPhysicalDeviceQueueFamilyProperties", false, true),
            ("vkGetPhysicalDeviceQueueFamilyProperties2", true, true),
            ("vkGetPhysicalDeviceQueueFamilyProperties2KHR", true, true),
            ("vkGetPhysicalDeviceQueueFamilyProperties2", false, false),
            ("vkGetPhysicalDeviceProperties", true, false),
        ] {
            let query = queue_query(name.as_bytes(), extended);
            assert_eq!(query.is_some(), hooked, "{name}");
        }
    }
}
