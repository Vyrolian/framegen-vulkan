// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Explicit loader probe. Each live object retains its own downstream dispatch.
use crate::{
    contain, device::Created, loader, physical::Commands, private::Timeline, queues::Settings,
};
use ash::vk::{self, Handle, PFN_vkVoidFunction as Proc, Result as Status};
use std::{
    ffi::{c_char, CStr},
    io::Write,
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
    surface: crate::extensions::SurfaceSupport,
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
            let version = (*info)
                .p_application_info
                .as_ref()
                .map_or(0, |app| app.api_version);
            let private_probe = version >= vk::API_VERSION_1_3
                && std::env::var_os("FGVK_RUST_PROBE_PRIVATE").as_deref()
                    == Some(std::ffi::OsStr::new("1"))
                && (*info).p_application_info.as_ref().is_some_and(|app| {
                    !app.p_application_name.is_null()
                        && CStr::from_ptr(app.p_application_name) == c"fgvk-private-probe"
                });
            let independent = version >= vk::API_VERSION_1_2
                && !private_probe
                && std::env::var_os("FGVK_RUST_CLIENT").is_some_and(|path| {
                    std::env::current_exe().is_ok_and(|exe| exe.as_os_str() == path)
                });
            let requested = if independent {
                let names = match crate::extensions::Names::copy(
                    (*info).pp_enabled_extension_names,
                    (*info).enabled_extension_count,
                ) {
                    Ok(names) => names,
                    Err(error) => return error,
                };
                crate::extensions::SurfaceSupport::requested(&names)
            } else {
                None
            };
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
                info,
                alloc,
                output,
                true,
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
                    let _ = writeln!(std::io::stderr(), "framegen-vulkan: probe instance create");
                    INSTANCES.publish(
                        key,
                        Instance {
                            lower,
                            origins: surface::Origins::new(independent),
                            private_probe,
                            independent,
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
                (state.destroy)(instance, alloc);
                let _ = writeln!(std::io::stderr(), "framegen-vulkan: probe instance destroy");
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
            let caps = match state.commands.inspect(physical) {
                Ok(caps) => caps,
                Err(error) => return error,
            };
            let managed = state.independent || state.private_probe;
            let profiles = if managed {
                match swapchain::Profiles::requested(state.independent) {
                    Ok(p) => p,
                    Err(error) => return error,
                }
            } else {
                None
            };
            let fp16 = profiles.as_ref().is_some_and(swapchain::Profiles::fp16);
            if managed && !state.commands.attached_supported(&caps, fp16) {
                return Status::ERROR_FEATURE_NOT_PRESENT;
            }
            let settings = Settings {
                provisioned: true,
                worker_requested: true,
                compute_present: true,
                ..Settings::default()
            };
            let setup = state.commands.setup(&caps, state.surface, true, settings);
            setup.create_for_route(
                info,
                alloc,
                output,
                || state.independent && state.commands.maintenance_supported(&caps),
                |created| publish_device(&state, physical, created, profiles),
                managed.then_some(fp16),
            )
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
        let Some(graphics) = q.graphics else {
            return Status::ERROR_FEATURE_NOT_PRESENT;
        };
        let worker = q.worker.unwrap_or(graphics);
        if !created.timeline
            || q.worker.is_some() && graphics.handle == worker.handle
            || q.application
                .iter()
                .any(|a| a.handle == graphics.handle || a.handle == worker.handle)
        {
            return FAILED;
        }
        // SAFETY: the provisioned device enabled the timeline feature and extension.
        if let Err(error) = unsafe { check_timeline(lower) } {
            return error;
        }
        let _ = writeln!(std::io::stderr(),
            "framegen-vulkan: probe queues application={} graphics={}/{} worker={}/{} timeline=true",
            q.application.len(), graphics.location.family, graphics.location.index,
            worker.location.family, worker.location.index);
    }
    let _ = writeln!(std::io::stderr(), "framegen-vulkan: probe device create");
    // SAFETY: all live handles are from this newly created device.
    let key = unsafe { dispatch_key(lower.handle.as_raw()) };
    // SAFETY: all recording hooks use this device's lower resolver.
    let barriers =
        unsafe { barrier::Commands::load(lower, instance.private_probe || instance.independent) };
    let swapchains = if created.queues.is_some() {
        // SAFETY: the swapchain extension is enabled for this device.
        match unsafe { swapchain::State::load(instance, physical, &created, &barriers, profiles) } {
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
                wsi.shutdown();
                wsi.summary();
            }
            // SAFETY: only the caller owning the device can retire it.
            unsafe { (state.destroy)(device, alloc) };
            let _ = writeln!(std::io::stderr(), "framegen-vulkan: probe device destroy");
        }
    });
}
