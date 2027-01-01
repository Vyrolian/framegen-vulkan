// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! The loader-specific structures in vk_layer.h are outside ash's Vulkan API.
use crate::contain;
use ash::vk::{self, Result as Status, StructureType as Tag};
use std::{ffi::c_void, mem, ptr, ptr::NonNull};

#[cfg(test)]
mod tests;

const FAILED: Status = Status::ERROR_INITIALIZATION_FAILED;
const INTERFACE: u32 = 1;
const LINK: u32 = 0;
const DATA_CALLBACK: u32 = 1;

type InstanceProc = vk::PFN_vkGetInstanceProcAddr;
type DeviceProc = vk::PFN_vkGetDeviceProcAddr;
pub type SetDeviceData = unsafe extern "system" fn(vk::Device, *mut c_void) -> Status;

#[repr(C)]
pub struct Interface {
    pub kind: u32,
    pub next: *mut c_void,
    pub version: u32,
    pub instance: Option<InstanceProc>,
    pub device: Option<DeviceProc>,
    pub physical: Option<InstanceProc>,
}

/// # Safety
/// The loader must grant exclusive access to a null or writable interface.
/// The header and input version must be initialized. Both resolvers must
/// remain callable for the lifetime of the layer.
pub unsafe fn negotiate(
    interface: *mut Interface,
    instance: InstanceProc,
    device: DeviceProc,
    ensure_initialized: impl FnOnce() -> bool,
) -> Status {
    contain(FAILED, || {
        if interface.is_null() {
            return FAILED;
        }
        // SAFETY: inspect the header only. Output slots may be uninitialized.
        let supported = unsafe { (*interface).kind == INTERFACE && (*interface).version >= 2 };
        if !supported || !ensure_initialized() {
            return FAILED;
        }
        // SAFETY: the loader owns and exclusively lends the output fields.
        unsafe {
            (*interface).version = 2;
            (*interface).instance = Some(instance);
            (*interface).device = Some(device);
            (*interface).physical = None;
        }
        Status::SUCCESS
    })
}

// The two link types differ only in the last resolver's signature.
#[repr(C)]
struct Link<F> {
    next: *mut Self,
    instance: Option<InstanceProc>,
    other: Option<F>,
}

// Prefix through the selected union member. The instance loader union can
// have a larger tail. Never read or write this structure as a whole.
#[repr(C)]
struct Node<T> {
    tag: Tag,
    next: *const c_void,
    function: u32,
    member: T,
}

unsafe fn member<T>(mut head: *const c_void, tag: Tag, function: u32) -> Option<*mut T> {
    while !head.is_null() {
        let node = head.cast::<Node<T>>();
        // SAFETY: all chain nodes have the common header. Only loader nodes
        // with the requested tag have a function field. It selects T.
        unsafe {
            if (*node).tag == tag && (*node).function == function {
                return Some(ptr::addr_of!((*node).member).cast_mut());
            }
            head = (*node).next;
        }
    }
    None
}

unsafe fn consume<F, R>(
    head: *const c_void,
    tag: Tag,
    select: impl FnOnce(*const Link<F>) -> Option<R>,
) -> Option<R> {
    // SAFETY: the caller pairs the loader tag with its concrete link type.
    let cursor = unsafe { member::<*mut Link<F>>(head, tag, LINK)? };
    // SAFETY: read only the selected fields. A loader may omit other resolvers.
    let link = NonNull::new(unsafe { cursor.read() })?.as_ptr();
    let resolver = select(link)?;
    // SAFETY: the loader exclusively lends the cursor to the current layer.
    unsafe { cursor.write((*link).next) };
    Some(resolver)
}

/// Loader-provided entry points for a layer's own device, below this layer.
pub type Make = unsafe extern "system" fn(
    vk::Instance,
    vk::PhysicalDevice,
    *const vk::DeviceCreateInfo<'_>,
    *const vk::AllocationCallbacks<'_>,
    *mut vk::Device,
    InstanceProc,
    *mut Option<DeviceProc>,
) -> Status;
pub type Close = unsafe extern "system" fn(
    vk::Device,
    *const vk::AllocationCallbacks<'_>,
    vk::PFN_vkDestroyDevice,
);
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Callbacks {
    pub make: Option<Make>,
    pub close: Option<Close>,
}

#[derive(Clone, Copy)]
pub struct Instance {
    pub callbacks: Option<Callbacks>,
    pub handle: vk::Instance,
    pub get_proc: InstanceProc,
}

pub struct Device {
    pub handle: vk::Device,
    pub get_proc: DeviceProc,
    pub set_data: SetDeviceData,
}

// Only a successful lower call transfers rollback responsibility. Catch
// publisher unwinds while that responsibility and the allocator are live.
unsafe fn finish<H: vk::Handle + Copy>(
    status: Status,
    output: *mut H,
    publish: impl FnOnce(H) -> Status,
    rollback: impl FnOnce(H) -> bool,
) -> Status {
    if status != Status::SUCCESS {
        return status;
    }
    // SAFETY: a successful lower call initialized the loader's slot.
    let handle = unsafe { output.read() };
    if handle.as_raw() == 0 {
        return FAILED;
    }
    let result = contain(FAILED, || publish(handle));
    if result != Status::SUCCESS && rollback(handle) {
        // SAFETY: the lower handle was destroyed and never published.
        unsafe { output.write(H::from_raw(0)) };
    }
    result
}

/// # Safety
/// Non-null inputs must satisfy vkCreateInstance and the loader chain ABI.
/// The link cursor and output slot must be exclusively writable. Resolvers
/// must return correctly typed functions. Publish must commit atomically and
/// leave no references to the new instance on failure or unwind.
pub unsafe fn create_instance(
    info: *const vk::InstanceCreateInfo<'_>,
    allocator: *const vk::AllocationCallbacks<'_>,
    output: *mut vk::Instance,
    publish: impl FnOnce(Instance) -> Status,
) -> Status {
    contain(FAILED, || {
        if info.is_null() || output.is_null() {
            return FAILED;
        }
        // SAFETY: the instance link's third field is a physical device resolver.
        let Some(get_proc) = (unsafe {
            consume::<InstanceProc, _>((*info).p_next, Tag::LOADER_INSTANCE_CREATE_INFO, |l| {
                (*l).instance
            })
        }) else {
            return FAILED;
        };
        // SAFETY: the lower resolver implements these named Vulkan commands.
        let Some(raw) = (unsafe { get_proc(vk::Instance::null(), c"vkCreateInstance".as_ptr()) })
        else {
            return FAILED;
        };
        // SAFETY: global resolution above determines the function signature.
        let create =
            unsafe { mem::transmute::<unsafe extern "system" fn(), vk::PFN_vkCreateInstance>(raw) };
        // SAFETY: preserve the loader's output storage and allocator. Rollback
        // uses the dispatch for that same live handle before returning.
        unsafe {
            finish(
                create(info, allocator, output),
                output,
                |handle| {
                    publish(Instance {
                        handle,
                        get_proc,
                        // VK_LOADER_LAYER_CREATE_DEVICE_CALLBACK. Copy the pair before returning.
                        callbacks: member::<Callbacks>(
                            (*info).p_next,
                            Tag::LOADER_INSTANCE_CREATE_INFO,
                            2,
                        )
                        .map(|p| p.read()),
                    })
                },
                |handle| {
                    let Some(raw) = get_proc(handle, c"vkDestroyInstance".as_ptr()) else {
                        return false;
                    };
                    let destroy = mem::transmute::<
                        unsafe extern "system" fn(),
                        vk::PFN_vkDestroyInstance,
                    >(raw);
                    destroy(handle, allocator);
                    true
                },
            )
        }
    })
}

/// # Safety
/// Non-null inputs must satisfy vkCreateDevice and the loader chain ABI.
/// The create function must belong to the physical device's parent. The
/// cursor and output slot must be exclusively writable. Resolvers must
/// return correctly typed functions. Publish must leave no references to
/// the new device on failure or unwind.
pub unsafe fn create_device(
    create: Option<vk::PFN_vkCreateDevice>,
    physical: vk::PhysicalDevice,
    info: *const vk::DeviceCreateInfo<'_>,
    allocator: *const vk::AllocationCallbacks<'_>,
    output: *mut vk::Device,
    publish: impl FnOnce(Device) -> Status,
) -> Status {
    contain(FAILED, || {
        // SAFETY: consume the link before any feature chain is copied.
        let Some(link) = (unsafe { DeviceLink::take(create, info, output) }) else {
            return FAILED;
        };
        // SAFETY: original loader inputs and the matching device link.
        unsafe { link.create(physical, info, allocator, output, publish) }
    })
}

pub(crate) struct DeviceLink {
    create: vk::PFN_vkCreateDevice,
    get_proc: DeviceProc,
    set_data: SetDeviceData,
}

impl DeviceLink {
    /// The original loader chain must be live with an exclusively writable cursor.
    pub(crate) unsafe fn take(
        create: Option<vk::PFN_vkCreateDevice>,
        info: *const vk::DeviceCreateInfo<'_>,
        output: *mut vk::Device,
    ) -> Option<Self> {
        let create = create?;
        if info.is_null() || output.is_null() {
            return None;
        }
        // SAFETY: select only the device link and device callback union arms.
        let head = unsafe { (*info).p_next };
        let tag = Tag::LOADER_DEVICE_CREATE_INFO;
        // SAFETY: the device link ends with the device resolver.
        let get_proc = unsafe { consume::<DeviceProc, _>(head, tag, |l| (*l).other)? };
        // SAFETY: the selected loader callback slot contains a nullable function.
        let set_data = unsafe {
            member::<Option<SetDeviceData>>(head, tag, DATA_CALLBACK).and_then(|p| p.read())
        }?;
        Some(Self {
            create,
            get_proc,
            set_data,
        })
    }

    /// Same contract as create_device, using the prepared description for
    /// the original device. A consumed link can issue only one lower call.
    pub(crate) unsafe fn create(
        self,
        physical: vk::PhysicalDevice,
        info: *const vk::DeviceCreateInfo<'_>,
        allocator: *const vk::AllocationCallbacks<'_>,
        output: *mut vk::Device,
        publish: impl FnOnce(Device) -> Status,
    ) -> Status {
        let Self {
            create,
            get_proc,
            set_data,
        } = self;
        // SAFETY: create and rollback use the same device chain and allocator.
        unsafe {
            finish(
                create(physical, info, allocator, output),
                output,
                |handle| {
                    publish(Device {
                        handle,
                        get_proc,
                        set_data,
                    })
                },
                |handle| {
                    let Some(raw) = get_proc(handle, c"vkDestroyDevice".as_ptr()) else {
                        return false;
                    };
                    let destroy =
                        mem::transmute::<unsafe extern "system" fn(), vk::PFN_vkDestroyDevice>(raw);
                    destroy(handle, allocator);
                    true
                },
            )
        }
    }
}
