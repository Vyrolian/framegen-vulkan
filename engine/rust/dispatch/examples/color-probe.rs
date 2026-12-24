// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! Sends every value of every swapchain format through the generator's image
//! and out again, by a blit on the graphics queue and as the plain copy on a
//! compute queue after the generator's conversion, and compares the bytes. `plain` leaves sRGB images to the converting blits.
use ash::vk::{
    self, AccessFlags as Access, Format, ImageLayout as Layout, ImageUsageFlags as Usage,
    PipelineStageFlags as Stage,
};
use fgvk_dispatch::{
    copy::{self, Destination, Method, TransferBuffer},
    handles::{memory_type, Handles},
};

const EXTENT: vk::Extent2D = vk::Extent2D {
    width: 1024,
    height: 256,
};
const PIXELS: u32 = EXTENT.width * EXTENT.height;

struct Gpu {
    device: ash::Device,
    memory: vk::PhysicalDeviceMemoryProperties,
    families: [u32; 2],
    queues: [vk::Queue; 2],
}

fn pattern(format: Format) -> Vec<u8> {
    (0..PIXELS)
        .flat_map(|i| {
            let (x, y) = (i % EXTENT.width, i / EXTENT.width);
            match format {
                Format::R16G16B16A16_SFLOAT => {
                    // All finite, positive half floats, more than one of white.
                    let half = |v: u32| ((v % 0x7c00) as u16).to_ne_bytes();
                    [
                        half(i),
                        half(i * 7 + 1),
                        half(i * 13 + 5),
                        0x3c00u16.to_ne_bytes(),
                    ]
                    .concat()
                }
                Format::A2R10G10B10_UNORM_PACK32 | Format::A2B10G10R10_UNORM_PACK32 => {
                    (x | (1023 - x) << 10 | ((x * 7 + y) & 1023) << 20 | 3 << 30)
                        .to_ne_bytes()
                        .to_vec()
                }
                _ => vec![x as u8, y as u8, (x ^ y) as u8, 255],
            }
        })
        .collect()
}

impl Gpu {
    unsafe fn image(
        &self,
        h: &mut Handles,
        (format, flags): (Format, vk::ImageCreateFlags),
        usage: Usage,
    ) -> vk::Image {
        let info = vk::ImageCreateInfo::default()
            .flags(flags)
            .image_type(vk::ImageType::TYPE_2D)
            .format(format)
            .extent(EXTENT.into())
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .usage(usage)
            .sharing_mode(vk::SharingMode::CONCURRENT)
            .queue_family_indices(&self.families);
        // SAFETY: this thread owns the device and every object, and waits for all work.
        unsafe { h.image(&self.device, &self.memory, &info) }.unwrap()
    }

    unsafe fn host(&self, h: &mut Handles, size: usize) -> (vk::Buffer, *mut u8) {
        let info = vk::BufferCreateInfo::default()
            .size(size as u64)
            .usage(vk::BufferUsageFlags::TRANSFER_SRC | vk::BufferUsageFlags::TRANSFER_DST)
            .sharing_mode(vk::SharingMode::CONCURRENT)
            .queue_family_indices(&self.families);
        // SAFETY: this thread owns the device and every object, and waits for all work.
        unsafe {
            let buffer = h.buffer(&self.device, &info).unwrap();
            let needs = self.device.get_buffer_memory_requirements(buffer);
            let flags =
                vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT;
            let info = vk::MemoryAllocateInfo::default()
                .allocation_size(needs.size)
                .memory_type_index(
                    memory_type(&self.memory, needs.memory_type_bits, flags).unwrap(),
                );
            let memory = h.memory(&self.device, &info).unwrap();
            self.device.bind_buffer_memory(buffer, memory, 0).unwrap();
            let map = self
                .device
                .map_memory(memory, 0, vk::WHOLE_SIZE, vk::MemoryMapFlags::empty())
                .unwrap();
            (buffer, map.cast())
        }
    }

    unsafe fn run(&self, h: &mut Handles, lane: usize, record: impl FnOnce(vk::CommandBuffer)) {
        let d = &self.device;
        // SAFETY: this thread owns the device and every object, and waits for all work.
        unsafe {
            let info = vk::CommandPoolCreateInfo::default().queue_family_index(self.families[lane]);
            let info = vk::CommandBufferAllocateInfo::default()
                .command_pool(h.commands(d, &info).unwrap())
                .command_buffer_count(1);
            let commands = d.allocate_command_buffers(&info).unwrap();
            d.begin_command_buffer(commands[0], &vk::CommandBufferBeginInfo::default())
                .unwrap();
            record(commands[0]);
            d.end_command_buffer(commands[0]).unwrap();
            let submit = vk::SubmitInfo::default().command_buffers(&commands);
            d.queue_submit(self.queues[lane], &[submit], vk::Fence::null())
                .unwrap();
            d.device_wait_idle().unwrap();
        }
    }

    fn turn(&self, c: vk::CommandBuffer, image: vk::Image, from: Layout, to: Layout) {
        let barrier = vk::ImageMemoryBarrier::default()
            .image(image)
            .old_layout(from)
            .new_layout(to)
            .dst_access_mask(Access::MEMORY_WRITE)
            .src_access_mask(Access::MEMORY_WRITE)
            .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .subresource_range(vk::ImageSubresourceRange {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                level_count: 1,
                layer_count: 1,
                ..Default::default()
            });
        let all = Stage::ALL_COMMANDS;
        let none = vk::DependencyFlags::empty();
        // SAFETY: a live image and a recording command buffer.
        unsafe {
            self.device
                .cmd_pipeline_barrier(c, all, all, none, &[], &[], &[barrier])
        };
    }

    /// Wrong bytes and the largest error of one, for each queue.
    unsafe fn round(&self, format: Format, plain: bool) -> [(usize, u8); 2] {
        let d = &self.device;
        let mut h = Handles::default();
        let input = pattern(format);
        let region = [vk::BufferImageCopy::default()
            .image_subresource(vk::ImageSubresourceLayers {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                layer_count: 1,
                ..Default::default()
            })
            .image_extent(EXTENT.into())];
        let empty = vk::ImageCreateFlags::empty();
        let own = match format {
            Format::A2R10G10B10_UNORM_PACK32
            | Format::A2B10G10R10_UNORM_PACK32
            | Format::R16G16B16A16_SFLOAT => Format::R16G16B16A16_SFLOAT,
            _ => Format::R8G8B8A8_UNORM,
        };
        let between = if plain {
            (own, empty)
        } else {
            copy::exchange(format, own)
        };
        let both = Usage::TRANSFER_SRC | Usage::TRANSFER_DST;
        // SAFETY: this thread owns the device and every object, and waits for all work.
        unsafe {
            let game = self.image(&mut h, (format, empty), both);
            let middle = self.image(&mut h, between, both | Usage::SAMPLED | Usage::STORAGE);
            let (upload, map) = self.host(&mut h, input.len());
            map.copy_from(input.as_ptr(), input.len());
            self.run(&mut h, 0, |c| {
                let ready = Layout::TRANSFER_DST_OPTIMAL;
                self.turn(c, game, Layout::UNDEFINED, ready);
                d.cmd_copy_buffer_to_image(c, upload, game, ready, &region);
                self.turn(c, game, ready, Layout::GENERAL);
                copy::source(d, c, game, &[middle], EXTENT);
            });
            let transfer = TransferBuffer::create(&mut h, d, &self.memory, format, EXTENT).unwrap();
            let finished = if copy::converts(format) {
                let image = self.image(&mut h, (format, empty), both);
                self.run(&mut h, 0, |c| copy::source(d, c, middle, &[image], EXTENT));
                image
            } else {
                middle
            };
            let result = [0, 1].map(|lane| {
                let screen = self.image(&mut h, (format, empty), both);
                let (back, seen) = self.host(&mut h, input.len());
                let (from, method) = match lane {
                    0 => (middle, Method::Blit),
                    _ => (finished, Method::Buffered(&transfer)),
                };
                self.run(&mut h, lane, |c| {
                    let to = Destination::Readback;
                    copy::transfer(d, c, from, screen, EXTENT, to, method);
                    let ready = Layout::TRANSFER_SRC_OPTIMAL;
                    d.cmd_copy_image_to_buffer(c, screen, ready, back, &region);
                });
                let seen = std::slice::from_raw_parts(seen, input.len());
                let errors = seen.iter().zip(&input).map(|(a, b)| a.abs_diff(*b));
                errors.fold((0, 0), |(n, most), e| {
                    (n + usize::from(e != 0), most.max(e))
                })
            });
            h.free(d);
            result
        }
    }
}

fn main() {
    let plain = std::env::args().nth(1).as_deref() == Some("plain");
    let entry = ash::Entry::linked();
    let mut wrong = 0;
    // SAFETY: a single-threaded diagnostic that waits for each submission.
    unsafe {
        let app = vk::ApplicationInfo::default().api_version(vk::API_VERSION_1_2);
        let info = vk::InstanceCreateInfo::default().application_info(&app);
        let instance = entry.create_instance(&info, None).unwrap();
        let physical = instance.enumerate_physical_devices().unwrap()[0];
        let name = instance.get_physical_device_properties(physical);
        println!("{:?}", name.device_name_as_c_str().unwrap());
        let kinds = instance.get_physical_device_queue_family_properties(physical);
        let find = |graphics| {
            kinds.iter().position(|f| {
                f.queue_flags.contains(vk::QueueFlags::COMPUTE)
                    && f.queue_flags.contains(vk::QueueFlags::GRAPHICS) == graphics
            })
        };
        let families = [find(true).unwrap() as u32, find(false).unwrap() as u32];
        let queues = families.map(|family| {
            vk::DeviceQueueCreateInfo::default()
                .queue_family_index(family)
                .queue_priorities(&[1.0])
        });
        let info = vk::DeviceCreateInfo::default().queue_create_infos(&queues);
        let device = instance.create_device(physical, &info, None).unwrap();
        let gpu = Gpu {
            memory: instance.get_physical_device_memory_properties(physical),
            queues: families.map(|family| device.get_device_queue(family, 0)),
            families,
            device,
        };
        for format in [
            Format::R8G8B8A8_UNORM,
            Format::B8G8R8A8_UNORM,
            Format::R8G8B8A8_SRGB,
            Format::B8G8R8A8_SRGB,
            Format::A2R10G10B10_UNORM_PACK32,
            Format::A2B10G10R10_UNORM_PACK32,
            Format::R16G16B16A16_SFLOAT,
        ] {
            let result = gpu.round(format, plain);
            println!(
                "{format:?}: graphics {:?} compute {:?}",
                result[0], result[1]
            );
            wrong += result[0].0 + result[1].0;
        }
        gpu.device.destroy_device(None);
        instance.destroy_instance(None);
    }
    println!("wrong bytes {wrong}");
    std::process::exit(i32::from(wrong != 0));
}
