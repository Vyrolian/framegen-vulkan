// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Color transfers between identically sized images.
use ash::vk::{self, AccessFlags as Access, ImageLayout as Layout, PipelineStageFlags as Stage};

#[derive(Clone, Copy)]
pub enum Destination {
    Present,
    Readback,
    Exchange,
}

fn barrier(
    image: vk::Image,
    from: Layout,
    to: Layout,
    source: Access,
    destination: Access,
) -> vk::ImageMemoryBarrier<'static> {
    vk::ImageMemoryBarrier::default()
        .image(image)
        .subresource_range(
            vk::ImageSubresourceRange::default()
                .aspect_mask(vk::ImageAspectFlags::COLOR)
                .level_count(1)
                .layer_count(1),
        )
        .old_layout(from)
        .new_layout(to)
        .src_access_mask(source)
        .dst_access_mask(destination)
        .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
        .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
}

/// # Safety
/// Record outside a render pass on a transfer-capable queue. Both images
/// must be accessible without a queue ownership transfer, disjoint, of
/// matching color format and extent, with the necessary usage flags.
/// Submit after the source writer and target acquisition. The source starts
/// in GENERAL. Present requires an actual acquired swapchain image.
pub unsafe fn record(
    device: &ash::Device,
    command: vk::CommandBuffer,
    source: vk::Image,
    target: vk::Image,
    extent: vk::Extent2D,
    destination: Destination,
) {
    // SAFETY: the caller supplies matching images.
    unsafe { transfer(device, command, source, target, extent, destination, false) }
}

/// The same contract as record, with differing formats allowed for blits
/// on a graphics family supporting the corresponding SRC and DST features.
pub(crate) unsafe fn transfer(
    device: &ash::Device,
    command: vk::CommandBuffer,
    source: vk::Image,
    target: vk::Image,
    extent: vk::Extent2D,
    destination: Destination,
    blit: bool,
) {
    let subresource = vk::ImageSubresourceLayers::default()
        .aspect_mask(vk::ImageAspectFlags::COLOR)
        .layer_count(1);
    let region = vk::ImageCopy::default()
        .src_subresource(subresource)
        .dst_subresource(subresource)
        .extent(vk::Extent3D {
            width: extent.width,
            height: extent.height,
            depth: 1,
        });
    let before = [
        barrier(
            source,
            Layout::GENERAL,
            Layout::TRANSFER_SRC_OPTIMAL,
            Access::empty(),
            Access::TRANSFER_READ,
        ),
        barrier(
            target,
            Layout::UNDEFINED,
            Layout::TRANSFER_DST_OPTIMAL,
            Access::empty(),
            Access::TRANSFER_WRITE,
        ),
    ];
    let (layout, access, stage) = match destination {
        Destination::Exchange => (Layout::GENERAL, Access::empty(), Stage::TRANSFER),
        Destination::Present => (
            Layout::PRESENT_SRC_KHR,
            Access::empty(),
            Stage::BOTTOM_OF_PIPE,
        ),
        Destination::Readback => (
            Layout::TRANSFER_SRC_OPTIMAL,
            Access::TRANSFER_READ,
            Stage::TRANSFER,
        ),
    };
    let after = [
        barrier(
            source,
            Layout::TRANSFER_SRC_OPTIMAL,
            Layout::GENERAL,
            Access::TRANSFER_READ,
            Access::empty(),
        ),
        barrier(
            target,
            Layout::TRANSFER_DST_OPTIMAL,
            layout,
            Access::TRANSFER_WRITE,
            access,
        ),
    ];
    // SAFETY: the caller owns the recording command and both images. The
    // submit waits cover the first transition, including on compute queues.
    unsafe {
        device.cmd_pipeline_barrier(
            command,
            Stage::TRANSFER,
            Stage::TRANSFER,
            vk::DependencyFlags::empty(),
            &[],
            &[],
            &before,
        );
        if blit {
            let offsets = [
                vk::Offset3D::default(),
                vk::Offset3D {
                    x: extent.width as i32,
                    y: extent.height as i32,
                    z: 1,
                },
            ];
            let blit = vk::ImageBlit::default()
                .src_subresource(subresource)
                .src_offsets(offsets)
                .dst_subresource(subresource)
                .dst_offsets(offsets);
            device.cmd_blit_image(
                command,
                source,
                Layout::TRANSFER_SRC_OPTIMAL,
                target,
                Layout::TRANSFER_DST_OPTIMAL,
                &[blit],
                vk::Filter::NEAREST,
            );
        } else {
            device.cmd_copy_image(
                command,
                source,
                Layout::TRANSFER_SRC_OPTIMAL,
                target,
                Layout::TRANSFER_DST_OPTIMAL,
                &[region],
            );
        }
        device.cmd_pipeline_barrier(
            command,
            Stage::TRANSFER,
            stage,
            vk::DependencyFlags::empty(),
            &[],
            &[],
            &after,
        );
    }
}
