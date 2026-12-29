// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
use ash::vk::{
    self, DeviceQueueCreateFlags as Flags, DeviceQueueCreateInfo as Request,
    QueueFamilyProperties as Family, QueueFlags,
};
use fgvk_dispatch::queues::{route, ApplicationFamily, CopyQueue, Plan, Queue, Route, Settings};
use std::{ptr, slice};

/// What the C++ renderer answered, recorded before its removal at 817e76db.
const RECORDED: &str = include_str!("golden/queues.txt");

const ENABLED: Settings = Settings {
    provisioned: true,
    compute_present: true,
    worker_requested: true,
    dma_buf: true,
    gamescope: false,
    nvidia_copy: None,
    nvidia_graphics: false,
    mesa_transfer: None,
    uncompressed: false,
    hidden_transfer: false,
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
fn nvidia_output_copies_have_a_private_queue_and_keep_presentation_on_compute() {
    let families = [
        family(
            QueueFlags::GRAPHICS | QueueFlags::COMPUTE | QueueFlags::TRANSFER,
            16,
        ),
        family(QueueFlags::TRANSFER | QueueFlags::SPARSE_BINDING, 2),
        family(QueueFlags::COMPUTE | QueueFlags::TRANSFER, 8),
        family(QueueFlags::VIDEO_DECODE_KHR | QueueFlags::TRANSFER, 1),
        family(QueueFlags::VIDEO_ENCODE_KHR | QueueFlags::TRANSFER, 1),
        family(QueueFlags::OPTICAL_FLOW_NV | QueueFlags::TRANSFER, 1),
    ];
    let encode = Settings {
        nvidia_copy: Some(CopyQueue::Encode),
        ..ENABLED
    };
    let transfer = Settings {
        nvidia_copy: Some(CopyQueue::Transfer),
        ..ENABLED
    };
    let select = |settings, app: &[Request<'_>], vendor| {
        Plan::select(settings, true, app, &families, vendor, &[])
    };
    let mut advertised = families;
    encode.advertise(0x10de, &mut advertised);
    assert_eq!(advertised.map(|f| f.queue_count), [16, 2, 8, 1, 1, 1]);
    transfer.advertise(0x10de, &mut advertised);
    transfer.advertise(0x10de, &mut advertised);
    assert_eq!(advertised.map(|f| f.queue_count), [16, 1, 8, 1, 1, 1]);
    let gfx = request(0, &[1.0]);
    let all_transfers = request(1, &[1.0, 0.5]);
    let video = request(4, &[1.0]);
    let plan = select(encode, &[gfx, all_transfers], 0x10de);
    assert_eq!(
        plan.copy,
        Some(Queue {
            family: 4,
            index: 0
        })
    );
    assert_eq!(
        plan.worker,
        Some(Queue {
            family: 2,
            index: 1
        })
    );
    assert_eq!(
        select(transfer, &[gfx], 0x10de).copy,
        Some(Queue {
            family: 1,
            index: 0
        })
    );
    let app = [gfx, request(1, &[0.25])];
    let plan = select(transfer, &app, 0x10de);
    assert_eq!(
        plan.copy,
        Some(Queue {
            family: 1,
            index: 1
        })
    );
    // SAFETY: the original arrays are live and the callback only reads them.
    unsafe {
        for settings in [encode, transfer] {
            let plan = select(settings, &app, 0x10de);
            assert_eq!(
                plan.with_requests(&app, |lower| {
                    let copy = plan.copy.unwrap();
                    let q = lower
                        .iter()
                        .find(|q| q.queue_family_index == copy.family)
                        .unwrap();
                    assert_eq!(q.queue_count, copy.index + 1);
                    let priority = *q.p_queue_priorities.add(copy.index as usize);
                    assert_eq!(priority, if copy.index == 0 { 1.0 } else { 0.25 });
                    assert_eq!(lower.len(), if copy.index == 0 { 4 } else { 3 });
                    vk::Result::SUCCESS
                }),
                vk::Result::SUCCESS
            );
            assert_eq!(app.map(|q| q.queue_count), [1, 1]);
        }
    }
    for (settings, taken) in [(encode, video), (transfer, all_transfers)] {
        let fallback = select(settings, &[gfx, taken], 0x10de);
        assert!(fallback.copy.is_none() && fallback.worker.is_some());
        assert!(select(
            settings,
            &[
                gfx,
                request(taken.queue_family_index, &[1.0]).flags(Flags::PROTECTED)
            ],
            0x10de
        )
        .copy
        .is_none());
        for vendor in [0x1002, 0x8086, 0] {
            assert_eq!(
                select(settings, &app, vendor),
                select(ENABLED, &app, vendor)
            );
        }
        assert!(select(
            Settings {
                compute_present: false,
                ..settings
            },
            &app,
            0x10de
        )
        .copy
        .is_none());
        let full_compute = request(2, &[1.0; 8]);
        assert!(select(settings, &[gfx, full_compute], 0x10de)
            .copy
            .is_none());
    }
}

#[test]
fn encode_is_visible_to_video_clients_but_skipped_by_transfer_and_sparse_pickers() {
    let encode = Settings {
        nvidia_copy: Some(CopyQueue::Encode),
        ..ENABLED
    };
    let video = QueueFlags::VIDEO_ENCODE_KHR;
    let sparse = QueueFlags::SPARSE_BINDING;
    let transfer = QueueFlags::TRANSFER;
    let families = [
        family(
            QueueFlags::GRAPHICS | QueueFlags::COMPUTE | transfer | sparse,
            16,
        ),
        family(transfer | sparse, 2),
        family(QueueFlags::COMPUTE | transfer | sparse, 8),
        family(QueueFlags::VIDEO_DECODE_KHR | transfer | sparse, 1),
        family(video | transfer | sparse, 1),
        family(QueueFlags::OPTICAL_FLOW_NV | transfer | sparse, 1),
    ];
    for len in 0..=families.len() {
        let mut shown = families;
        encode.advertise(0x10de, &mut shown[..len]);
        let mut expected = families.map(|f| f.queue_flags);
        if len > 4 {
            expected[4] = video;
        }
        assert_eq!(shown.map(|f| f.queue_flags), expected);
        assert_eq!(shown.map(|f| f.queue_count), [16, 2, 8, 1, 1, 1]);
    }
    let mut visible = families;
    encode.advertise(0x10de, &mut visible);
    let mask = QueueFlags::GRAPHICS | QueueFlags::COMPUTE | transfer;
    let mut app: Vec<_> = visible
        .iter()
        .enumerate()
        .filter(|(_, f)| f.queue_flags.intersects(mask))
        .map(|(i, _)| request(i as u32, &[1.0]))
        .collect();
    assert_eq!(
        Plan::select(encode, true, &app, &families, 0x10de, &[]).copy,
        Some(Queue {
            family: 4,
            index: 0
        })
    );
    app.push(request(4, &[1.0]));
    let claimed = Plan::select(encode, true, &app, &families, 0x10de, &[]);
    assert!(claimed.copy.is_none() && claimed.worker.is_some());
    let mut only_sparse = [families[4]];
    encode.advertise(0x10de, &mut only_sparse);
    assert_eq!(only_sparse[0].queue_flags, families[4].queue_flags);
    let mut multiple = families;
    multiple[4].queue_count = 2;
    let mut visible = multiple;
    encode.advertise(0x10de, &mut visible);
    assert_eq!(visible[4].queue_count, 1);
    assert_eq!(visible[4].queue_flags, multiple[4].queue_flags);
    assert_eq!(
        Plan::select(encode, true, &app, &multiple, 0x10de, &[]).copy,
        Some(Queue {
            family: 4,
            index: 1
        })
    );
}

#[test]
fn transfer_fallback_uses_the_family_where_it_reserved_space() {
    let settings = Settings {
        nvidia_copy: Some(CopyQueue::Transfer),
        ..ENABLED
    };
    let families = [
        family(QueueFlags::GRAPHICS | QueueFlags::COMPUTE, 2),
        family(QueueFlags::TRANSFER, 1),
        family(QueueFlags::COMPUTE, 2),
        family(QueueFlags::TRANSFER, 2),
    ];
    let mut visible = families;
    settings.advertise(0x10de, &mut visible);
    assert_eq!(visible.map(|f| f.queue_count), [2, 1, 2, 1]);
    let app = [request(0, &[1.0]), request(3, &[0.5])];
    let plan = Plan::select(settings, true, &app, &families, 0x10de, &[]);
    assert_eq!(
        plan.copy,
        Some(Queue {
            family: 3,
            index: 1
        })
    );
    let single = Plan::select(settings, true, &app[..1], &families[..3], 0x10de, &[]);
    assert_eq!(
        single.copy,
        Some(Queue {
            family: 1,
            index: 0
        })
    );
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
    let status = unsafe {
        plan.with_requests(&requests, |lower| {
            assert!(ptr::eq(lower.as_ptr(), requests.as_ptr()));
            vk::Result::SUCCESS
        })
    };
    assert_eq!(status, vk::Result::SUCCESS);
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
    for (vendor, index) in [(0x10de, 1), (0x1002, 0), (0x8086, 0)] {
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
fn dma_requires_the_full_extension_set_and_a_known_vendor() {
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
    for vendor in [0x10de, 0x1002, 0x8086] {
        assert!(plan(ENABLED, vendor, &names).dma_buf);
    }
    for i in 0..names.len() {
        let mut partial = names.to_vec();
        let _ = partial.remove(i);
        assert!(!plan(ENABLED, 0x10de, &partial).dma_buf);
    }
    assert!(!plan(ENABLED, 0, &names).dma_buf);
    assert_eq!(plan(ENABLED, 0, &names).worker, None);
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
    // Only the optional timing of copies needs whole timestamps. Intel's
    // older GPUs have 36 bits.
    for i in [0, 2] {
        families[i].timestamp_valid_bits = 36;
    }
    let plan = Plan::select(ENABLED, true, &requests, &families, 0x8086, &names);
    let worker = Queue {
        family: 2,
        index: 0,
    };
    assert_eq!((plan.worker, plan.dma_buf), (Some(worker), true));
}

#[test]
fn mesa_advertising_uses_only_the_returned_prefix() {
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
    ENABLED.advertise(0x8086, &mut query);
    assert_eq!(query[1].queue_count, 2);
}

#[test]
fn family_routes_and_support_queries_match_the_recorded_answers() {
    assert_eq!(RECORDED.lines().count(), 1728);
    for (i, row) in RECORDED.lines().enumerate() {
        let [flags, mask, worker, states, expected, queries]: [u32; 6] = row
            .split_whitespace()
            .map(|v| v.parse().unwrap())
            .collect::<Vec<_>>()
            .try_into()
            .unwrap();
        // The file has every combination, in order.
        assert!(mask < 8 && worker < 2 && states < 27, "{row}");
        assert_eq!(((flags * 8 + mask) * 2 + worker) * 27 + states, i as u32);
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
