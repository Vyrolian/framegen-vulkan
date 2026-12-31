// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
use ash::vk::{
    self, DeviceQueueCreateFlags as Flags, DeviceQueueCreateInfo as Request,
    QueueFamilyProperties as Family, QueueFlags,
};
use fgvk_dispatch::{
    physical::Physical,
    queues::{route, ApplicationFamily, Plan, Queue, Reservation, Route, Wish},
};
use fgvk_policy::profile::CopyMode;
use std::{ptr, slice};

/// What the C++ renderer answered, recorded before its removal at 817e76db.
const RECORDED: &str = include_str!("golden/queues.txt");

const fn wish(copies: CopyMode) -> Wish {
    Wish {
        copies: Some(copies),
        dma_buf: true,
        hidden_transfer: false,
        graphics_only: false,
    }
}
const ENABLED: Wish = wish(CopyMode::Compute);

/// A card with the vendor's own driver.
fn card(vendor: u32, families: &[Family]) -> Physical {
    Physical {
        vendor,
        driver: match vendor {
            0x10de => vk::DriverId::NVIDIA_PROPRIETARY,
            0x1002 => vk::DriverId::AMD_PROPRIETARY,
            _ => vk::DriverId::default(),
        },
        api_version: vk::API_VERSION_1_3,
        families: families.to_vec(),
        ..Physical::default()
    }
}

fn select(wish: Wish, vendor: u32, families: &[Family], requests: &[Request<'_>]) -> Plan {
    Reservation::new(&card(vendor, families), wish).plan(requests)
}

fn advertise(wish: Wish, vendor: u32, shown: &mut [Family]) {
    let card = card(vendor, shown);
    Reservation::new(&card, wish).show(shown);
}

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
    let [encode, transfer] = [CopyMode::Encode, CopyMode::Transfer].map(wish);
    let select = |wish, app: &[Request<'_>], vendor| select(wish, vendor, &families, app);
    let mut advertised = families;
    advertise(encode, 0x10de, &mut advertised);
    assert_eq!(advertised.map(|f| f.queue_count), [16, 2, 8, 1, 1, 1]);
    let mut advertised = families;
    advertise(transfer, 0x10de, &mut advertised);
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
        for wish in [encode, transfer] {
            let plan = select(wish, &app, 0x10de);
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
    for (wish, taken) in [(encode, video), (transfer, all_transfers)] {
        let fallback = select(wish, &[gfx, taken], 0x10de);
        assert!(fallback.copy.is_none() && fallback.worker.is_some());
        assert!(select(
            wish,
            &[
                gfx,
                request(taken.queue_family_index, &[1.0]).flags(Flags::PROTECTED)
            ],
            0x10de
        )
        .copy
        .is_none());
        for vendor in [0x1002, 0x8086, 0] {
            assert_eq!(select(wish, &app, vendor), select(ENABLED, &app, vendor));
        }
        let full_compute = request(2, &[1.0; 8]);
        assert!(select(wish, &[gfx, full_compute], 0x10de).copy.is_none());
    }
    assert!(select(ENABLED, &app, 0x10de).copy.is_none());
}

#[test]
fn encode_is_visible_to_video_clients_but_skipped_by_transfer_and_sparse_pickers() {
    let encode = wish(CopyMode::Encode);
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
        advertise(encode, 0x10de, &mut shown[..len]);
        let mut expected = families.map(|f| f.queue_flags);
        if len > 4 {
            expected[4] = video;
        }
        assert_eq!(shown.map(|f| f.queue_flags), expected);
        assert_eq!(shown.map(|f| f.queue_count), [16, 2, 8, 1, 1, 1]);
    }
    let mut visible = families;
    advertise(encode, 0x10de, &mut visible);
    let mask = QueueFlags::GRAPHICS | QueueFlags::COMPUTE | transfer;
    let mut app: Vec<_> = visible
        .iter()
        .enumerate()
        .filter(|(_, f)| f.queue_flags.intersects(mask))
        .map(|(i, _)| request(i as u32, &[1.0]))
        .collect();
    assert_eq!(
        select(encode, 0x10de, &families, &app).copy,
        Some(Queue {
            family: 4,
            index: 0
        })
    );
    app.push(request(4, &[1.0]));
    let claimed = select(encode, 0x10de, &families, &app);
    assert!(claimed.copy.is_none() && claimed.worker.is_some());
    let mut only_sparse = [families[4]];
    advertise(encode, 0x10de, &mut only_sparse);
    assert_eq!(only_sparse[0].queue_flags, families[4].queue_flags);
    let mut multiple = families;
    multiple[4].queue_count = 2;
    let mut visible = multiple;
    advertise(encode, 0x10de, &mut visible);
    assert_eq!(visible[4].queue_count, 1);
    assert_eq!(visible[4].queue_flags, multiple[4].queue_flags);
    assert_eq!(
        select(encode, 0x10de, &multiple, &app).copy,
        Some(Queue {
            family: 4,
            index: 1
        })
    );
}

#[test]
fn nvidia_uses_the_first_free_encode_family_and_prefers_shared_transfers() {
    let gfx = request(0, &[1.0]);
    let taken = request(2, &[1.0]);
    let full = request(3, &[1.0; 2]);
    for mode in [CopyMode::Auto, CopyMode::Encode, CopyMode::Transfer] {
        let transfer = mode == CopyMode::Transfer;
        let mut flags = QueueFlags::TRANSFER;
        if !transfer {
            flags |= QueueFlags::VIDEO_ENCODE_KHR;
        }
        let families = [
            family(QueueFlags::GRAPHICS, 1),
            family(QueueFlags::COMPUTE, 2),
            family(flags, 1),
            family(flags, 2),
        ];
        let card = card(0x10de, &families);
        let queues = Reservation::new(&card, wish(mode));
        let mut shown = families;
        queues.show(&mut shown);
        if transfer {
            assert_eq!(shown[3].queue_count, 1);
            assert_eq!(shown[2].queue_flags, flags);
        } else {
            assert_eq!(shown[3].queue_count, 2);
            assert_eq!(shown[2].queue_flags, QueueFlags::VIDEO_ENCODE_KHR);
        }
        let copy = |app: &[Request<'_>]| queues.plan(app).copy.map(|q| q.family);
        assert_eq!(copy(&[gfx]), Some(if transfer { 3 } else { 2 }));
        assert_eq!(copy(&[gfx, taken]), Some(3));
        assert_eq!(copy(&[gfx, full]), Some(2));
        assert_eq!(copy(&[gfx, taken, full]), None);
        let protected = request(3, &[1.0]).flags(Flags::PROTECTED);
        assert_eq!(copy(&[gfx, protected]), Some(2));
        assert_eq!(copy(&[gfx, protected, taken]), None);
    }
}

#[test]
fn a_single_encode_queue_can_only_hide_sparse_binding_if_it_was_already_visible() {
    let encode = QueueFlags::VIDEO_ENCODE_KHR;
    let sparse = QueueFlags::SPARSE_BINDING;
    let all = encode | QueueFlags::TRANSFER | sparse;
    let mut families = [
        family(QueueFlags::GRAPHICS, 1),
        family(QueueFlags::COMPUTE | sparse, 2),
        family(all, 1),
        family(QueueFlags::GRAPHICS | sparse, 1),
    ];
    let visible = |families: &[Family]| {
        let card = card(0x10de, families);
        let mut prefix = families[..3].to_vec();
        Reservation::new(&card, wish(CopyMode::Auto)).show(&mut prefix);
        prefix[2].queue_flags
    };
    assert_eq!(visible(&families), encode);
    families[1].queue_flags = QueueFlags::COMPUTE;
    assert_eq!(visible(&families), all);
}

#[test]
fn nvidia_queue_queries_require_vulkan_12_but_no_separate_compute_family() {
    let mut card = card(
        0x10de,
        &[
            family(QueueFlags::GRAPHICS | QueueFlags::COMPUTE, 2),
            family(QueueFlags::TRANSFER, 2),
            family(QueueFlags::COMPUTE, 2),
        ],
    );
    let transfer = wish(CopyMode::Transfer);
    let mut shown = card.families.clone();
    card.api_version = vk::API_VERSION_1_1;
    Reservation::new(&card, transfer).show(&mut shown);
    assert_eq!(shown[1].queue_count, 2);
    card.api_version = vk::API_VERSION_1_2;
    card.families.truncate(2);
    let queues = Reservation::new(&card, transfer);
    queues.show(&mut shown[..2]);
    assert_eq!(shown[1].queue_count, 1);
    assert!(queues.plan(&[request(0, &[1.0])]).copy.is_none());
}

#[test]
fn transfer_fallback_uses_the_family_where_it_reserved_space() {
    let transfer = wish(CopyMode::Transfer);
    let families = [
        family(QueueFlags::GRAPHICS | QueueFlags::COMPUTE, 2),
        family(QueueFlags::TRANSFER, 1),
        family(QueueFlags::COMPUTE, 2),
        family(QueueFlags::TRANSFER, 2),
    ];
    let mut visible = families;
    advertise(transfer, 0x10de, &mut visible);
    assert_eq!(visible.map(|f| f.queue_count), [2, 1, 2, 1]);
    let app = [request(0, &[1.0]), request(3, &[0.5])];
    let plan = select(transfer, 0x10de, &families, &app);
    assert_eq!(
        plan.copy,
        Some(Queue {
            family: 3,
            index: 1
        })
    );
    let single = select(transfer, 0x10de, &families[..3], &app[..1]);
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
    let plan = select(ENABLED, 0x10de, &families, &requests);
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
    let plan = select(ENABLED, 0x10de, &full, &requests);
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
fn malformed_compute_priorities_stop_worker_selection() {
    let families = [
        family(QueueFlags::GRAPHICS, 1),
        family(QueueFlags::COMPUTE, 2),
        family(QueueFlags::COMPUTE, 2),
    ];
    let gfx = request(0, &[1.0]);
    let missing = Request {
        p_queue_priorities: ptr::null(),
        ..request(1, &[1.0])
    };
    for invalid in [request(1, &[]), missing] {
        let plan = select(ENABLED, 0x10de, &families, &[gfx, invalid]);
        assert_eq!(plan.worker, None);
    }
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
        let plan = select(ENABLED, vendor, &families, &requests);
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
    let select = |wish, vendor, families: &[Family], names: &[vk::ExtensionProperties]| {
        let card = Physical {
            extensions: names.to_vec(),
            ..card(vendor, families)
        };
        Reservation::new(&card, wish).plan(&requests)
    };
    let plan = |wish, vendor, names: &[_]| select(wish, vendor, &families, names);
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
    // In Gamescope, or if the user turned it off.
    let without = Wish {
        dma_buf: false,
        ..ENABLED
    };
    let plan = plan(without, 0x10de, &names);
    assert!(!plan.dma_buf && plan.worker.is_some());
    // Only the optional timing of copies needs whole timestamps. Intel's
    // older GPUs have 36 bits.
    for i in [0, 2] {
        families[i].timestamp_valid_bits = 36;
    }
    let plan = select(ENABLED, 0x8086, &families, &names);
    let worker = Queue {
        family: 2,
        index: 0,
    };
    assert_eq!((plan.worker, plan.dma_buf), (Some(worker), true));
}

#[test]
fn mesa_shows_one_compute_queue_less_beside_a_single_graphics_queue() {
    let graphics = family(QueueFlags::GRAPHICS, 1);
    let compute = family(QueueFlags::COMPUTE, 4);
    let all = [graphics, compute, compute];
    let mut extended =
        all.map(|f| vk::QueueFamilyProperties2::default().queue_family_properties(f));
    let amd = card(0x1002, &all);
    Reservation::new(&amd, ENABLED)
        .show(extended.iter_mut().map(|p| &mut p.queue_family_properties));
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
        advertise(ENABLED, 0x1002, &mut query);
        assert_eq!(query.map(|f| f.queue_count), before);
    }
    // A query for fewer families than the card has.
    let mut query = [graphics, compute];
    Reservation::new(&card(0x1002, &query), ENABLED).show(&mut query[..1]);
    assert_eq!(query.map(|f| f.queue_count), [1, 4]);
    for (vendor, count) in [(0x10de, 4), (0, 4), (0x1002, 3), (0x8086, 3)] {
        let mut query = [graphics, compute];
        advertise(ENABLED, vendor, &mut query);
        assert_eq!(query.map(|f| f.queue_count), [1, count]);
    }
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
