// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! Serial offscreen exchange with the separately built attached adapter.
use ash::vk::{
    self, AccessFlags as Access, ImageLayout as Layout, ImageUsageFlags as Usage,
    MemoryPropertyFlags as Memory, PipelineStageFlags as Stage, Result as Status,
};
use fgvk_dispatch::backend::{Attach, Provider};
use fgvk_policy::Plan;
use std::{
    ffi::{c_char, CStr},
    mem,
    path::Path,
    slice,
    sync::{
        atomic::{AtomicUsize, Ordering},
        OnceLock,
    },
};

const EXTENT: vk::Extent3D = vk::Extent3D {
    width: 320,
    height: 192,
    depth: 1,
};
const BYTES: usize = (EXTENT.width * EXTENT.height * 4) as usize;
const CAPACITY: usize = 4;
const SETS: usize = 3;

static DEVICE_PROC: OnceLock<vk::PFN_vkGetDeviceProcAddr> = OnceLock::new();
static INJECTED: AtomicUsize = AtomicUsize::new(0);

unsafe extern "system" fn reject_pool(
    _: vk::Device,
    _: *const vk::CommandPoolCreateInfo<'_>,
    _: *const vk::AllocationCallbacks<'_>,
    _: *mut vk::CommandPool,
) -> Status {
    INJECTED.fetch_add(1, Ordering::Relaxed);
    Status::ERROR_OUT_OF_DEVICE_MEMORY
}

unsafe extern "system" fn inject_pool_failure(
    device: vk::Device,
    name: *const c_char,
) -> vk::PFN_vkVoidFunction {
    // SAFETY: the adapter supplies a Vulkan command name and restores the
    // corresponding signature. All other queries use the original resolver.
    unsafe {
        if CStr::from_ptr(name) == c"vkCreateCommandPool" {
            Some(mem::transmute::<
                vk::PFN_vkCreateCommandPool,
                unsafe extern "system" fn(),
            >(reject_pool))
        } else {
            (DEVICE_PROC.get()?)(device, name)
        }
    }
}

struct Exchange<'a> {
    device: &'a ash::Device,
    queue: vk::Queue,
    pool: vk::CommandPool,
    command: vk::CommandBuffer,
    timeline: vk::Semaphore,
    buffer: vk::Buffer,
    mapped: *const u8,
}

fn allocate(
    device: &ash::Device,
    props: &vk::PhysicalDeviceMemoryProperties,
    req: vk::MemoryRequirements,
    flags: Memory,
) -> vk::DeviceMemory {
    let index = (0..props.memory_type_count)
        .find(|&i| {
            req.memory_type_bits & (1 << i) != 0
                && props.memory_types[i as usize]
                    .property_flags
                    .contains(flags)
        })
        .expect("compatible memory type");
    let info = vk::MemoryAllocateInfo::default()
        .allocation_size(req.size)
        .memory_type_index(index);
    // SAFETY: selected from this resource's requirements on the same device.
    unsafe { device.allocate_memory(&info, None).unwrap() }
}

fn range() -> vk::ImageSubresourceRange {
    vk::ImageSubresourceRange::default()
        .aspect_mask(vk::ImageAspectFlags::COLOR)
        .level_count(1)
        .layer_count(1)
}

impl Exchange<'_> {
    fn transition(&self, image: vk::Image, old: Layout, new: Layout, src: Access, dst: Access) {
        let barrier = vk::ImageMemoryBarrier::default()
            .image(image)
            .subresource_range(range())
            .old_layout(old)
            .new_layout(new)
            .src_access_mask(src)
            .dst_access_mask(dst)
            .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED);
        // SAFETY: one queue, matching transfer stages, semaphore waits cover the whole command.
        unsafe {
            self.device.cmd_pipeline_barrier(
                self.command,
                Stage::TRANSFER,
                Stage::TRANSFER,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &[barrier],
            );
        }
    }

    fn transfer(&self, wait: u64, signal: Option<u64>, record: impl FnOnce()) {
        let waits = [self.timeline];
        let signals = &waits[..usize::from(signal.is_some())];
        let values = [wait];
        let mut timeline = vk::TimelineSemaphoreSubmitInfo::default()
            .wait_semaphore_values(&values)
            .signal_semaphore_values(signal.as_slice());
        let commands = [self.command];
        let submit = vk::SubmitInfo::default()
            .push_next(&mut timeline)
            .command_buffers(&commands)
            .wait_semaphores(&waits)
            .wait_dst_stage_mask(&[Stage::ALL_COMMANDS])
            .signal_semaphores(signals);
        // SAFETY: every preceding turn completed before resetting the pool.
        unsafe {
            self.device
                .reset_command_pool(self.pool, vk::CommandPoolResetFlags::empty())
                .unwrap();
            self.device
                .begin_command_buffer(self.command, &vk::CommandBufferBeginInfo::default())
                .unwrap();
            record();
            self.device.end_command_buffer(self.command).unwrap();
            self.device
                .queue_submit(self.queue, &[submit], vk::Fence::null())
                .unwrap();
        }
    }

    fn upload(&self, sources: &[vk::Image], value: u64, rgba: [u8; 4]) {
        let color = vk::ClearColorValue {
            float32: rgba.map(|v| v as f32 / 255.0),
        };
        self.transfer(value - 1, Some(value), || {
            for &image in sources {
                self.transition(
                    image,
                    Layout::UNDEFINED,
                    Layout::TRANSFER_DST_OPTIMAL,
                    Access::empty(),
                    Access::TRANSFER_WRITE,
                );
                // SAFETY: fully overwrite the selected source after its previous release.
                unsafe {
                    self.device.cmd_clear_color_image(
                        self.command,
                        image,
                        Layout::TRANSFER_DST_OPTIMAL,
                        &color,
                        &[range()],
                    );
                }
                self.transition(
                    image,
                    Layout::TRANSFER_DST_OPTIMAL,
                    Layout::GENERAL,
                    Access::TRANSFER_WRITE,
                    Access::empty(),
                );
            }
        });
    }

    fn complete(&self, value: u64) {
        let semaphores = [self.timeline];
        let values = [value];
        let wait = vk::SemaphoreWaitInfo::default()
            .semaphores(&semaphores)
            .values(&values);
        // SAFETY: all submits to this queue are from this thread.
        unsafe {
            self.device.wait_semaphores(&wait, 10_000_000_000).unwrap();
            self.device.queue_wait_idle(self.queue).unwrap();
            assert_eq!(
                self.device
                    .get_semaphore_counter_value(self.timeline)
                    .unwrap(),
                value
            );
        }
    }

    fn check(&self, images: &[vk::Image], release: u64, rgba: [u8; 4]) {
        self.transfer(release, None, || {
            for (index, &image) in images.iter().enumerate() {
                self.transition(
                    image,
                    Layout::GENERAL,
                    Layout::TRANSFER_SRC_OPTIMAL,
                    Access::empty(),
                    Access::TRANSFER_READ,
                );
                let region = vk::BufferImageCopy::default()
                    .buffer_offset((index * BYTES) as u64)
                    .image_subresource(
                        vk::ImageSubresourceLayers::default()
                            .aspect_mask(vk::ImageAspectFlags::COLOR)
                            .layer_count(1),
                    )
                    .image_extent(EXTENT);
                // SAFETY: each tightly packed output has its own region of the readback buffer.
                unsafe {
                    self.device.cmd_copy_image_to_buffer(
                        self.command,
                        image,
                        Layout::TRANSFER_SRC_OPTIMAL,
                        self.buffer,
                        &[region],
                    );
                }
                self.transition(
                    image,
                    Layout::TRANSFER_SRC_OPTIMAL,
                    Layout::GENERAL,
                    Access::TRANSFER_READ,
                    Access::empty(),
                );
            }
            let barrier = vk::MemoryBarrier::default()
                .src_access_mask(Access::TRANSFER_WRITE)
                .dst_access_mask(Access::HOST_READ);
            // SAFETY: make completed copies visible to the coherent host mapping.
            unsafe {
                self.device.cmd_pipeline_barrier(
                    self.command,
                    Stage::TRANSFER,
                    Stage::HOST,
                    vk::DependencyFlags::empty(),
                    &[barrier],
                    &[],
                    &[],
                );
            }
        });
        self.complete(release);
        // SAFETY: no further GPU writes until after this check returns.
        let bytes = unsafe { slice::from_raw_parts(self.mapped, images.len() * BYTES) };
        for (i, pixel) in bytes.as_chunks::<4>().0.iter().enumerate() {
            assert!(
                pixel.iter().zip(rgba).all(|(&a, b)| a.abs_diff(b) <= 1),
                "release {release}, pixel {i}: {pixel:?} vs {rgba:?}"
            );
        }
    }
}

fn main() -> Result<(), Status> {
    let path = std::env::args_os().nth(1).expect("absolute adapter path");
    // SAFETY: isolated harness supplies its own freshly linked v1 adapter.
    let provider =
        std::sync::Arc::new(unsafe { Provider::load(Path::new(&path)).expect("load adapter") });
    let entry = ash::Entry::linked();
    let app = vk::ApplicationInfo::default().api_version(vk::API_VERSION_1_3);
    // SAFETY: single-threaded diagnostic owns the instance, device and all
    // resources until final idle. Failures terminate the client without
    // attempting to destroy objects whose completion cannot be proven.
    unsafe {
        let instance = entry.create_instance(
            &vk::InstanceCreateInfo::default().application_info(&app),
            None,
        )?;
        let (physical, family) = instance
            .enumerate_physical_devices()?
            .into_iter()
            .find_map(|p| {
                instance
                    .get_physical_device_queue_family_properties(p)
                    .iter()
                    .position(|f| {
                        f.queue_flags
                            .contains(vk::QueueFlags::GRAPHICS | vk::QueueFlags::COMPUTE)
                    })
                    .map(|i| (p, i as u32))
            })
            .ok_or(Status::ERROR_FEATURE_NOT_PRESENT)?;
        let props = instance.get_physical_device_memory_properties(physical);
        let queues = [vk::DeviceQueueCreateInfo::default()
            .queue_family_index(family)
            .queue_priorities(&[1.0])];
        let features =
            vk::PhysicalDeviceFeatures::default().shader_storage_image_extended_formats(true);
        let mut timeline_feature =
            vk::PhysicalDeviceTimelineSemaphoreFeatures::default().timeline_semaphore(true);
        let extensions = [ash::khr::timeline_semaphore::NAME.as_ptr()];
        let device = instance.create_device(
            physical,
            &vk::DeviceCreateInfo::default()
                .enabled_features(&features)
                .queue_create_infos(&queues)
                .enabled_extension_names(&extensions)
                .push_next(&mut timeline_feature),
            None,
        )?;
        let queue = device.get_device_queue(family, 0);
        let pool = device.create_command_pool(
            &vk::CommandPoolCreateInfo::default().queue_family_index(family),
            None,
        )?;
        let command = device.allocate_command_buffers(
            &vk::CommandBufferAllocateInfo::default()
                .command_pool(pool)
                .command_buffer_count(1),
        )?[0];
        let mut kind =
            vk::SemaphoreTypeCreateInfo::default().semaphore_type(vk::SemaphoreType::TIMELINE);
        let timeline = device.create_semaphore(
            &vk::SemaphoreCreateInfo::default().push_next(&mut kind),
            None,
        )?;
        let size = (CAPACITY * BYTES) as u64;
        let buffer = device.create_buffer(
            &vk::BufferCreateInfo::default()
                .size(size)
                .usage(vk::BufferUsageFlags::TRANSFER_DST),
            None,
        )?;
        let readback = allocate(
            &device,
            &props,
            device.get_buffer_memory_requirements(buffer),
            Memory::HOST_COHERENT | Memory::HOST_VISIBLE,
        );
        device.bind_buffer_memory(buffer, readback, 0)?;
        let mapped = device
            .map_memory(readback, 0, size, vk::MemoryMapFlags::empty())?
            .cast();
        let exchange = Exchange {
            device: &device,
            queue,
            pool,
            command,
            timeline,
            buffer,
            mapped,
        };
        let mut images = Vec::new();
        let mut image = |usage| {
            let info = vk::ImageCreateInfo::default()
                .image_type(vk::ImageType::TYPE_2D)
                .format(vk::Format::R8G8B8A8_UNORM)
                .extent(EXTENT)
                .mip_levels(1)
                .array_layers(1)
                .samples(vk::SampleCountFlags::TYPE_1)
                .usage(usage | Usage::STORAGE | Usage::SAMPLED);
            let handle = device.create_image(&info, None).unwrap();
            let memory = allocate(
                &device,
                &props,
                device.get_image_memory_requirements(handle),
                Memory::DEVICE_LOCAL,
            );
            device.bind_image_memory(handle, memory, 0).unwrap();
            images.push((handle, memory));
            handle
        };
        let mut attach = Attach {
            size: 0,
            family,
            instance: instance.handle(),
            physical,
            device: device.handle(),
            instance_proc: entry.static_fn().get_instance_proc_addr,
            device_proc: instance.fp_v1_0().get_device_proc_addr,
            set_data: None,
            sources: std::array::from_fn(|_| image(Usage::TRANSFER_DST)),
            destinations: std::array::from_fn(|_| image(Usage::TRANSFER_SRC)),
            timeline,
            extent: vk::Extent2D {
                width: EXTENT.width,
                height: EXTENT.height,
            },
            capacity: CAPACITY as u32,
            sets: SETS as u32,
            flow: 1.0,
            performance: 0,
        };
        assert!(matches!(
            provider.attach(&attach),
            Err(Status::ERROR_INITIALIZATION_FAILED)
        ));
        attach.size = Attach::SIZE;
        DEVICE_PROC.set(attach.device_proc).unwrap();
        attach.device_proc = inject_pool_failure;
        assert!(matches!(
            provider.attach(&attach),
            Err(Status::ERROR_OUT_OF_DEVICE_MEMORY)
        ));
        assert_eq!(INJECTED.load(Ordering::Relaxed), 1);
        attach.device_proc = instance.fp_v1_0().get_device_proc_addr;
        let mut context = provider.attach(&attach)?;
        let mut outputs = 0;
        for (i, count) in [1, 2, 3, 4, 4, 4].into_iter().enumerate() {
            let color = [32 + 21 * i as u8, 180 - 19 * i as u8, 73, 255];
            let set = i % SETS;
            for generation in [false, true] {
                let (index, value) = context.source().unwrap();
                let sources = if value == 1 {
                    &attach.sources[..]
                } else {
                    &attach.sources[index..=index]
                };
                exchange.upload(sources, value, color);
                let plan = Plan::fixed(if generation { count } else { 0 }).unwrap();
                let release = context.schedule(queue, plan, set as u32)?;
                exchange.complete(release);
                assert!(context.ready()?);
                if generation {
                    let start = set * CAPACITY;
                    exchange.check(&attach.destinations[start..start + count], release, color);
                    outputs += count;
                }
            }
            if i == 2 {
                let (index, value) = context.source().unwrap();
                exchange.upload(&attach.sources[index..=index], value, color);
                assert_eq!(
                    context.schedule(queue, Plan::fixed(1).unwrap(), SETS as u32),
                    Err(Status::ERROR_INITIALIZATION_FAILED)
                );
                assert_eq!(context.abandon()?, value);
                exchange.complete(value);
            }
        }
        assert_eq!(context.source().unwrap(), (1, 38));
        context.close()?;
        device.unmap_memory(readback);
        device.destroy_buffer(buffer, None);
        device.free_memory(readback, None);
        for (image, memory) in images {
            device.destroy_image(image, None);
            device.free_memory(memory, None);
        }
        device.destroy_semaphore(timeline, None);
        device.destroy_command_pool(pool, None);
        device.destroy_device(None);
        instance.destroy_instance(None);
        println!(
            "framegen-vulkan: attached probe passed, {outputs} generated outputs, {} pixels",
            outputs * BYTES / 4
        );
    }
    Ok(())
}
