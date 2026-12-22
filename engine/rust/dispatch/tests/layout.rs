// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
use ash::vk::{self, Handle, ImageLayout as Layout, Result as Status};
use fgvk_dispatch::layout::Layouts;
use std::{slice, sync::Arc};

const PRESENT: Layout = Layout::PRESENT_SRC_KHR;
const GENERAL: Layout = Layout::GENERAL;
const DST: Layout = Layout::TRANSFER_DST_OPTIMAL;

fn image(id: u64) -> vk::Image {
    vk::Image::from_raw(id)
}

fn barrier(id: u64) -> vk::ImageMemoryBarrier<'static> {
    vk::ImageMemoryBarrier::default()
        .image(image(id))
        .old_layout(PRESENT)
        .new_layout(DST)
        .src_access_mask(vk::AccessFlags::COLOR_ATTACHMENT_WRITE)
        .src_queue_family_index(3)
        .dst_queue_family_index(4)
}

#[test]
fn registration_is_atomic_and_private_to_a_device() {
    let device = Arc::new(Layouts::default());
    let other = Arc::new(Layouts::default());
    let input = [barrier(1), barrier(2)];
    let untouched = |d: &Layouts| {
        d.barriers(&input, |a| assert_eq!(a.as_ptr(), input.as_ptr()))
            .unwrap();
    };
    untouched(&device);
    let active = device.track(&[image(2)]).unwrap();
    for bad in [[1, 1], [1, 2], [1, 0]] {
        assert!(device.track(&bad.map(image)).is_err());
    }
    untouched(&other);
    device
        .barriers(&input, |a| {
            // Mutation in the callback must not deadlock or change the snapshot.
            drop(active);
            assert_eq!(a[0].old_layout, PRESENT);
            assert_eq!(a[1].old_layout, GENERAL);
            untouched(&device);
        })
        .unwrap();
    assert_eq!(input[1].old_layout, PRESENT);
    let _new = device.track(&[image(2)]).unwrap();
}

#[test]
fn only_matching_images_and_layout_fields_change_for_inline_and_spilled_lists() {
    let device = Arc::new(Layouts::default());
    let _active = device.track(&[image(1)]).unwrap();
    for n in [0, 1, 7, 8, 9, 64, 257] {
        let mut input = vec![barrier(1); n];
        for (i, b) in input.iter_mut().enumerate() {
            if i % 2 == 1 {
                b.image = image(3);
            }
            if i % 3 == 0 {
                b.new_layout = PRESENT;
            }
            if i % 5 == 0 {
                b.old_layout = DST;
            }
        }
        device
            .barriers(&input, |out| {
                assert_eq!(out.len(), n);
                for (a, b) in input.iter().zip(out) {
                    let convert = |l| {
                        if l == PRESENT && a.image == image(1) {
                            GENERAL
                        } else {
                            l
                        }
                    };
                    assert_eq!(b.old_layout, convert(a.old_layout));
                    assert_eq!(b.new_layout, convert(a.new_layout));
                    assert_eq!(b.image, a.image);
                    assert_eq!(b.src_access_mask, a.src_access_mask);
                    assert_eq!(b.src_queue_family_index, 3);
                    assert_eq!(b.dst_queue_family_index, 4);
                }
            })
            .unwrap();
    }
    let plain = [barrier(1).old_layout(GENERAL), barrier(2)];
    device
        .barriers(&plain, |a| assert_eq!(a.as_ptr(), plain.as_ptr()))
        .unwrap();
}

#[test]
fn multi_event_wait_keeps_each_image_array_and_chain_live_through_one_call() {
    let device = Arc::new(Layouts::default());
    let _active = device.track(&[image(1)]).unwrap();
    let private = vk::ImageMemoryBarrier2::default()
        .image(image(1))
        .old_layout(PRESENT)
        .new_layout(PRESENT)
        .src_stage_mask(vk::PipelineStageFlags2::TRANSFER);
    let native = private.image(image(2));
    let mixed = [native, private];
    let plain = [native];
    let memory = [vk::MemoryBarrier2::default()];
    let mut info = vk::DependencyInfo::default()
        .image_memory_barriers(&mixed)
        .memory_barriers(&memory);
    let sentinel = vk::BaseInStructure::default();
    info.p_next = std::ptr::from_ref(&sentinel).cast();
    let unchanged = info.image_memory_barriers(&plain);
    let mut waits = [info; 17];
    waits[0] = unchanged;
    waits[2] = vk::DependencyInfo::default();
    for input in [&waits[..], &waits[..1], &waits[1..2]] {
        // SAFETY: the test owns all input arrays through this call.
        let count = unsafe {
            device.dependencies(input, |group| {
                assert_eq!(group.len(), input.len());
                for (a, b) in input.iter().zip(group) {
                    assert_eq!(b.p_next, a.p_next);
                    assert_eq!(b.p_memory_barriers, a.p_memory_barriers);
                    if a.image_memory_barrier_count != 2 {
                        assert_eq!(b.p_image_memory_barriers, a.p_image_memory_barriers);
                        continue;
                    }
                    let out = slice::from_raw_parts(b.p_image_memory_barriers, 2);
                    assert_eq!(out[0].old_layout, PRESENT);
                    assert_eq!(out[1].old_layout, GENERAL);
                    assert_eq!(out[1].new_layout, GENERAL);
                    assert_eq!(out[1].src_stage_mask, vk::PipelineStageFlags2::TRANSFER);
                }
                if input.as_ptr() == waits.as_ptr() && input.len() == 1 {
                    assert_eq!(input.as_ptr(), group.as_ptr());
                }
                group.len()
            })
        };
        assert_eq!(count, Ok(input.len()));
    }
    assert_eq!(mixed[1].new_layout, PRESENT);
}

#[test]
fn host_transition_preserves_lower_status_and_does_not_change_native_images() {
    let device = Arc::new(Layouts::default());
    let _active = device.track(&[image(1)]).unwrap();
    let input = [1, 2].map(|h| {
        vk::HostImageLayoutTransitionInfoEXT::default()
            .image(image(h))
            .old_layout(PRESENT)
            .new_layout(GENERAL)
    });
    let result = device.transitions(&input, |out| {
        assert_eq!(out[0].old_layout, GENERAL);
        assert_eq!(out[1].old_layout, PRESENT);
        Status::ERROR_DEVICE_LOST
    });
    assert_eq!(result, Status::ERROR_DEVICE_LOST);
}

#[test]
fn first_recording_failure_is_consumed_even_when_lower_end_fails() {
    let layouts = Layouts::default();
    let a = vk::CommandBuffer::from_raw(1);
    let b = vk::CommandBuffer::from_raw(2);
    layouts.fail(a, Status::ERROR_OUT_OF_DEVICE_MEMORY);
    layouts.fail(a, Status::ERROR_UNKNOWN);
    layouts.fail(b, Status::ERROR_UNKNOWN);
    assert_eq!(
        layouts.finish(b, Status::ERROR_DEVICE_LOST),
        Status::ERROR_DEVICE_LOST
    );
    assert_eq!(layouts.finish(b, Status::SUCCESS), Status::SUCCESS);
    assert_eq!(
        layouts.finish(a, Status::SUCCESS),
        Status::ERROR_OUT_OF_DEVICE_MEMORY
    );
    assert_eq!(layouts.finish(a, Status::SUCCESS), Status::SUCCESS);
}
