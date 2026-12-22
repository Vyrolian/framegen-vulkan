// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
use super::*;
use crate::{
    device::{Created, Setup},
    extensions::SurfaceSupport,
    queues::Settings,
};
use std::{ffi::CString, slice};

#[derive(Default)]
struct Observed {
    extensions: Vec<CString>,
    queues: Vec<(u32, u32)>,
    nodes: Vec<Tag>,
    loader_advanced: bool,
    timeline: bool,
    maintenance: bool,
    other_feature: bool,
    tail: usize,
    fetched: Vec<u64>,
    bound: Vec<u64>,
}

thread_local! {
    static OBSERVED: RefCell<Observed> = RefCell::default();
    static MISSING: Cell<u64> = const { Cell::new(0) };
    static FAIL: Cell<u64> = const { Cell::new(0) };
}

unsafe extern "system" fn create(
    _: vk::PhysicalDevice,
    info: *const vk::DeviceCreateInfo<'_>,
    _: *const vk::AllocationCallbacks<'_>,
    output: *mut vk::Device,
) -> Status {
    // SAFETY: all inputs are supplied by Setup from the live fixture.
    unsafe {
        let request = &*info;
        OBSERVED.with_borrow_mut(|seen| {
            for i in 0..request.enabled_extension_count as usize {
                let name = *request.pp_enabled_extension_names.add(i);
                seen.extensions.push(CStr::from_ptr(name).to_owned());
            }
            for q in slice::from_raw_parts(
                request.p_queue_create_infos,
                request.queue_create_info_count as usize,
            ) {
                seen.queues.push((q.queue_family_index, q.queue_count));
            }
            let mut node = request.p_next.cast::<vk::BaseInStructure<'_>>();
            while !node.is_null() {
                let tag = (*node).s_type;
                seen.nodes.push(tag);
                match tag {
                    Tag::LOADER_DEVICE_CREATE_INFO => {
                        let cursor = node.cast::<Node<*mut Link<DeviceProc>>>();
                        if (*cursor).function == LINK {
                            seen.loader_advanced = (*cursor).member.is_null();
                        }
                    }
                    Tag::PHYSICAL_DEVICE_VULKAN_1_2_FEATURES => {
                        let core = &*node.cast::<vk::PhysicalDeviceVulkan12Features<'_>>();
                        seen.timeline = core.timeline_semaphore == vk::TRUE;
                        seen.other_feature = core.buffer_device_address == vk::TRUE;
                    }
                    Tag::PHYSICAL_DEVICE_TIMELINE_SEMAPHORE_FEATURES => {
                        seen.timeline = (*node
                            .cast::<vk::PhysicalDeviceTimelineSemaphoreFeatures<'_>>())
                        .timeline_semaphore
                            == vk::TRUE;
                    }
                    Tag::PHYSICAL_DEVICE_SWAPCHAIN_MAINTENANCE_1_FEATURES_EXT => {
                        seen.maintenance =
                            (*node
                                .cast::<vk::PhysicalDeviceSwapchainMaintenance1FeaturesEXT<'_>>())
                            .swapchain_maintenance1
                                == vk::TRUE;
                    }
                    _ => seen.tail = node as usize,
                }
                node = (*node).p_next;
            }
        });
        output.write(vk::Device::from_raw(43));
    }
    Status::SUCCESS
}

unsafe extern "system" fn get_queue(
    _: vk::Device,
    family: u32,
    index: u32,
    output: *mut vk::Queue,
) {
    let id = u64::from(family) * 10 + u64::from(index) + 1;
    OBSERVED.with_borrow_mut(|seen| seen.fetched.push(id));
    // SAFETY: bind provides a writable queue slot.
    unsafe {
        output.write(vk::Queue::from_raw(if MISSING.get() == id {
            0
        } else {
            id
        }))
    };
}

unsafe extern "system" fn attach(_: vk::Device, handle: *mut c_void) -> Status {
    let id = handle as u64;
    OBSERVED.with_borrow_mut(|seen| seen.bound.push(id));
    if FAIL.get() == id {
        Status::ERROR_OUT_OF_HOST_MEMORY
    } else {
        Status::SUCCESS
    }
}

unsafe extern "system" fn resolve(
    handle: vk::Device,
    name: *const c_char,
) -> vk::PFN_vkVoidFunction {
    // SAFETY: the adapter supplies static names and casts back to the matching command.
    unsafe {
        if CStr::from_ptr(name) == c"vkGetDeviceQueue" {
            Some(mem::transmute::<
                vk::PFN_vkGetDeviceQueue,
                unsafe extern "system" fn(),
            >(get_queue))
        } else {
            device_proc(handle, name)
        }
    }
}

fn run(
    provisioned: bool,
    extensions: &[&CStr],
    chain: *const c_void,
    publish: impl FnOnce(Created) -> Status,
) -> (Status, Observed) {
    let tag = Tag::LOADER_DEVICE_CREATE_INFO;
    let mut link = Link::<DeviceProc> {
        next: ptr::null_mut(),
        instance: None,
        other: Some(resolve),
    };
    let mut cursor = Node {
        tag,
        function: LINK,
        next: chain,
        member: ptr::from_mut(&mut link),
    };
    let data = Node::<Option<SetDeviceData>> {
        tag,
        function: DATA_CALLBACK,
        next: ptr::from_mut(&mut cursor).cast(),
        member: Some(attach),
    };
    let requests = [
        vk::DeviceQueueCreateInfo::default().queue_priorities(&[0.5, 0.8]),
        vk::DeviceQueueCreateInfo::default()
            .queue_family_index(1)
            .queue_priorities(&[0.2]),
        vk::DeviceQueueCreateInfo::default()
            .queue_family_index(3)
            .queue_priorities(&[0.3])
            .flags(vk::DeviceQueueCreateFlags::PROTECTED),
    ];
    let names: Vec<_> = extensions.iter().map(|s| s.as_ptr()).collect();
    let info = vk::DeviceCreateInfo {
        p_next: ptr::from_ref(&data).cast(),
        ..vk::DeviceCreateInfo::default()
            .queue_create_infos(&requests)
            .enabled_extension_names(&names)
    };
    let families = [
        vk::QueueFlags::GRAPHICS,
        vk::QueueFlags::TRANSFER,
        vk::QueueFlags::COMPUTE,
        vk::QueueFlags::PROTECTED,
    ]
    .map(|flags| vk::QueueFamilyProperties {
        queue_flags: flags,
        queue_count: 3,
        timestamp_valid_bits: 64,
        ..Default::default()
    });
    let available = [vk::ExtensionProperties::default()
        .extension_name(c"VK_KHR_swapchain_maintenance1")
        .unwrap()];
    let setup = Setup {
        parent_create: Some(create),
        physical: vk::PhysicalDevice::from_raw(9),
        active: true,
        settings: Settings {
            provisioned,
            compute_present: true,
            ..Settings::default()
        },
        vendor: 0x10de,
        families: &families,
        extensions: &available,
        surface: SurfaceSupport {
            capabilities2: true,
            khr: true,
            ext: false,
        },
    };
    let mut output = vk::Device::from_raw(18);
    let mut queried = false;
    // SAFETY: tests pass a null or live feature chain, with a writable loader
    // cursor, original request arrays and matching fake device functions.
    let result = unsafe {
        setup.create(
            &info,
            ptr::null(),
            &mut output,
            || {
                queried = true;
                true
            },
            publish,
        )
    };
    assert_eq!(
        queried,
        provisioned && extensions.contains(&c"VK_KHR_swapchain")
    );
    assert!(cursor.member.is_null());
    assert_eq!(requests[0].queue_count, 2);
    assert_eq!(info.enabled_extension_count as usize, names.len());
    let seen = OBSERVED.take();
    if result == Status::SUCCESS {
        assert_eq!(output.as_raw(), 43);
        assert!(take().is_empty());
    } else if !seen.queues.is_empty() {
        assert_eq!(output, vk::Device::null());
        assert_eq!(take(), [Call::Destroy(43, 0)]);
    } else {
        assert_eq!(output.as_raw(), 18);
        assert!(take().is_empty());
    }
    (result, seen)
}

#[test]
fn patches_only_the_required_prefix_then_registers_original_queues() {
    let tail = vk::BaseInStructure {
        s_type: Tag::from_raw(1999999999),
        ..Default::default()
    };
    let maintenance = vk::PhysicalDeviceSwapchainMaintenance1FeaturesEXT {
        p_next: ptr::from_ref(&tail).cast_mut().cast(),
        ..Default::default()
    };
    let core = vk::PhysicalDeviceVulkan12Features {
        p_next: ptr::from_ref(&maintenance).cast_mut().cast(),
        ..vk::PhysicalDeviceVulkan12Features::default().buffer_device_address(true)
    };
    let (status, seen) = run(
        true,
        &[c"VK_KHR_swapchain", c"VK_KHR_external_memory_fd"],
        ptr::from_ref(&core).cast(),
        |created| {
            assert!(created.timeline && created.maintenance);
            let queues = created.queues.unwrap();
            assert_eq!(
                queues
                    .application
                    .iter()
                    .map(|b| b.handle.as_raw())
                    .collect::<Vec<_>>(),
                [1, 2, 11]
            );
            assert_eq!(queues.families.len(), 3);
            assert_eq!(queues.work.handle.as_raw(), 1);
            assert_eq!(queues.private_present().unwrap().handle.as_raw(), 3);
            assert_eq!(queues.worker.unwrap().handle.as_raw(), 22);
            Status::SUCCESS
        },
    );
    assert_eq!(status, Status::SUCCESS);
    assert_eq!(seen.queues, [(0, 3), (1, 1), (3, 1), (2, 2)]);
    assert_eq!(seen.fetched, [1, 3, 22, 2, 11]);
    assert_eq!(seen.bound, seen.fetched);
    assert!(seen.timeline && seen.maintenance && seen.other_feature && seen.loader_advanced);
    assert_eq!(seen.nodes.len(), 5);
    assert_eq!(seen.tail, ptr::from_ref(&tail) as usize);
    assert_eq!(core.timeline_semaphore, vk::FALSE);
    assert_eq!(maintenance.swapchain_maintenance1, vk::FALSE);
    assert_eq!(
        seen.extensions
            .iter()
            .map(|n| n.as_c_str())
            .collect::<Vec<_>>(),
        [
            c"VK_KHR_swapchain",
            c"VK_KHR_external_memory_fd",
            c"VK_KHR_external_memory",
            c"VK_KHR_external_semaphore",
            c"VK_KHR_external_semaphore_fd",
            c"VK_KHR_timeline_semaphore",
            c"VK_KHR_swapchain_maintenance1",
        ]
    );
}

#[test]
fn private_queue_failures_degrade_and_application_failures_rollback() {
    for (missing, fail, expected) in [
        (0, 3, Some(22)),
        (3, 0, Some(22)),
        (0, 22, Some(3)),
        (22, 3, None),
    ] {
        MISSING.set(missing);
        FAIL.set(fail);
        let (result, seen) = run(true, &[c"VK_KHR_swapchain"], ptr::null(), |created| {
            let queues = created.queues.unwrap();
            assert_eq!(
                queues.private_present().map(|q| q.handle.as_raw()),
                expected
            );
            Status::SUCCESS
        });
        assert_eq!(result, Status::SUCCESS);
        assert!(seen.timeline && seen.maintenance);
        assert_eq!(
            seen.nodes[..2],
            [
                Tag::PHYSICAL_DEVICE_SWAPCHAIN_MAINTENANCE_1_FEATURES_EXT,
                Tag::PHYSICAL_DEVICE_TIMELINE_SEMAPHORE_FEATURES
            ]
        );
    }
    for (missing, fail) in [(1, 0), (0, 1), (0, 2), (0, 11)] {
        MISSING.set(missing);
        FAIL.set(fail);
        let mut published = false;
        let (result, _) = run(true, &[c"VK_KHR_swapchain"], ptr::null(), |_| {
            published = true;
            Status::SUCCESS
        });
        assert!(!published);
        assert_eq!(
            result,
            if missing == 1 {
                FAILED
            } else {
                Status::ERROR_OUT_OF_HOST_MEMORY
            }
        );
    }
}

#[test]
fn unknown_prefix_is_never_truncated_or_modified() {
    let timeline = vk::PhysicalDeviceTimelineSemaphoreFeatures::default();
    let unknown = vk::BaseInStructure {
        s_type: Tag::from_raw(1999999999),
        p_next: ptr::from_ref(&timeline).cast(),
        ..Default::default()
    };
    let (result, seen) = run(
        true,
        &[c"VK_KHR_swapchain"],
        ptr::from_ref(&unknown).cast(),
        |_| Status::SUCCESS,
    );
    assert_eq!(result, FAILED);
    assert!(seen.queues.is_empty());
    assert_eq!(timeline.timeline_semaphore, vk::FALSE);
    let (result, seen) = run(true, &[], ptr::from_ref(&timeline).cast(), |created| {
        assert!(created.timeline && !created.maintenance && created.queues.is_none());
        Status::SUCCESS
    });
    assert_eq!(result, Status::SUCCESS);
    assert_eq!(seen.nodes.len(), 3);
    assert!(seen.timeline && seen.fetched.is_empty());
    assert_eq!(timeline.timeline_semaphore, vk::FALSE);
}

#[test]
fn honors_upper_maintenance_only_with_name_and_feature() {
    for enabled in [false, true] {
        let maintenance = vk::PhysicalDeviceSwapchainMaintenance1FeaturesEXT::default()
            .swapchain_maintenance1(enabled);
        for names in [
            &[c"VK_KHR_swapchain"][..],
            &[c"VK_KHR_swapchain", c"VK_EXT_swapchain_maintenance1"][..],
        ] {
            let (result, seen) = run(
                false,
                names,
                ptr::from_ref(&maintenance).cast(),
                |created| {
                    assert_eq!(created.maintenance, enabled && names.len() == 2);
                    assert!(!created.timeline);
                    assert!(created.queues.unwrap().private_present().is_none());
                    Status::SUCCESS
                },
            );
            assert_eq!(result, Status::SUCCESS);
            assert_eq!(seen.fetched, [1, 2, 11]);
            assert_eq!(seen.extensions.len(), names.len());
        }
    }
}
