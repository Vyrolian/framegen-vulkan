// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
use ash::vk::{
    self, DeviceQueueCreateFlags as Flags, DeviceQueueCreateInfo as Request,
    QueueFamilyProperties as Family, QueueFlags,
};
use fgvk_dispatch::queues::{route, ApplicationFamily, Plan, Queue, Route, Settings};
use std::{path::Path, process::Command, ptr, slice};

const ENABLED: Settings = Settings {
    provisioned: true,
    compute_present: true,
    worker_requested: true,
    dma_buf: true,
    gamescope: false,
};

fn family(flags: QueueFlags, count: u32) -> Family {
    Family {
        queue_count: count,
        queue_flags: flags,
        timestamp_valid_bits: 64,
        ..Family::default()
    }
}

fn request(family: u32, priorities: &[f32]) -> Request<'_> {
    Request::default()
        .queue_family_index(family)
        .queue_priorities(priorities)
}

#[test]
fn graphics_and_compute_grow_without_changing_caller_storage() {
    let families = [
        family(QueueFlags::GRAPHICS, 4),
        family(QueueFlags::COMPUTE, 2),
    ];
    let mut priority = vk::DeviceQueueGlobalPriorityCreateInfoKHR::default();
    let requests = [
        request(0, &[0.3]).flags(Flags::PROTECTED),
        request(1, &[0.4]),
        request(0, &[0.5, 0.8]).push_next(&mut priority),
    ];
    let plan = Plan::select(ENABLED, true, &requests, &families, 0x10de, &[]);
    assert_eq!(
        plan.graphics,
        Some(Queue {
            family: 0,
            index: 2
        })
    );
    assert_eq!(
        plan.worker,
        Some(Queue {
            family: 1,
            index: 1
        })
    );
    // SAFETY: priorities are live for this entire synchronous call.
    let result = unsafe {
        plan.with_requests(&requests, |lower| {
            assert_eq!(lower.len(), 3);
            assert_eq!(lower[0].flags, Flags::PROTECTED);
            assert_eq!(lower[0].p_queue_priorities, requests[0].p_queue_priorities);
            assert_eq!(lower[2].p_next, requests[2].p_next);
            for (i, expected) in [(1, &[0.4, 0.4][..]), (2, &[0.5, 0.8, 0.8][..])] {
                assert_eq!(
                    slice::from_raw_parts(
                        lower[i].p_queue_priorities,
                        lower[i].queue_count as usize
                    ),
                    expected
                );
            }
            vk::Result::ERROR_FEATURE_NOT_PRESENT
        })
    };
    assert_eq!(result, vk::Result::ERROR_FEATURE_NOT_PRESENT);
    assert_eq!(requests.map(|q| q.queue_count), [1, 1, 2]);
    let full = [
        family(QueueFlags::GRAPHICS, 3),
        family(QueueFlags::COMPUTE, 1),
    ];
    let plan = Plan::select(ENABLED, true, &requests, &full, 0x10de, &[]);
    assert_eq!(
        plan,
        Plan {
            work_family: Some(0),
            ..Plan::default()
        }
    );
    // SAFETY: unchanged inputs, synchronous comparison only.
    assert_eq!(
        unsafe {
            plan.with_requests(&requests, |lower| {
                assert!(ptr::eq(lower.as_ptr(), requests.as_ptr()));
                vk::Result::SUCCESS
            })
        },
        vk::Result::SUCCESS
    );
}

#[test]
fn private_output_skips_flagged_and_full_families() {
    let families = [
        family(QueueFlags::GRAPHICS, 1),
        family(QueueFlags::COMPUTE, 2),
        family(QueueFlags::COMPUTE, 1),
        family(QueueFlags::COMPUTE, 4),
    ];
    let requests = [
        request(0, &[1.0]),
        request(1, &[0.2]).flags(Flags::PROTECTED),
        request(2, &[0.7]),
    ];
    for (vendor, index) in [(0x10de, 1), (0x1002, 0)] {
        let plan = Plan::select(ENABLED, true, &requests, &families, vendor, &[]);
        assert_eq!(plan.graphics, None);
        assert_eq!(plan.worker, Some(Queue { family: 3, index }));
        // SAFETY: original priorities and all lower borrows remain in scope.
        let status = unsafe {
            plan.with_requests(&requests, |lower| {
                assert_eq!(lower.len(), 4);
                assert_eq!(lower[3].queue_family_index, 3);
                assert_eq!(lower[3].queue_count, index + 1);
                assert!(
                    slice::from_raw_parts(lower[3].p_queue_priorities, index as usize + 1)
                        .iter()
                        .all(|&v| v == 1.0)
                );
                vk::Result::SUCCESS
            })
        };
        assert_eq!(status, vk::Result::SUCCESS);
    }
}

#[test]
fn dma_requires_full_extension_set_and_the_native_nvidia_pair() {
    let names = [
        c"VK_EXT_external_memory_dma_buf",
        c"VK_EXT_image_drm_format_modifier",
        c"VK_EXT_queue_family_foreign",
        c"VK_KHR_external_memory_fd",
        c"VK_KHR_external_semaphore_fd",
        c"VK_KHR_external_fence_fd",
        c"VK_EXT_physical_device_drm",
    ]
    .map(|n| {
        vk::ExtensionProperties::default()
            .extension_name(n)
            .unwrap()
    });
    let mut families = [
        family(QueueFlags::GRAPHICS, 1),
        family(QueueFlags::TRANSFER, 1),
        family(QueueFlags::COMPUTE, 4),
    ];
    let requests = [request(0, &[1.0])];
    let plan = |settings, vendor, names: &[vk::ExtensionProperties]| {
        Plan::select(settings, true, &requests, &families, vendor, names)
    };
    assert!(plan(ENABLED, 0x10de, &names).dma_buf);
    for i in 0..names.len() {
        let mut partial = names.to_vec();
        let _ = partial.remove(i);
        assert!(!plan(ENABLED, 0x10de, &partial).dma_buf);
    }
    assert!(!plan(ENABLED, 0x1002, &names).dma_buf);
    assert_eq!(plan(ENABLED, 0x8086, &names).worker, None);
    let gamescope = Settings {
        gamescope: true,
        ..ENABLED
    };
    assert!(!plan(gamescope, 0x10de, &names).dma_buf);
    for off in [
        Settings {
            compute_present: false,
            ..gamescope
        },
        Settings {
            worker_requested: false,
            ..gamescope
        },
        Settings {
            provisioned: false,
            ..ENABLED
        },
    ] {
        assert_eq!(plan(off, 0x10de, &names).worker, None);
    }
    assert_eq!(
        Plan::select(ENABLED, false, &requests, &families, 0x10de, &names),
        Plan::default()
    );
    for i in [0, 2] {
        families[i].timestamp_valid_bits = 32;
        assert_eq!(
            Plan::select(ENABLED, true, &requests, &families, 0x10de, &names).worker,
            None
        );
        families[i].timestamp_valid_bits = 64;
    }
}

#[test]
fn amd_advertising_uses_only_the_returned_prefix() {
    let graphics = family(QueueFlags::GRAPHICS, 1);
    let compute = family(QueueFlags::COMPUTE, 4);
    let mut extended = [graphics, compute, compute]
        .map(|f| vk::QueueFamilyProperties2::default().queue_family_properties(f));
    ENABLED.advertise(
        0x1002,
        extended.iter_mut().map(|p| &mut p.queue_family_properties),
    );
    assert_eq!(
        extended.map(|p| p.queue_family_properties.queue_count),
        [1, 3, 4]
    );
    for mut query in [
        [graphics, graphics, compute],
        [compute, graphics, compute],
        [graphics, family(QueueFlags::COMPUTE, 1), compute],
    ] {
        let before = query.map(|f| f.queue_count);
        ENABLED.advertise(0x1002, &mut query);
        assert_eq!(query.map(|f| f.queue_count), before);
    }
    let mut query = [graphics, compute];
    ENABLED.advertise(0x1002, &mut query[..1]);
    ENABLED.advertise(0x10de, &mut query);
    Settings {
        worker_requested: false,
        ..ENABLED
    }
    .advertise(0x1002, &mut query);
    assert_eq!(query[1].queue_count, 4);
    ENABLED.advertise(0x1002, &mut query);
    assert_eq!(query[1].queue_count, 3);
}

#[test]
fn cpp_family_routes_and_support_queries() {
    let exe = Path::new(env!("CARGO_TARGET_TMPDIR")).join("family-routes");
    let revision = include_str!("../../../vulkan-headers-revision.txt").trim();
    let include = std::env::var_os("FGVK_VULKAN_HEADERS_INCLUDE_DIR")
        .unwrap_or_else(|| format!("../../build/vulkan-headers/{revision}/include").into());
    let status = Command::new(std::env::var_os("CXX").unwrap_or_else(|| "c++".into()))
        .args(["-std=c++20", "-I../../fgvk-render/src", "-I"])
        .arg(include)
        .args(["tests/queues.cpp", "-o"])
        .arg(&exe)
        .status()
        .unwrap();
    assert!(
        status.success(),
        "set FGVK_VULKAN_HEADERS_INCLUDE_DIR to the Vulkan headers include directory"
    );
    let output = Command::new(exe).output().unwrap();
    assert!(output.status.success());
    let rows = String::from_utf8(output.stdout).unwrap();
    assert_eq!(rows.lines().count(), 1728);
    for row in rows.lines() {
        let [flags, mask, worker, states, expected, queries]: [u32; 6] = row
            .split_whitespace()
            .map(|v| v.parse().unwrap())
            .collect::<Vec<_>>()
            .try_into()
            .unwrap();
        let application = [1, 2].map(|family| ApplicationFamily {
            family,
            flags: Flags::from_raw((flags >> (family - 1)) & 1),
        });
        let sharing: Vec<_> = (0..3).filter(|i| mask & (1 << i) != 0).collect();
        let mut calls = 0;
        let actual = route(&application, &sharing, 0, worker != 0, |family| {
            calls = calls * 4 + family + 1;
            match (states / 3u32.pow(family)) % 3 {
                0 => Some(false),
                1 => Some(true),
                _ => None,
            }
        });
        assert_eq!(
            (actual, calls),
            (
                [Route::Caller, Route::Private, Route::Native][expected as usize],
                queries
            ),
            "{row}"
        );
    }
}
