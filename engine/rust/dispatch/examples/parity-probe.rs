// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! Runs the Rust and C++ backends on the same moving pictures and compares
//! every output byte.
//!
//! parity-probe ADAPTER MODEL WIDTH HEIGHT ENCODING SCALE quality|performance
//!     [OUTPUTS [fp16]]
//!
//! MODEL is the path of a Lossless.dll, `flow` or `sleet`. PICTURES may name
//! a file of raw frames in the chosen size and format, and SKIP how many of
//! them to leave out. Otherwise a drawn scene moves.
use ash::vk::{
    self, AccessFlags as Access, ImageLayout as Layout, ImageUsageFlags as Usage,
    MemoryPropertyFlags as Memory, PipelineStageFlags as Stage,
};
use fgvk_dispatch::backend::{Algorithm, Attach, Context, Encoding, Options, Provider};
use fgvk_policy::Plan;
use std::{
    io::{Read, Seek, SeekFrom},
    path::Path,
    slice,
    sync::Arc,
    time::Instant,
};

const SETS: usize = 4;
/// Outputs per source. Zero only records history. Repeats cover all phases.
const COUNTS: [usize; 14] = [0, 1, 1, 2, 3, 0, 4, 1, 1, 1, 4, 2, 0, 1];

struct Gpu {
    device: ash::Device,
    memory: vk::PhysicalDeviceMemoryProperties,
    queue: vk::Queue,
    pool: vk::CommandPool,
    extent: vk::Extent2D,
    /// Images in each output set.
    outputs: usize,
}

fn half(value: f32) -> u16 {
    // Test content is zero or a normal binary16 value.
    let bits = value.to_bits();
    if value < 1.0 / 16384.0 {
        return 0;
    }
    (((bits >> 23) - 112) << 10 | (bits >> 13) & 0x3ff) as u16
}

/// Smooth texture that drifts, a box that moves the other way and a still
/// strip, like a game scene under an interface.
fn picture(extent: vk::Extent2D, frame: usize, encoding: Encoding) -> Vec<u8> {
    let mut bytes = Vec::new();
    let shift = frame as i32;
    for y in 0..extent.height as i32 {
        for x in 0..extent.width as i32 {
            let still = y < 24;
            let (u, v) = if still {
                (x, y)
            } else {
                (x + 7 * shift, y + 3 * shift)
            };
            let wave = |a: f32, b: f32| ((u as f32 * a).sin() * (v as f32 * b).cos() + 1.0) / 2.0;
            let left = extent.width as i32 / 2 - 11 * shift;
            let boxed = !still && (left..left + 90).contains(&x) && (60..130).contains(&y);
            let mut rgb = [wave(0.11, 0.07), wave(0.031, 0.13), wave(0.23, 0.019)];
            if boxed {
                rgb = [0.9, 0.2 + rgb[1] * 0.3, 0.1];
            }
            for value in [rgb[0], rgb[1], rgb[2], 1.0] {
                match encoding {
                    Encoding::Sdr8 => bytes.push((value * 255.0) as u8),
                    Encoding::ScRgbLinear => bytes.extend(half(value * 3.0).to_ne_bytes()),
                    _ => bytes.extend(half(value).to_ne_bytes()),
                }
            }
        }
    }
    bytes
}

impl Gpu {
    fn allocate(&self, need: vk::MemoryRequirements, flags: Memory) -> vk::DeviceMemory {
        let kind = (0..self.memory.memory_type_count)
            .find(|&i| {
                need.memory_type_bits & (1 << i) != 0
                    && self.memory.memory_types[i as usize]
                        .property_flags
                        .contains(flags)
            })
            .unwrap();
        let info = vk::MemoryAllocateInfo::default()
            .allocation_size(need.size)
            .memory_type_index(kind);
        // SAFETY: the type comes from this resource's own requirements.
        unsafe { self.device.allocate_memory(&info, None).unwrap() }
    }

    fn buffer(&self, size: usize) -> (vk::Buffer, vk::DeviceMemory, *mut u8) {
        let info = vk::BufferCreateInfo::default()
            .size(size as u64)
            .usage(vk::BufferUsageFlags::TRANSFER_SRC | vk::BufferUsageFlags::TRANSFER_DST);
        // SAFETY: new resources on a live device.
        unsafe {
            let buffer = self.device.create_buffer(&info, None).unwrap();
            let need = self.device.get_buffer_memory_requirements(buffer);
            let flags = Memory::HOST_VISIBLE | Memory::HOST_COHERENT;
            let memory = self.allocate(need, flags);
            self.device.bind_buffer_memory(buffer, memory, 0).unwrap();
            let map = vk::MemoryMapFlags::empty();
            let pointer = self.device.map_memory(memory, 0, vk::WHOLE_SIZE, map);
            (buffer, memory, pointer.unwrap().cast())
        }
    }

    fn image(&self, format: vk::Format, usage: Usage) -> (vk::Image, vk::DeviceMemory) {
        let info = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(format)
            .extent(self.extent.into())
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .usage(usage | Usage::STORAGE | Usage::SAMPLED);
        // SAFETY: new resources on a live device.
        unsafe {
            let image = self.device.create_image(&info, None).unwrap();
            let need = self.device.get_image_memory_requirements(image);
            let memory = self.allocate(need, Memory::DEVICE_LOCAL);
            self.device.bind_image_memory(image, memory, 0).unwrap();
            (image, memory)
        }
    }

    /// Submit one copy, wait for `wait` first, then signal the next value.
    fn copy(
        &self,
        timeline: vk::Semaphore,
        wait: u64,
        signal: bool,
        record: impl FnOnce(vk::CommandBuffer),
    ) {
        let d = &self.device;
        let values = [wait, wait + 1];
        let semaphores = [timeline];
        let signals = &semaphores[..usize::from(signal)];
        let mut info = vk::TimelineSemaphoreSubmitInfo::default()
            .wait_semaphore_values(&values[..1])
            .signal_semaphore_values(&values[1..][..usize::from(signal)]);
        // SAFETY: a new command buffer. The single queue is used from here only.
        unsafe {
            let allocate = vk::CommandBufferAllocateInfo::default()
                .command_pool(self.pool)
                .command_buffer_count(1);
            let commands = d.allocate_command_buffers(&allocate).unwrap();
            d.begin_command_buffer(commands[0], &vk::CommandBufferBeginInfo::default())
                .unwrap();
            record(commands[0]);
            d.end_command_buffer(commands[0]).unwrap();
            let submit = vk::SubmitInfo::default()
                .push_next(&mut info)
                .wait_semaphores(&semaphores)
                .wait_dst_stage_mask(&[Stage::ALL_COMMANDS])
                .command_buffers(&commands)
                .signal_semaphores(signals);
            d.queue_submit(self.queue, &[submit], vk::Fence::null())
                .unwrap();
        }
    }

    fn transition(&self, c: vk::CommandBuffer, image: vk::Image, l: [Layout; 2], a: [Access; 2]) {
        let barrier = vk::ImageMemoryBarrier::default()
            .image(image)
            .old_layout(l[0])
            .new_layout(l[1])
            .src_access_mask(a[0])
            .dst_access_mask(a[1])
            .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .subresource_range(vk::ImageSubresourceRange {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                level_count: 1,
                layer_count: 1,
                ..Default::default()
            });
        let stage = Stage::TRANSFER;
        let none = vk::DependencyFlags::empty();
        // SAFETY: recording into the caller's command buffer.
        unsafe {
            self.device
                .cmd_pipeline_barrier(c, stage, stage, none, &[], &[], &[barrier]);
        }
    }

    fn region(&self, offset: usize) -> vk::BufferImageCopy {
        vk::BufferImageCopy::default()
            .buffer_offset(offset as u64)
            .image_subresource(vk::ImageSubresourceLayers {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                layer_count: 1,
                ..Default::default()
            })
            .image_extent(self.extent.into())
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    /// Finish each batch and read all of its outputs.
    Compare,
    /// Submit without waiting and read only what no later batch replaces.
    Overlap,
    /// Submit this many batches with this many outputs, and read nothing.
    /// Single batches mostly measure how far the GPU has clocked down.
    Sustain(usize, usize),
}

struct Run {
    outputs: Vec<Vec<u8>>,
    setup_ms: f64,
    /// Milliseconds per batch, copies included.
    batch_ms: f64,
}

#[allow(clippy::too_many_arguments)]
fn run(
    gpu: &Gpu,
    pictures: &[Vec<u8>],
    attach: &mut Attach,
    encoding: Encoding,
    mode: Mode,
    open: impl FnOnce(&Attach) -> Result<Context, vk::Result>,
) -> Run {
    let d = &gpu.device;
    let bytes = pictures[0].len();
    // SAFETY: this thread owns the only queue. Everything is idle at the end.
    unsafe {
        let mut kind =
            vk::SemaphoreTypeCreateInfo::default().semaphore_type(vk::SemaphoreType::TIMELINE);
        let info = vk::SemaphoreCreateInfo::default().push_next(&mut kind);
        let timeline = d.create_semaphore(&info, None).unwrap();
        let sources = [(); 2].map(|()| gpu.image(encoding.format(), Usage::TRANSFER_DST));
        let destinations: Vec<_> = (0..gpu.outputs * SETS)
            .map(|_| gpu.image(encoding.format(), Usage::TRANSFER_SRC))
            .collect();
        attach.timeline = timeline;
        attach.sources = sources.map(|s| s.0);
        for (slot, image) in attach.destinations.iter_mut().zip(&destinations) {
            *slot = image.0;
        }
        let started = Instant::now();
        let mut context = open(attach).expect("backend");
        let setup_ms = started.elapsed().as_secs_f64() * 1000.0;

        let upload = gpu.buffer(bytes * COUNTS.len());
        for (i, picture) in pictures.iter().enumerate() {
            upload.2.add(i * bytes).copy_from(picture.as_ptr(), bytes);
        }
        let readback = gpu.buffer(bytes * gpu.outputs);
        let general = [Layout::GENERAL; 2];
        let finish = |value: u64| {
            let wait = vk::SemaphoreWaitInfo::default()
                .semaphores(slice::from_ref(&timeline))
                .values(slice::from_ref(&value));
            d.wait_semaphores(&wait, 10_000_000_000).unwrap();
        };
        let mut result = Run {
            outputs: Vec::new(),
            setup_ms,
            batch_ms: 0.0,
        };
        let mut last = 0;
        let counts = match mode {
            Mode::Sustain(batches, count) => vec![count; batches],
            _ => COUNTS.map(|n| n.min(gpu.outputs)).to_vec(),
        };
        let synchronous = mode == Mode::Compare;
        let started = Instant::now();
        for (frame, &count) in counts.iter().enumerate() {
            let (slot, value) = context.source().unwrap();
            let targets = if frame == 0 { 0..2 } else { slot..slot + 1 };
            gpu.copy(timeline, value - 1, true, |c| {
                for image in &attach.sources[targets] {
                    let to = [Layout::UNDEFINED, Layout::GENERAL];
                    gpu.transition(c, *image, to, [Access::empty(), Access::TRANSFER_WRITE]);
                    let region = gpu.region(frame % COUNTS.len() * bytes);
                    d.cmd_copy_buffer_to_image(c, upload.0, *image, Layout::GENERAL, &[region]);
                }
            });
            if synchronous {
                finish(value);
            }
            let set = frame % SETS;
            last = context
                .schedule(gpu.queue, Plan::fixed(count).unwrap(), set as u32)
                .expect("schedule");
            if synchronous {
                finish(last);
            }
            let kept = mode == Mode::Overlap && frame + SETS >= counts.len();
            if count != 0 && (synchronous || kept) {
                gpu.copy(timeline, last, false, |c| {
                    for i in 0..count {
                        let image = attach.destinations[set * gpu.outputs + i];
                        gpu.transition(c, image, general, [Access::empty(), Access::TRANSFER_READ]);
                        let region = gpu.region(i * bytes);
                        d.cmd_copy_image_to_buffer(
                            c,
                            image,
                            Layout::GENERAL,
                            readback.0,
                            &[region],
                        );
                    }
                    let barrier = vk::MemoryBarrier::default()
                        .src_access_mask(Access::TRANSFER_WRITE)
                        .dst_access_mask(Access::HOST_READ);
                    let none = vk::DependencyFlags::empty();
                    d.cmd_pipeline_barrier(
                        c,
                        Stage::TRANSFER,
                        Stage::HOST,
                        none,
                        &[barrier],
                        &[],
                        &[],
                    );
                });
                d.queue_wait_idle(gpu.queue).unwrap();
                let data = slice::from_raw_parts(readback.2, bytes * count);
                result
                    .outputs
                    .extend(data.chunks(bytes).map(<[u8]>::to_vec));
            }
        }
        finish(last);
        result.batch_ms = started.elapsed().as_secs_f64() * 1000.0 / counts.len() as f64;
        d.queue_wait_idle(gpu.queue).unwrap();
        assert!(context.ready().unwrap());
        context.close().unwrap();
        d.reset_command_pool(gpu.pool, vk::CommandPoolResetFlags::RELEASE_RESOURCES)
            .unwrap();
        d.destroy_semaphore(timeline, None);
        for (image, memory) in sources.into_iter().chain(destinations) {
            d.destroy_image(image, None);
            d.free_memory(memory, None);
        }
        for (buffer, memory, _) in [upload, readback] {
            d.destroy_buffer(buffer, None);
            d.free_memory(memory, None);
        }
        result
    }
}

/// Largest and mean channel difference, in raw units.
fn difference(a: &[u8], b: &[u8], wide: bool) -> (u32, f64) {
    let values = |v: &[u8]| -> Vec<u32> {
        if wide {
            let pairs = v.as_chunks::<2>().0;
            pairs
                .iter()
                .map(|b| u16::from_ne_bytes(*b).into())
                .collect()
        } else {
            v.iter().map(|&b| b.into()).collect()
        }
    };
    let (a, b) = (values(a), values(b));
    let differences = a.iter().zip(&b).map(|(a, b)| a.abs_diff(*b));
    let sum: u64 = differences.clone().map(u64::from).sum();
    (differences.max().unwrap(), sum as f64 / a.len() as f64)
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [adapter, model, width, height, encoding, scale, mode, rest @ ..] = &args[..] else {
        panic!("at least seven arguments expected, see the source");
    };
    let outputs = rest.first().map_or(4, |n| n.parse().unwrap());
    let fp16 = rest.get(1).is_some_and(|word| word == "fp16");
    let algorithm = match model.as_str() {
        "flow" => Algorithm::OpticalFlow,
        "sleet" => Algorithm::Sleet,
        dll => Algorithm::Lossless(Path::new(dll)),
    };
    let encoding = match encoding.as_str() {
        "sdr" => Encoding::Sdr8,
        "sdr-high" => Encoding::SdrHighPrecision,
        "scrgb" => Encoding::ScRgbLinear,
        "hdr10" => Encoding::Hdr10Pq,
        _ => panic!("unknown encoding"),
    };
    let extent = vk::Extent2D {
        width: width.parse().unwrap(),
        height: height.parse().unwrap(),
    };
    let options = Options {
        encoding,
        shader_float16: fp16,
        allow_fp16: fp16,
        algorithm,
    };
    let entry = ash::Entry::linked();
    // SAFETY: a single-threaded diagnostic that owns every handle it uses.
    unsafe {
        let provider = Arc::new(Provider::load(Path::new(adapter)).expect("adapter"));
        let app = vk::ApplicationInfo::default().api_version(vk::API_VERSION_1_3);
        let info = vk::InstanceCreateInfo::default().application_info(&app);
        let instance = entry.create_instance(&info, None).unwrap();
        let physical = instance.enumerate_physical_devices().unwrap()[0];
        let family = instance
            .get_physical_device_queue_family_properties(physical)
            .iter()
            .position(|f| f.queue_flags.contains(vk::QueueFlags::COMPUTE))
            .unwrap() as u32;
        let queues = [vk::DeviceQueueCreateInfo::default()
            .queue_family_index(family)
            .queue_priorities(&[1.0])];
        let features =
            vk::PhysicalDeviceFeatures::default().shader_storage_image_extended_formats(true);
        let mut timeline =
            vk::PhysicalDeviceTimelineSemaphoreFeatures::default().timeline_semaphore(true);
        let mut half = vk::PhysicalDeviceShaderFloat16Int8Features::default().shader_float16(true);
        let mut memory = vk::PhysicalDeviceVulkanMemoryModelFeatures::default()
            .vulkan_memory_model(true)
            .vulkan_memory_model_device_scope(true);
        let mut matrix =
            vk::PhysicalDeviceCooperativeMatrixFeaturesKHR::default().cooperative_matrix(true);
        let names = [ash::khr::cooperative_matrix::NAME.as_ptr()];
        let mut info = vk::DeviceCreateInfo::default()
            .enabled_features(&features)
            .queue_create_infos(&queues)
            .push_next(&mut timeline);
        if fp16 {
            info = info.push_next(&mut half);
        }
        if fp16 && algorithm == Algorithm::Sleet {
            info = info
                .push_next(&mut memory)
                .push_next(&mut matrix)
                .enabled_extension_names(&names);
        }
        let device = instance.create_device(physical, &info, None).unwrap();
        let info = vk::CommandPoolCreateInfo::default().queue_family_index(family);
        let gpu = Gpu {
            memory: instance.get_physical_device_memory_properties(physical),
            queue: device.get_device_queue(family, 0),
            pool: device.create_command_pool(&info, None).unwrap(),
            extent,
            outputs,
            device,
        };
        let mut attach = Attach {
            size: Attach::SIZE,
            family,
            queue: gpu.queue,
            instance: instance.handle(),
            physical,
            device: gpu.device.handle(),
            instance_proc: entry.static_fn().get_instance_proc_addr,
            device_proc: instance.fp_v1_0().get_device_proc_addr,
            set_data: None,
            sources: Default::default(),
            destinations: Default::default(),
            timeline: vk::Semaphore::null(),
            extent,
            capacity: outputs as u32,
            sets: SETS as u32,
            flow: 1.0 / scale.parse::<f32>().unwrap(),
            performance: u32::from(mode == "performance"),
        };
        let pictures: Vec<_> = match std::env::var_os("PICTURES") {
            None => (0..COUNTS.len())
                .map(|frame| picture(extent, frame, encoding))
                .collect(),
            Some(path) => {
                let texel = if encoding == Encoding::Sdr8 { 4 } else { 8 };
                let bytes = (extent.width * extent.height * texel) as usize;
                let skip = std::env::var("SKIP").map_or(0, |n| n.parse().unwrap());
                let mut file = std::fs::File::open(path).unwrap();
                file.seek(SeekFrom::Start((skip * bytes) as u64)).unwrap();
                let mut frame = || {
                    let mut data = vec![0; bytes];
                    file.read_exact(&mut data).unwrap();
                    data
                };
                COUNTS.map(|_| frame()).to_vec()
            }
        };
        let native = |a: &Attach| provider.attach_with(a, options);
        let bridge = |a: &Attach| provider.attach_bridge(a, options);
        let theirs = run(
            &gpu,
            &pictures,
            &mut attach,
            encoding,
            Mode::Compare,
            bridge,
        );
        let ours = run(
            &gpu,
            &pictures,
            &mut attach,
            encoding,
            Mode::Compare,
            native,
        );
        let again = run(
            &gpu,
            &pictures,
            &mut attach,
            encoding,
            Mode::Overlap,
            native,
        );

        assert_eq!(ours.outputs.len(), theirs.outputs.len());
        let wide = encoding != Encoding::Sdr8;
        let mut different = 0;
        for (i, (a, b)) in ours.outputs.iter().zip(&theirs.outputs).enumerate() {
            if a != b {
                different += 1;
                let (max, mean) = difference(a, b, wide);
                println!("output {i} differs: max={max} mean={mean:.4}");
                // C++ Lossless reads a history slot it has not written yet
                // for its first output. Rust fills that slot.
                let lossless = matches!(algorithm, Algorithm::Lossless(_));
                assert!(i == 0 && lossless, "unexpected difference");
            }
        }
        // Overlapping batches must not change anything.
        let tail = &ours.outputs[ours.outputs.len() - again.outputs.len()..];
        assert!(
            !tail.is_empty() && tail == again.outputs,
            "overlap changed the result"
        );
        for count in [1, outputs.min(3)] {
            let mode = Mode::Sustain(600, count);
            // Alternate, so neither side always finds a warmer GPU.
            let mut best = [f64::MAX; 2];
            for _ in 0..4 {
                let b = run(&gpu, &pictures, &mut attach, encoding, mode, bridge).batch_ms;
                let n = run(&gpu, &pictures, &mut attach, encoding, mode, native).batch_ms;
                best = [best[0].min(b), best[1].min(n)];
            }
            println!(
                "{count} per source: c++ {:.3} ms, rust {:.3} ms",
                best[0], best[1]
            );
        }
        println!(
            "setup: c++ {:.0} ms, rust {:.0} ms",
            theirs.setup_ms, ours.setup_ms
        );
        println!("{different} of {} outputs differ", ours.outputs.len());
        gpu.device.destroy_command_pool(gpu.pool, None);
        gpu.device.destroy_device(None);
        instance.destroy_instance(None);
    }
}
