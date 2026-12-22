// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! Clear the same sources as the explicit barrier tests, using implicit
//! transitions. All three passes are compatible with every framebuffer.
use super::{khr, vk, Layout, Result};
use std::slice;

pub(super) struct Passes<'a> {
    d: &'a ash::Device,
    khr: &'a khr::create_renderpass2::Device,
    passes: [vk::RenderPass; 3],
    extent: vk::Extent2D,
    format: vk::Format,
    usage: vk::ImageUsageFlags,
    views: Vec<vk::ImageView>,
    frames: Vec<vk::Framebuffer>,
    imageless: vk::Framebuffer,
    counts: [usize; 3],
    dynamic: usize,
}

impl<'a> Passes<'a> {
    pub(super) unsafe fn new(
        d: &'a ash::Device,
        khr: &'a khr::create_renderpass2::Device,
        swap: &vk::SwapchainCreateInfoKHR<'_>,
    ) -> Result<Self> {
        let format = swap.image_format;
        let color = [vk::AttachmentReference::default()
            .attachment(0)
            .layout(Layout::COLOR_ATTACHMENT_OPTIMAL)];
        let sub = [vk::SubpassDescription::default()
            .pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS)
            .color_attachments(&color)];
        let desc = [vk::AttachmentDescription::default()
            .format(format)
            .samples(vk::SampleCountFlags::TYPE_1)
            .load_op(vk::AttachmentLoadOp::CLEAR)
            .store_op(vk::AttachmentStoreOp::STORE)
            .initial_layout(Layout::UNDEFINED)
            .final_layout(Layout::PRESENT_SRC_KHR)];
        let legacy = vk::RenderPassCreateInfo::default()
            .attachments(&desc)
            .subpasses(&sub);
        let color2 = [vk::AttachmentReference2::default()
            .attachment(0)
            .aspect_mask(vk::ImageAspectFlags::COLOR)
            .layout(Layout::COLOR_ATTACHMENT_OPTIMAL)];
        let sub2 = [vk::SubpassDescription2::default()
            .pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS)
            .color_attachments(&color2)];
        let desc2 = [vk::AttachmentDescription2::default()
            .format(format)
            .samples(vk::SampleCountFlags::TYPE_1)
            .load_op(vk::AttachmentLoadOp::CLEAR)
            .store_op(vk::AttachmentStoreOp::STORE)
            .initial_layout(Layout::UNDEFINED)
            .final_layout(Layout::PRESENT_SRC_KHR)];
        let modern = vk::RenderPassCreateInfo2::default()
            .attachments(&desc2)
            .subpasses(&sub2);
        // SAFETY: the device enabled both command spellings. All descriptors
        // expire here, before any framebuffer is created.
        let passes = unsafe {
            [
                d.create_render_pass(&legacy, None)?,
                d.create_render_pass2(&modern, None)?,
                khr.create_render_pass2(&modern, None)?,
            ]
        };
        Ok(Self {
            d,
            khr,
            passes,
            extent: swap.image_extent,
            format,
            usage: swap.image_usage,
            views: Vec::new(),
            frames: Vec::new(),
            imageless: vk::Framebuffer::null(),
            counts: [0; 3],
            dynamic: 0,
        })
    }

    pub(super) unsafe fn bind(&mut self, images: &[vk::Image]) -> Result<()> {
        let frame = vk::FramebufferCreateInfo::default()
            .render_pass(self.passes[0])
            .width(self.extent.width)
            .height(self.extent.height)
            .layers(1);
        let view = vk::ImageViewCreateInfo::default()
            .format(self.format)
            .view_type(vk::ImageViewType::TYPE_2D)
            .subresource_range(
                vk::ImageSubresourceRange::default()
                    .aspect_mask(vk::ImageAspectFlags::COLOR)
                    .level_count(1)
                    .layer_count(1),
            );
        let formats = [self.format];
        let attachments = [vk::FramebufferAttachmentImageInfo::default()
            .usage(self.usage)
            .width(self.extent.width)
            .height(self.extent.height)
            .layer_count(1)
            .view_formats(&formats)];
        let mut binding =
            vk::FramebufferAttachmentsCreateInfo::default().attachment_image_infos(&attachments);
        let mut dynamic = frame
            .flags(vk::FramebufferCreateFlags::IMAGELESS)
            .push_next(&mut binding);
        dynamic.attachment_count = 1;
        // SAFETY: the images are live and the views match the swapchain.
        unsafe {
            self.imageless = self.d.create_framebuffer(&dynamic, None)?;
            for &image in images {
                let v = self.d.create_image_view(&view.image(image), None)?;
                self.views.push(v);
                self.frames.push(
                    self.d
                        .create_framebuffer(&frame.attachments(slice::from_ref(&v)), None)?,
                );
            }
        }
        Ok(())
    }

    pub(super) unsafe fn paint(
        &mut self,
        command: vk::CommandBuffer,
        image: usize,
        turn: usize,
        color: vk::ClearColorValue,
    ) -> Result<()> {
        let kind = turn % 3;
        let clear = [vk::ClearValue { color }];
        let mut binding = vk::RenderPassAttachmentBeginInfo::default()
            .attachments(slice::from_ref(&self.views[image]));
        let mut begin = vk::RenderPassBeginInfo::default()
            .render_pass(self.passes[kind])
            .render_area(vk::Rect2D::default().extent(self.extent))
            .clear_values(&clear);
        if turn % 2 == 1 {
            begin = begin.framebuffer(self.imageless).push_next(&mut binding);
            self.dynamic += 1;
        } else {
            begin = begin.framebuffer(self.frames[image]);
        }
        let sub = vk::SubpassBeginInfo::default().contents(vk::SubpassContents::INLINE);
        let end = vk::SubpassEndInfo::default();
        // SAFETY: use a fresh primary command buffer and a single clear-only
        // subpass. All attachments remain live until device idle.
        unsafe {
            self.d
                .begin_command_buffer(command, &vk::CommandBufferBeginInfo::default())?;
            match kind {
                0 => {
                    self.d
                        .cmd_begin_render_pass(command, &begin, vk::SubpassContents::INLINE);
                    self.d.cmd_end_render_pass(command);
                }
                1 => {
                    self.d.cmd_begin_render_pass2(command, &begin, &sub);
                    self.d.cmd_end_render_pass2(command, &end);
                }
                _ => {
                    self.khr.cmd_begin_render_pass2(command, &begin, &sub);
                    self.khr.cmd_end_render_pass2(command, &end);
                }
            }
            self.d.end_command_buffer(command)?;
        }
        self.counts[kind] += 1;
        Ok(())
    }

    pub(super) unsafe fn destroy(self) {
        // SAFETY: the command pool has been retired after device idle.
        unsafe {
            self.d.destroy_framebuffer(self.imageless, None);
            for f in self.frames {
                self.d.destroy_framebuffer(f, None);
            }
            for v in self.views {
                self.d.destroy_image_view(v, None);
            }
            for p in self.passes {
                self.d.destroy_render_pass(p, None);
            }
        }
        let [legacy, core, khr] = self.counts;
        println!(
            "framegen-vulkan: render passes legacy={legacy} core={core} khr={khr} imageless={}",
            self.dynamic
        );
    }
}
