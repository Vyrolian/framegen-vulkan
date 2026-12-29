// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Observe the actual Vulkan calls, since the same pixels can come from a
//! blit, an image copy or a pair of buffered transfers.
use super::*;
use crate::copy::{transfer, Destination, Method};
use ash::vk::Handle;
use std::{cell::RefCell, ffi::c_void, ptr};

#[derive(Debug, PartialEq)]
enum Event {
    Images(Stage, Stage, Layout, Layout, Layout, Layout),
    Buffer(u64, Access, Access),
    Read(u64, u64),
    Write(u64, u64),
    Blit(u64, u64),
    Invalid,
}

thread_local! {
    static EVENTS: RefCell<Vec<Event>> = const { RefCell::new(Vec::new()) };
}

fn push(event: Event) {
    EVENTS.with_borrow_mut(|events| events.push(event))
}

unsafe extern "system" fn barrier(
    _: vk::CommandBuffer,
    src: Stage,
    dst: Stage,
    _: vk::DependencyFlags,
    _: u32,
    _: *const vk::MemoryBarrier<'_>,
    buffers: u32,
    buffer: *const vk::BufferMemoryBarrier<'_>,
    images: u32,
    image: *const vk::ImageMemoryBarrier<'_>,
) {
    // SAFETY: the recorder supplies the indicated arrays for this call.
    unsafe {
        match (buffers, images) {
            (1, 0) if src == Stage::TRANSFER && dst == Stage::TRANSFER => {
                let b = &*buffer;
                if b.offset != 0
                    || b.size != vk::WHOLE_SIZE
                    || b.src_queue_family_index != vk::QUEUE_FAMILY_IGNORED
                    || b.dst_queue_family_index != vk::QUEUE_FAMILY_IGNORED
                {
                    return push(Event::Invalid);
                }
                push(Event::Buffer(
                    b.buffer.as_raw(),
                    b.src_access_mask,
                    b.dst_access_mask,
                ));
            }
            (0, 2 | 3) => {
                let (a, b) = (&*image, &*image.add(1));
                if images == 3 {
                    let c = &*image.add(2);
                    if b.image == c.image
                        || (b.old_layout, b.new_layout) != (c.old_layout, c.new_layout)
                    {
                        return push(Event::Invalid);
                    }
                }
                if b.new_layout == Layout::GENERAL && a.dst_access_mask != Access::MEMORY_READ {
                    return push(Event::Invalid);
                }
                push(Event::Images(
                    src,
                    dst,
                    a.old_layout,
                    a.new_layout,
                    b.old_layout,
                    b.new_layout,
                ));
            }
            _ => push(Event::Invalid),
        }
    }
}

fn full(region: &vk::BufferImageCopy) -> bool {
    region.buffer_offset == 0
        && region.buffer_row_length == 0
        && region.buffer_image_height == 0
        && region.image_subresource.aspect_mask == vk::ImageAspectFlags::COLOR
        && region.image_subresource.layer_count == 1
        && region.image_extent
            == vk::Extent3D {
                width: 2560,
                height: 1440,
                depth: 1,
            }
}

unsafe extern "system" fn read(
    _: vk::CommandBuffer,
    image: vk::Image,
    layout: Layout,
    buffer: vk::Buffer,
    count: u32,
    region: *const vk::BufferImageCopy,
) {
    // SAFETY: a single region is valid for the duration of the call.
    if count == 1 && layout == Layout::TRANSFER_SRC_OPTIMAL && full(unsafe { &*region }) {
        push(Event::Read(image.as_raw(), buffer.as_raw()));
    } else {
        push(Event::Invalid);
    }
}
unsafe extern "system" fn write(
    _: vk::CommandBuffer,
    buffer: vk::Buffer,
    image: vk::Image,
    layout: Layout,
    count: u32,
    region: *const vk::BufferImageCopy,
) {
    // SAFETY: a single region is valid for the duration of the call.
    if count == 1 && layout == Layout::TRANSFER_DST_OPTIMAL && full(unsafe { &*region }) {
        push(Event::Write(buffer.as_raw(), image.as_raw()));
    } else {
        push(Event::Invalid);
    }
}

unsafe extern "system" fn blit(
    _: vk::CommandBuffer,
    src: vk::Image,
    from: Layout,
    dst: vk::Image,
    to: Layout,
    count: u32,
    regions: *const vk::ImageBlit,
    filter: vk::Filter,
) {
    let offsets = [
        vk::Offset3D::default(),
        vk::Offset3D {
            x: 2560,
            y: 1440,
            z: 1,
        },
    ];
    if count != 1 {
        return push(Event::Invalid);
    }
    // SAFETY: the recorder supplied one live region.
    let region = unsafe { &*regions };
    if filter == vk::Filter::NEAREST
        && from == Layout::TRANSFER_SRC_OPTIMAL
        && to == Layout::TRANSFER_DST_OPTIMAL
        && region.src_offsets == offsets
        && region.dst_offsets == offsets
    {
        push(Event::Blit(src.as_raw(), dst.as_raw()));
    } else {
        push(Event::Invalid);
    }
}

fn dispatch() -> ash::Device {
    // SAFETY: dispatch is limited to synchronous stubs, all handles are opaque.
    unsafe {
        ash::Device::load_with(
            |name| match name.to_bytes() {
                b"vkCmdBlitImage" => blit as vk::PFN_vkCmdBlitImage as *const c_void,
                b"vkCmdPipelineBarrier" => barrier as vk::PFN_vkCmdPipelineBarrier as *const c_void,
                b"vkCmdCopyImageToBuffer" => {
                    read as vk::PFN_vkCmdCopyImageToBuffer as *const c_void
                }
                b"vkCmdCopyBufferToImage" => {
                    write as vk::PFN_vkCmdCopyBufferToImage as *const c_void
                }
                _ => ptr::null(),
            },
            vk::Device::null(),
        )
    }
}

#[test]
fn source_blits_same_extent_for_initial_history_and_steady_state() {
    let device = dispatch();
    let targets = [vk::Image::from_raw(2), vk::Image::from_raw(3)];
    for count in [2, 1] {
        // SAFETY: all calls go to synchronous stubs.
        unsafe {
            crate::copy::source(
                &device,
                vk::CommandBuffer::from_raw(7),
                vk::Image::from_raw(1),
                &targets[..count],
                vk::Extent2D {
                    width: 2560,
                    height: 1440,
                },
            );
        }
        let mut expected = vec![
            Event::Images(
                Stage::TRANSFER,
                Stage::TRANSFER,
                Layout::GENERAL,
                Layout::TRANSFER_SRC_OPTIMAL,
                Layout::UNDEFINED,
                Layout::TRANSFER_DST_OPTIMAL,
            ),
            Event::Blit(1, 2),
        ];
        if count == 2 {
            expected.push(Event::Blit(1, 3));
        }
        expected.push(Event::Images(
            Stage::TRANSFER,
            Stage::BOTTOM_OF_PIPE,
            Layout::TRANSFER_SRC_OPTIMAL,
            Layout::GENERAL,
            Layout::TRANSFER_DST_OPTIMAL,
            Layout::GENERAL,
        ));
        assert_eq!(EVENTS.take(), expected);
    }
}

#[test]
fn generated_and_real_follow_the_same_buffer_barriers_and_transfers() {
    let device = dispatch();
    let buffer = Transfer::Buffer(TransferBuffer {
        buffer: vk::Buffer::from_raw(19),
        size: 14_745_600,
    });
    for (generated, src, dst) in [(true, 1, 3), (true, 2, 4), (false, 5, 6)] {
        // SAFETY: the matching fake images cover the buffer's extent.
        unsafe {
            transfer(
                &device,
                vk::CommandBuffer::from_raw(7),
                vk::Image::from_raw(src),
                vk::Image::from_raw(dst),
                vk::Extent2D {
                    width: 2560,
                    height: 1440,
                },
                Destination::Present,
                Method::output(Some(&buffer), generated),
            );
        }
        assert_eq!(
            EVENTS.take(),
            [
                Event::Images(
                    Stage::TRANSFER,
                    Stage::TRANSFER,
                    Layout::GENERAL,
                    Layout::TRANSFER_SRC_OPTIMAL,
                    Layout::UNDEFINED,
                    Layout::TRANSFER_DST_OPTIMAL
                ),
                Event::Buffer(19, Access::TRANSFER_READ, Access::TRANSFER_WRITE),
                Event::Read(src, 19),
                Event::Buffer(19, Access::TRANSFER_WRITE, Access::TRANSFER_READ),
                Event::Write(19, dst),
                Event::Images(
                    Stage::TRANSFER,
                    Stage::BOTTOM_OF_PIPE,
                    Layout::TRANSFER_SRC_OPTIMAL,
                    Layout::GENERAL,
                    Layout::TRANSFER_DST_OPTIMAL,
                    Layout::PRESENT_SRC_KHR
                ),
            ]
        );
    }
    // A compute queue cannot blit.
    for generated in [true, false] {
        let method = Method::output(Some(&Transfer::Image), generated);
        assert!(matches!(method, Method::Image));
    }
    assert!(matches!(Method::output(None, true), Method::Blit));
    assert!(matches!(Method::output(None, false), Method::Image));
}
