// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
mod device;
use super::*;
use ash::vk::Handle;
use std::{
    cell::{Cell, RefCell},
    ffi::{c_char, CStr},
    mem::{offset_of, size_of},
};

#[test]
#[cfg(target_pointer_width = "64")]
fn loader_abi_matches_vk_layer_header() {
    // vk_layer.h v1.4.365, Linux LP64. Only the first selected union member
    // is accessed, so the size of the instance union tail is immaterial.
    assert_eq!(size_of::<Interface>(), 48);
    assert_eq!(offset_of!(Interface, next), 8);
    assert_eq!(offset_of!(Interface, version), 16);
    assert_eq!(offset_of!(Interface, instance), 24);
    assert_eq!(offset_of!(Interface, device), 32);
    assert_eq!(offset_of!(Interface, physical), 40);
    assert_eq!(size_of::<Link<InstanceProc>>(), 24);
    assert_eq!(size_of::<Link<DeviceProc>>(), 24);
    assert_eq!(offset_of!(Link<InstanceProc>, instance), 8);
    assert_eq!(offset_of!(Link<DeviceProc>, other), 16);
    assert_eq!(offset_of!(Node<*mut Link<InstanceProc>>, function), 16);
    assert_eq!(offset_of!(Node<*mut Link<InstanceProc>>, member), 24);
    assert_eq!(offset_of!(Node<*mut Link<DeviceProc>>, member), 24);
    assert_eq!(offset_of!(Node<Option<SetDeviceData>>, member), 24);
}

#[test]
#[cfg(target_pointer_width = "32")]
fn loader_abi_matches_vk_layer_header() {
    // The same declarations compiled with -m32.
    assert_eq!(size_of::<Interface>(), 24);
    assert_eq!(offset_of!(Interface, next), 4);
    assert_eq!(offset_of!(Interface, version), 8);
    assert_eq!(offset_of!(Interface, instance), 12);
    assert_eq!(offset_of!(Interface, device), 16);
    assert_eq!(offset_of!(Interface, physical), 20);
    assert_eq!(size_of::<Link<InstanceProc>>(), 12);
    assert_eq!(size_of::<Link<DeviceProc>>(), 12);
    assert_eq!(offset_of!(Link<InstanceProc>, instance), 4);
    assert_eq!(offset_of!(Link<DeviceProc>, other), 8);
    assert_eq!(offset_of!(Node<*mut Link<InstanceProc>>, function), 8);
    assert_eq!(offset_of!(Node<*mut Link<InstanceProc>>, member), 12);
    assert_eq!(offset_of!(Node<*mut Link<DeviceProc>>, member), 12);
    assert_eq!(offset_of!(Node<Option<SetDeviceData>>, member), 12);
}

#[derive(Debug, PartialEq)]
enum Call {
    Create(u64, usize, usize, usize, u64),
    Destroy(u64, usize),
    SetData(u64),
}

thread_local! {
    static CALLS: RefCell<Vec<Call>> = const { RefCell::new(Vec::new()) };
    static NAMES: RefCell<Vec<std::ffi::CString>> = const { RefCell::new(Vec::new()) };
    static ENUMERATIONS: Cell<u32> = const { Cell::new(0) };
    static ENUMERATED: Cell<Status> = const { Cell::new(Status::SUCCESS) };
    static LOWER: Cell<Status> = const { Cell::new(Status::SUCCESS) };
    static OMIT_DESTROY: Cell<bool> = const { Cell::new(false) };
}

fn record(call: Call) {
    CALLS.with(|calls| calls.borrow_mut().push(call));
}

fn take() -> Vec<Call> {
    CALLS.with(|calls| calls.take())
}

unsafe extern "system" fn make_instance(
    info: *const vk::InstanceCreateInfo<'_>,
    allocator: *const vk::AllocationCallbacks<'_>,
    output: *mut vk::Instance,
) -> Status {
    // SAFETY: each test supplies a prefilled loader slot.
    unsafe {
        record(Call::Create(
            0,
            info as usize,
            allocator as usize,
            output as usize,
            (*output).as_raw(),
        ));
        for i in 0..(*info).enabled_extension_count as usize {
            let name = CStr::from_ptr(*(*info).pp_enabled_extension_names.add(i));
            NAMES.with(|names| names.borrow_mut().push(name.to_owned()));
        }
        if LOWER.get() == Status::SUCCESS {
            *output = vk::Instance::from_raw(42);
        }
    }
    LOWER.get()
}

unsafe extern "system" fn make_device(
    physical: vk::PhysicalDevice,
    info: *const vk::DeviceCreateInfo<'_>,
    allocator: *const vk::AllocationCallbacks<'_>,
    output: *mut vk::Device,
) -> Status {
    // SAFETY: each test supplies a prefilled loader slot.
    unsafe {
        record(Call::Create(
            physical.as_raw(),
            info as usize,
            allocator as usize,
            output as usize,
            (*output).as_raw(),
        ));
        *output = vk::Device::from_raw(43);
    }
    Status::SUCCESS
}

unsafe extern "system" fn destroy_instance(
    handle: vk::Instance,
    allocator: *const vk::AllocationCallbacks<'_>,
) {
    record(Call::Destroy(handle.as_raw(), allocator as usize));
}

unsafe extern "system" fn destroy_device(
    handle: vk::Device,
    allocator: *const vk::AllocationCallbacks<'_>,
) {
    record(Call::Destroy(handle.as_raw(), allocator as usize));
}

unsafe extern "system" fn set_data(handle: vk::Device, _: *mut c_void) -> Status {
    record(Call::SetData(handle.as_raw()));
    Status::SUCCESS
}

unsafe extern "system" fn instance_proc(
    handle: vk::Instance,
    name: *const c_char,
) -> vk::PFN_vkVoidFunction {
    // SAFETY: the adapter supplies static C strings and restores these types.
    unsafe {
        match (handle.as_raw(), CStr::from_ptr(name).to_bytes()) {
            (0, b"vkCreateInstance") => Some(mem::transmute::<
                vk::PFN_vkCreateInstance,
                unsafe extern "system" fn(),
            >(make_instance)),
            (42, b"vkDestroyInstance") if !OMIT_DESTROY.get() => {
                Some(mem::transmute::<
                    vk::PFN_vkDestroyInstance,
                    unsafe extern "system" fn(),
                >(destroy_instance))
            }
            _ => None,
        }
    }
}

unsafe extern "system" fn device_proc(
    handle: vk::Device,
    name: *const c_char,
) -> vk::PFN_vkVoidFunction {
    // SAFETY: the adapter supplies a static C string and restores this type.
    unsafe {
        if handle.as_raw() == 43 && CStr::from_ptr(name) == c"vkDestroyDevice" {
            Some(mem::transmute::<
                vk::PFN_vkDestroyDevice,
                unsafe extern "system" fn(),
            >(destroy_device))
        } else {
            None
        }
    }
}

#[test]
fn negotiation_is_repeatable_and_failures_preserve_outputs() {
    let next = ptr::from_mut(&mut 1u32).cast();
    let mut data = Interface {
        kind: 0,
        next,
        version: 9,
        instance: None,
        device: None,
        physical: Some(instance_proc),
    };
    let started = Cell::new(false);
    let start = || {
        started.set(true);
        true
    };
    // SAFETY: writable interface, fake resolvers and intentional null input.
    unsafe {
        assert_eq!(
            negotiate(ptr::null_mut(), instance_proc, device_proc, start),
            FAILED
        );
        assert_eq!(
            negotiate(&mut data, instance_proc, device_proc, start),
            FAILED
        );
        data.kind = INTERFACE;
        data.version = 1;
        assert_eq!(
            negotiate(&mut data, instance_proc, device_proc, start),
            FAILED
        );
        assert!(!started.get());
        data.version = 9;
        assert_eq!(
            negotiate(&mut data, instance_proc, device_proc, || false),
            FAILED
        );
        assert_eq!(
            negotiate(&mut data, instance_proc, device_proc, || panic!("startup")),
            FAILED
        );
        assert_eq!(data.version, 9);
        assert!(data.instance.is_none() && data.device.is_none() && data.physical.is_some());
        for _ in 0..2 {
            assert_eq!(
                negotiate(&mut data, instance_proc, device_proc, start),
                Status::SUCCESS
            );
            assert_eq!(data.version, 2);
            assert_eq!(data.next, next);
            assert!(data.instance.is_some() && data.device.is_some() && data.physical.is_none());
        }
        assert!(started.get());
    }
}

#[test]
fn instance_publication_owns_exactly_one_rollback() {
    for (lower, publish, unwind, omit_destroy) in [
        (Status::SUCCESS, Status::SUCCESS, false, false),
        (
            Status::ERROR_EXTENSION_NOT_PRESENT,
            Status::SUCCESS,
            false,
            false,
        ),
        (
            Status::SUCCESS,
            Status::ERROR_OUT_OF_HOST_MEMORY,
            false,
            false,
        ),
        (Status::SUCCESS, FAILED, true, false),
        (Status::SUCCESS, FAILED, false, true),
    ] {
        LOWER.set(lower);
        OMIT_DESTROY.set(omit_destroy);
        let mut tail = Link::<InstanceProc> {
            next: ptr::null_mut(),
            instance: None,
            other: None,
        };
        let mut link = Link {
            next: &mut tail,
            instance: Some(instance_proc),
            other: None,
        };
        let mut node = Node {
            tag: Tag::LOADER_INSTANCE_CREATE_INFO,
            next: ptr::null(),
            function: LINK,
            member: ptr::from_mut(&mut link),
        };
        let unrelated = vk::BaseInStructure {
            s_type: Tag::APPLICATION_INFO,
            p_next: ptr::from_mut(&mut node).cast(),
            ..Default::default()
        };
        let info = vk::InstanceCreateInfo {
            p_next: ptr::from_ref(&unrelated).cast(),
            ..Default::default()
        };
        let alloc = vk::AllocationCallbacks::default();
        let mut output = vk::Instance::from_raw(17);
        let mut expected = vec![Call::Create(
            0,
            ptr::from_ref(&info) as usize,
            ptr::from_ref(&alloc) as usize,
            ptr::from_mut(&mut output) as usize,
            17,
        )];
        let mut seen = None;
        // SAFETY: all nodes, loader storage and allocator stay live for the call.
        let result = unsafe {
            create_instance(&info, &alloc, &mut output, |instance| {
                seen = Some(instance.handle.as_raw());
                if unwind {
                    panic!("private setup");
                }
                publish
            })
        };
        assert_eq!(node.member, ptr::from_mut(&mut tail));
        if lower != Status::SUCCESS {
            assert_eq!(result, lower);
            assert_eq!(seen, None);
            assert_eq!(output.as_raw(), 17);
        } else {
            assert_eq!(seen, Some(42));
            assert_eq!(result, publish);
            if result != Status::SUCCESS && !omit_destroy {
                expected.push(Call::Destroy(42, ptr::from_ref(&alloc) as usize));
                assert_eq!(output, vk::Instance::null());
            } else {
                assert_eq!(output.as_raw(), 42);
            }
        }
        assert_eq!(take(), expected);
    }
}

#[test]
fn device_link_and_callback_have_separate_ownership() {
    for (parent, resolver, callback, publish) in [
        (false, true, true, false),
        (true, false, true, false),
        (true, true, false, false),
        (true, true, true, false),
        (true, true, true, true),
    ] {
        let tag = Tag::LOADER_DEVICE_CREATE_INFO;
        let mut link = Link::<DeviceProc> {
            next: ptr::null_mut(),
            instance: None,
            other: resolver.then_some(device_proc),
        };
        let mut node = Node {
            tag,
            next: ptr::null(),
            function: LINK,
            member: ptr::from_mut(&mut link),
        };
        let data = Node::<Option<SetDeviceData>> {
            tag,
            next: ptr::from_mut(&mut node).cast(),
            function: DATA_CALLBACK,
            member: callback.then_some(set_data),
        };
        let info = vk::DeviceCreateInfo {
            p_next: ptr::from_ref(&data).cast(),
            ..Default::default()
        };
        let mut output = vk::Device::from_raw(18);
        let mut expected = vec![
            Call::Create(
                7,
                ptr::from_ref(&info) as usize,
                0,
                ptr::from_mut(&mut output) as usize,
                18,
            ),
            Call::SetData(43),
        ];
        // SAFETY: the fake device chain and prefilled output live for the call.
        let result = unsafe {
            create_device(
                parent.then_some(make_device),
                vk::PhysicalDevice::from_raw(7),
                &info,
                ptr::null(),
                &mut output,
                |device| {
                    assert_eq!(
                        (device.set_data)(device.handle, ptr::null_mut()),
                        Status::SUCCESS
                    );
                    if publish {
                        Status::SUCCESS
                    } else {
                        Status::ERROR_OUT_OF_HOST_MEMORY
                    }
                },
            )
        };
        assert_eq!(node.member.is_null(), parent && resolver);
        if !parent || !resolver || !callback {
            assert_eq!(result, FAILED);
            assert_eq!(output.as_raw(), 18);
            assert!(take().is_empty());
            continue;
        }
        if publish {
            assert_eq!(result, Status::SUCCESS);
            assert_eq!(output.as_raw(), 43);
        } else {
            assert_eq!(result, Status::ERROR_OUT_OF_HOST_MEMORY);
            assert_eq!(output, vk::Device::null());
            expected.push(Call::Destroy(43, 0));
        }
        assert_eq!(take(), expected);
    }
}

#[test]
fn incomplete_instance_chain_never_publishes_or_destroys() {
    unsafe extern "system" fn no_create(
        _: vk::Instance,
        _: *const c_char,
    ) -> vk::PFN_vkVoidFunction {
        None
    }
    let mut output = vk::Instance::from_raw(91);
    let mut published = false;
    let mut run = |head| {
        let info = vk::InstanceCreateInfo {
            p_next: head,
            ..Default::default()
        };
        // SAFETY: all supplied nodes are live for the call, including the
        // deliberate null cursor and absent dispatch slots.
        let status = unsafe {
            create_instance(&info, ptr::null(), &mut output, |_| {
                published = true;
                Status::SUCCESS
            })
        };
        assert_eq!(status, FAILED);
    };
    run(ptr::null());
    let mut node = Node::<*mut Link<InstanceProc>> {
        tag: Tag::LOADER_INSTANCE_CREATE_INFO,
        next: ptr::null(),
        function: LINK,
        member: ptr::null_mut(),
    };
    run(ptr::from_mut(&mut node).cast());
    let mut link = Link {
        next: ptr::null_mut(),
        instance: None,
        other: None,
    };
    node.member = &mut link;
    run(ptr::from_mut(&mut node).cast());
    assert!(!node.member.is_null());
    link.instance = Some(no_create);
    node.member = &mut link;
    run(ptr::from_mut(&mut node).cast());
    assert!(node.member.is_null());
    assert!(!published);
    assert_eq!(output.as_raw(), 91);
    assert!(take().is_empty());
}

unsafe extern "system" fn enumerate(
    layer: *const c_char,
    count: *mut u32,
    entries: *mut vk::ExtensionProperties,
) -> Status {
    ENUMERATIONS.set(ENUMERATIONS.get() + 1);
    if !layer.is_null() {
        return Status::ERROR_LAYER_NOT_PRESENT;
    }
    let names = [
        c"VK_EXT_surface_maintenance1",
        c"VK_KHR_surface",
        c"VK_KHR_get_surface_capabilities2",
        c"VK_KHR_surface_maintenance1",
    ];
    // SAFETY: query provides a writable count and, on the second call,
    // at least that many properties. Simulate a shrinking list.
    unsafe {
        if entries.is_null() {
            *count = names.len() as u32 + 1;
            return Status::SUCCESS;
        }
        if (*count as usize) < names.len() {
            return Status::INCOMPLETE;
        }
        *count = names.len() as u32;
        for (i, name) in names.iter().enumerate() {
            entries.add(i).write(
                vk::ExtensionProperties::default()
                    .extension_name(name)
                    .unwrap(),
            );
        }
    }
    ENUMERATED.get()
}

#[test]
fn instance_negotiation_preserves_requested_names_and_ignores_partial_support() {
    use crate::extensions::{self, SurfaceSupport};
    for (provisioned, result) in [
        (false, Status::SUCCESS),
        (true, Status::SUCCESS),
        (true, Status::INCOMPLETE),
        (true, Status::ERROR_LAYER_NOT_PRESENT),
    ] {
        ENUMERATIONS.set(0);
        ENUMERATED.set(result);
        let mut link = Link::<InstanceProc> {
            next: ptr::null_mut(),
            instance: Some(instance_proc),
            other: None,
        };
        let mut node = Node {
            tag: Tag::LOADER_INSTANCE_CREATE_INFO,
            next: ptr::null(),
            function: LINK,
            member: ptr::from_mut(&mut link),
        };
        let mut expected = vec![
            c"VK_APP_custom",
            c"VK_KHR_surface",
            c"VK_KHR_external_memory_capabilities",
        ];
        let names: Vec<_> = expected.iter().map(|s| s.as_ptr()).collect();
        let info = vk::InstanceCreateInfo {
            p_next: ptr::from_mut(&mut node).cast(),
            ..vk::InstanceCreateInfo::default().enabled_extension_names(&names)
        };
        let mut output = vk::Instance::from_raw(17);
        let mut published = None;
        // SAFETY: all names and the fake loader chain remain live through creation.
        let status = unsafe {
            extensions::create_instance(
                &info,
                ptr::null(),
                &mut output,
                provisioned,
                Some(enumerate),
                |instance, support| {
                    published = Some((instance.handle.as_raw(), support));
                    Status::SUCCESS
                },
            )
        };
        assert_eq!(status, Status::SUCCESS);
        assert_eq!(ENUMERATIONS.get(), if provisioned { 2 } else { 0 });
        assert_eq!(info.pp_enabled_extension_names, names.as_ptr());
        assert_eq!(info.enabled_extension_count, 3);
        assert!(node.member.is_null());
        let supported = provisioned && result == Status::SUCCESS;
        assert_eq!(
            published,
            Some((
                42,
                SurfaceSupport {
                    capabilities2: supported,
                    khr: supported,
                    ext: supported
                }
            ))
        );
        if supported {
            expected.extend([
                c"VK_KHR_get_surface_capabilities2",
                c"VK_KHR_surface_maintenance1",
                c"VK_EXT_surface_maintenance1",
            ]);
        }
        if provisioned {
            expected.extend([
                c"VK_KHR_get_physical_device_properties2",
                c"VK_KHR_external_semaphore_capabilities",
            ]);
        }
        let lower = NAMES.with(|names| names.take());
        assert_eq!(
            lower.iter().map(|n| n.as_c_str()).collect::<Vec<_>>(),
            expected
        );
        let calls = take();
        let [Call::Create(0, request, 0, _, 17)] = calls.as_slice() else {
            panic!("{calls:?}")
        };
        assert_eq!(*request == ptr::from_ref(&info) as usize, !provisioned);
    }
}
