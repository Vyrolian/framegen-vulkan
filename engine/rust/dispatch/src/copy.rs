// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Color transfers between identically sized images.
use ash::vk::{self, AccessFlags as Access, ImageLayout as Layout, PipelineStageFlags as Stage};

mod buffer;
pub use buffer::{buffered, converts, Transfer, TransferBuffer};

pub enum Method<'a> {
    Image,
    Blit,
    Buffered(&'a TransferBuffer),
}

impl<'a> Method<'a> {
    /// A graphics queue has no `transfer`. Only there can a blit convert.
    pub fn output(transfer: Option<&'a Transfer>, generated: bool) -> Self {
        match transfer {
            Some(Transfer::Buffer(buffer)) => Self::Buffered(buffer),
            None if generated => Self::Blit,
            Some(Transfer::Image) | None => Self::Image,
        }
    }
}

/// The format and flags of the generator's images for an application's format.
/// The generator views them as `plain`. Blits convert between sRGB and other
/// images, which would round dark tones to 8-bit linear light. An sRGB image
/// on both sides keeps the stored values.
pub fn exchange(application: vk::Format, plain: vk::Format) -> (vk::Format, vk::ImageCreateFlags) {
    match application {
        vk::Format::R8G8B8A8_SRGB | vk::Format::B8G8R8A8_SRGB => (
            vk::Format::R8G8B8A8_SRGB,
            vk::ImageCreateFlags::MUTABLE_FORMAT | vk::ImageCreateFlags::EXTENDED_USAGE,
        ),
        _ => (plain, vk::ImageCreateFlags::empty()),
    }
}

#[derive(Clone, Copy)]
pub enum Destination {
    /// Leave the target in TRANSFER_DST_OPTIMAL for the presenting queue.
    Handoff,
    Present,
    Readback,
    /// Released to the compositor from this queue family. The next write
    /// discards the contents, so it needs no transfer back.
    Foreign(u32),
}

/// The semaphore wait on compute makes SDMA's writes available. These
/// swapchain images are shared concurrently across both queue families.
pub(crate) fn presentation_transition(image: vk::Image) -> vk::ImageMemoryBarrier<'static> {
    barrier(
        image,
        Layout::TRANSFER_DST_OPTIMAL,
        Layout::PRESENT_SRC_KHR,
        Access::empty(),
        Access::empty(),
    )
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
    unsafe {
        transfer(
            device,
            command,
            source,
            target,
            extent,
            destination,
            Method::Image,
        )
    }
}

/// # Safety
/// Follow [record]. Blits may convert formats on graphics with matching
/// SRC and DST capabilities. Buffered transfers require the same extent
/// and format as the buffer was created for, and a single queue for all uses.
pub unsafe fn transfer(
    device: &ash::Device,
    command: vk::CommandBuffer,
    source: vk::Image,
    target: vk::Image,
    extent: vk::Extent2D,
    destination: Destination,
    method: Method<'_>,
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
        Destination::Foreign(_) => (Layout::GENERAL, Access::empty(), Stage::BOTTOM_OF_PIPE),
        Destination::Handoff => (
            Layout::TRANSFER_DST_OPTIMAL,
            Access::empty(),
            Stage::BOTTOM_OF_PIPE,
        ),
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
    let mut after = [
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
    if let Destination::Foreign(family) = destination {
        after[1] = after[1]
            .src_queue_family_index(family)
            .dst_queue_family_index(vk::QUEUE_FAMILY_FOREIGN_EXT);
    }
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
        match method {
            Method::Buffered(buffer) => {
                let copy = vk::BufferImageCopy::default()
                    .image_subresource(subresource)
                    .image_extent(region.extent);
                buffer.record(device, command, source, target, copy);
            }
            Method::Blit => {
                blit(device, command, source, target, extent);
            }
            Method::Image => {
                device.cmd_copy_image(
                    command,
                    source,
                    Layout::TRANSFER_SRC_OPTIMAL,
                    target,
                    Layout::TRANSFER_DST_OPTIMAL,
                    &[region],
                );
            }
        }
        device.cmd_pipeline_barrier(
            command,
            Stage::TRANSFER,
            stage,
            vk::DependencyFlags::empty(),
            &[],
            &[],
            if matches!(destination, Destination::Handoff) {
                &after[..1]
            } else {
                &after
            },
        );
    }
}

unsafe fn blit(
    device: &ash::Device,
    command: vk::CommandBuffer,
    source: vk::Image,
    target: vk::Image,
    extent: vk::Extent2D,
) {
    let subresource = vk::ImageSubresourceLayers::default()
        .aspect_mask(vk::ImageAspectFlags::COLOR)
        .layer_count(1);
    // SAFETY: both callers prepare these layouts and check blit support.
    unsafe {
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
    }
}

/// # Safety
/// Record on graphics with one or two distinct, writable history images.
/// All images support a full-extent blit and the source starts in GENERAL.
pub unsafe fn source(
    device: &ash::Device,
    command: vk::CommandBuffer,
    source: vk::Image,
    targets: &[vk::Image],
    extent: vk::Extent2D,
) {
    // Seed both history images on the first input without transitioning
    // the same source back and forth between the two reads.
    let mut before = [vk::ImageMemoryBarrier::default(); 3];
    let mut after = before;
    before[0] = barrier(
        source,
        Layout::GENERAL,
        Layout::TRANSFER_SRC_OPTIMAL,
        Access::empty(),
        Access::TRANSFER_READ,
    );
    after[0] = barrier(
        source,
        Layout::TRANSFER_SRC_OPTIMAL,
        Layout::GENERAL,
        Access::TRANSFER_READ,
        Access::MEMORY_READ,
    );
    for (i, &target) in targets.iter().enumerate() {
        before[i + 1] = barrier(
            target,
            Layout::UNDEFINED,
            Layout::TRANSFER_DST_OPTIMAL,
            Access::empty(),
            Access::TRANSFER_WRITE,
        );
        after[i + 1] = barrier(
            target,
            Layout::TRANSFER_DST_OPTIMAL,
            Layout::GENERAL,
            Access::TRANSFER_WRITE,
            Access::empty(),
        );
    }
    // SAFETY: the caller has ordered application writes and previous history reads.
    unsafe {
        device.cmd_pipeline_barrier(
            command,
            // Part of the submit wait's scope, unlike the top of the pipe.
            Stage::TRANSFER,
            Stage::TRANSFER,
            vk::DependencyFlags::empty(),
            &[],
            &[],
            &before[..=targets.len()],
        );
        for &target in targets {
            blit(device, command, source, target, extent);
        }
        device.cmd_pipeline_barrier(
            command,
            Stage::TRANSFER,
            Stage::BOTTOM_OF_PIPE,
            vk::DependencyFlags::empty(),
            &[],
            &[],
            &after[..=targets.len()],
        );
    }
}
