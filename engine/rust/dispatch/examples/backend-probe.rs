// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! Serial offscreen exchange with the attached backend.
//!
//! backend-probe [CASE [DLL]]
use ash::vk::{
    self, AccessFlags as Access, ImageLayout as Layout, ImageUsageFlags as Usage,
    MemoryPropertyFlags as Memory, PipelineStageFlags as Stage, Result as Status,
};
use fgvk_dispatch::backend::{self, Algorithm, Attach, Encoding, Options, Support};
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
const PIXELS: usize = (EXTENT.width * EXTENT.height) as usize;
const CAPACITY: usize = 4;
const SETS: usize = 3;

static DEVICE_PROC: OnceLock<vk::PFN_vkGetDeviceProcAddr> = OnceLock::new();

// For the offscreen HDR case only, stand in for WSI at the final barrier.
// The booked image is a plain image, so it must stay in GENERAL for readback.
static PIPELINE: OnceLock<vk::PFN_vkCmdPipelineBarrier> = OnceLock::new();
static SCREEN: OnceLock<vk::Image> = OnceLock::new();
static PRESENTS: AtomicUsize = AtomicUsize::new(0);

unsafe extern "system" fn offscreen_barrier(
    buffer: vk::CommandBuffer,
    src: Stage,
    dst: Stage,
    flags: vk::DependencyFlags,
    nm: u32,
    memory: *const vk::MemoryBarrier<'_>,
    nb: u32,
    buffers: *const vk::BufferMemoryBarrier<'_>,
    ni: u32,
    images: *const vk::ImageMemoryBarrier<'_>,
) {
    let adjusted;
    // SAFETY: the provider supplies one live barrier for the final transition.
    let out = if ni == 1
        && unsafe {
            (*images).new_layout == Layout::PRESENT_SRC_KHR
                && Some(&(*images).image) == SCREEN.get()
        } {
        PRESENTS.fetch_add(1, Ordering::Relaxed);
        // SAFETY: the single copy lives through the synchronous driver call.
        adjusted = unsafe { *images }.new_layout(Layout::GENERAL);
        &adjusted
    } else {
        images
    };
    // SAFETY: the original arguments and the optional replacement are live.
    unsafe { PIPELINE.get().unwrap()(buffer, src, dst, flags, nm, memory, nb, buffers, ni, out) }
}

unsafe extern "system" fn offscreen_proc(
    device: vk::Device,
    name: *const c_char,
) -> vk::PFN_vkVoidFunction {
    // SAFETY: the exact command name determines the function type.
    unsafe {
        if CStr::from_ptr(name) == c"vkCmdPipelineBarrier" {
            Some(mem::transmute::<
                vk::PFN_vkCmdPipelineBarrier,
                unsafe extern "system" fn(),
            >(offscreen_barrier))
        } else {
            (DEVICE_PROC.get()?)(device, name)
        }
    }
}
static INJECTED: AtomicUsize = AtomicUsize::new(0);

fn color(encoding: Encoding, i: usize) -> [f32; 4] {
    match encoding {
        Encoding::Sdr8 => {
            [32 + 21 * i as u8, 180 - 19 * i as u8, 73, 255].map(|v| v as f32 / 255.0)
        }
        // Exact binary16 inputs. The scRGB highlight must survive above white.
        Encoding::SdrHighPrecision => [0.5, 0.375, 0.75, 1.0],
        Encoding::ScRgbLinear => [2.125, 0.625, 0.375, 1.0],
        Encoding::Hdr10Pq => [0.625, 0.59375, 0.5625, 1.0],
    }
}

// Every expected channel in this control is positive and normal. Reject any
// sign, zero, subnormal, infinity or NaN before rebiasing the exponent.
fn half(bits: [u8; 2]) -> f32 {
    let raw = u16::from_ne_bytes(bits);
    if !(0x0400..0x7c00).contains(&raw) {
        return f32::NAN;
    }
    f32::from_bits((u32::from(raw) << 13) + ((127 - 15) << 23))
}

#[test]
fn readback_distinguishes_pq_and_linear_highlights_and_rejects_invalid_samples() {
    for (encoding, bits) in [
        (
            Encoding::SdrHighPrecision,
            [0x3800u16, 0x3600, 0x3a00, 0x3c00],
        ),
        (Encoding::ScRgbLinear, [0x4040, 0x3900, 0x3600, 0x3c00]),
        (Encoding::Hdr10Pq, [0x3900, 0x38c0, 0x3880, 0x3c00]),
    ] {
        assert_eq!(bits.map(|v| half(v.to_ne_bytes())), color(encoding, 0));
    }
    for bad in [0u16, 1, 0x7c00, 0x7e00, 0xbc00] {
        assert!(half(bad.to_ne_bytes()).is_nan());
    }
}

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

const WIDTH: usize = EXTENT.width as usize;
const HEIGHT: usize = EXTENT.height as usize;
const INTERIOR: usize = (WIDTH - 2) * (HEIGHT - 2);
const OUTLIER: u8 = 12;
const BORDER_LIMIT: usize = 32;

// Measure the outermost ring separately. All pixels, including the border,
// still contribute to each frame's mean and must replay byte for byte.
#[derive(Default)]
struct Lossless {
    reference: Vec<[u8; 4]>,
    peak: [u8; 4],
    peak_at: [(usize, usize, usize); 4],
    sum: [u64; 4],
    worst_mean: [f64; 4],
    interior_peak: [u8; 4],
    interior_sum: [u64; 4],
    interior_outliers: usize,
    border_outliers: usize,
    worst_border: usize,
    max_outlier_inset: usize,
    replay: Option<usize>,
}

impl Lossless {
    fn observe(&mut self, pixels: &[[u8; 4]], expected: [u8; 4]) {
        assert_eq!(pixels.len(), PIXELS);
        if let Some(start) = &mut self.replay {
            let end = *start + pixels.len();
            if let Some(i) = self.reference[*start..end]
                .iter()
                .zip(pixels)
                .position(|(a, b)| a != b)
            {
                panic!(
                    "Lossless repeat differed at pixel {}: {:?} vs {:?}",
                    *start + i,
                    self.reference[*start + i],
                    pixels[i]
                );
            }
            *start = end;
            return;
        }
        let index = self.reference.len() / PIXELS;
        let mut frame = [0u64; 4];
        let mut border = 0;
        for (offset, pixel) in pixels.iter().enumerate() {
            let (x, y) = (offset % WIDTH, offset / WIDTH);
            let inset = x.min(WIDTH - 1 - x).min(y).min(HEIGHT - 1 - y);
            let mut outlier = false;
            for c in 0..4 {
                let error = pixel[c].abs_diff(expected[c]);
                if error > self.peak[c] {
                    self.peak[c] = error;
                    self.peak_at[c] = (index, x, y);
                }
                if inset > 0 {
                    self.interior_peak[c] = self.interior_peak[c].max(error);
                    self.interior_sum[c] += u64::from(error);
                }
                outlier |= error > OUTLIER;
                frame[c] += u64::from(error);
            }
            if outlier {
                self.max_outlier_inset = self.max_outlier_inset.max(inset);
                if inset == 0 {
                    border += 1;
                } else {
                    self.interior_outliers += 1;
                }
            }
        }
        self.border_outliers += border;
        self.worst_border = self.worst_border.max(border);
        for (c, sum) in frame.into_iter().enumerate() {
            self.sum[c] += sum;
            self.worst_mean[c] = self.worst_mean[c].max(sum as f64 / pixels.len() as f64);
        }
        self.reference.extend_from_slice(pixels);
    }

    fn mean(&self) -> [f64; 4] {
        self.sum.map(|sum| sum as f64 / self.reference.len() as f64)
    }

    fn interior_mean(&self) -> [f64; 4] {
        let count = self.reference.len() / PIXELS * INTERIOR;
        self.interior_sum.map(|sum| sum as f64 / count as f64)
    }

    fn within_limits(&self) -> bool {
        // At most 32 of 61,440 pixels per output can exceed twelve code
        // values, all at the edge. Enforce a tenth of a code per channel
        // on every complete frame so rare errors cannot mask a shifted image.
        self.interior_peak.iter().all(|&max| max <= OUTLIER)
            && self.worst_border <= BORDER_LIMIT
            && self.worst_mean.iter().all(|&mean| mean <= 0.1)
    }
}

#[test]
fn lossless_tracks_locations_counts_and_replays_every_pixel() {
    let expected = [32, 180, 73, 255];
    let mut pixels = vec![expected; PIXELS];
    pixels[WIDTH - 1] = [14, 78, 32, 110];
    pixels[WIDTH + 2] = [32, 178, 72, 253];
    let mut stats = Lossless::default();
    stats.observe(&pixels, expected);
    assert_eq!(stats.peak, [18, 102, 41, 145]);
    assert_eq!(stats.peak_at, [(0, WIDTH - 1, 0); 4]);
    assert_eq!(
        stats.mean(),
        [18.0, 104.0, 42.0, 147.0].map(|v| v / PIXELS as f64)
    );
    assert_eq!(stats.interior_peak, [0, 2, 1, 2]);
    assert_eq!(
        stats.interior_mean(),
        [0.0, 2.0, 1.0, 2.0].map(|v| v / INTERIOR as f64)
    );
    assert_eq!((stats.border_outliers, stats.interior_outliers), (1, 0));
    assert!(stats.within_limits());
    stats.replay = Some(0);
    stats.observe(&pixels, expected);
    assert_eq!(stats.replay, Some(PIXELS));
}

#[test]
fn lossless_rejects_blank_rows_sparse_interior_damage_and_frame_bias() {
    let expected = [32, 180, 73, 255];
    let reject = |pixels: &[[u8; 4]]| {
        let mut stats = Lossless::default();
        stats.observe(&vec![expected; PIXELS], expected);
        stats.observe(pixels, expected);
        assert!(!stats.within_limits());
        stats
    };
    let mut pixels = vec![expected; PIXELS];
    pixels[..WIDTH].fill([0; 4]);
    assert_eq!(reject(&pixels).worst_border, WIDTH);
    pixels.fill(expected);
    pixels[..=BORDER_LIMIT].fill([45, 180, 73, 255]);
    assert_eq!(reject(&pixels).worst_border, BORDER_LIMIT + 1);
    pixels.fill(expected);
    pixels[3 * WIDTH + 7][0] += 13;
    let stats = reject(&pixels);
    assert_eq!(stats.peak_at[0], (1, 7, 3));
    assert_eq!(stats.max_outlier_inset, 3);
    assert_eq!(stats.interior_outliers, 1);
    pixels.fill([32, 179, 73, 255]);
    assert_eq!(reject(&pixels).worst_mean[1], 1.0);
}

struct Exchange<'a> {
    device: &'a ash::Device,
    queue: vk::Queue,
    pool: vk::CommandPool,
    command: vk::CommandBuffer,
    timeline: vk::Semaphore,
    buffer: vk::Buffer,
    mapped: *const u8,
    encoding: Encoding,
    bytes: usize,
    lossless: Option<Lossless>,
    packed: Option<Vec<u8>>,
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

    fn upload(&self, sources: &[vk::Image], value: u64, rgba: [f32; 4]) {
        let color = vk::ClearColorValue { float32: rgba };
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

    fn check(&mut self, images: &[vk::Image], release: u64, rgba: [f32; 4]) {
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
                    .buffer_offset((index * self.bytes) as u64)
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
        let bytes = unsafe { slice::from_raw_parts(self.mapped, images.len() * self.bytes) };
        if let Some(pixels) = &mut self.packed {
            // Compare all pixels across paths, and also reject a common
            // all-black, mispacked or stale frame on this flat-color input.
            for frame in bytes.chunks_exact(self.bytes) {
                let center = 4 * (PIXELS / 2 + WIDTH / 2);
                let word = u32::from_le_bytes(frame[center..center + 4].try_into().unwrap());
                for (channel, &expected) in rgba[..3].iter().enumerate() {
                    let value = ((word >> (10 * channel)) & 1023) as f32 / 1023.;
                    assert!(
                        (value - expected).abs() < 0.02,
                        "release {release} channel {channel}: {value} vs {expected}"
                    );
                }
            }
            pixels.extend_from_slice(bytes);
            return;
        }
        if self.encoding == Encoding::Sdr8 {
            let expected = rgba.map(|v| (v * 255.0).round() as u8);
            let pixels = bytes.as_chunks::<4>().0;
            if let Some(stats) = &mut self.lossless {
                for frame in pixels.as_chunks::<PIXELS>().0 {
                    stats.observe(frame, expected);
                }
                return;
            }
            for (i, pixel) in pixels.iter().enumerate() {
                assert!(
                    pixel.iter().zip(expected).all(|(&a, b)| a.abs_diff(b) <= 1),
                    "release {release}, pixel {i}: {pixel:?} vs {expected:?}"
                );
            }
        } else {
            let tolerance = match self.encoding {
                Encoding::ScRgbLinear => 0.005,
                Encoding::Hdr10Pq => 0.003,
                _ => 0.001,
            };
            for (i, pixel) in bytes.as_chunks::<8>().0.iter().enumerate() {
                let actual =
                    std::array::from_fn::<_, 4, _>(|c| half([pixel[2 * c], pixel[2 * c + 1]]));
                assert!(
                    actual
                        .iter()
                        .zip(rgba)
                        .all(|(&a, b)| (a - b).abs() <= tolerance),
                    "release {release}, pixel {i}: {actual:?} vs {rgba:?}"
                );
            }
        }
    }
}

fn main() -> Result<(), Status> {
    let mut args = std::env::args_os().skip(1);
    let case = args.next().unwrap_or_else(|| "sdr".into());
    let case = case.to_str().expect("probe case");
    let file = args.next();
    let algorithm = match (case, file.as_deref()) {
        ("lossless" | "lossless-fp16" | "lossless-hdr10", Some(path)) => {
            Algorithm::Lossless(Path::new(path))
        }
        ("lossless" | "lossless-fp16" | "lossless-hdr10", None) | (_, Some(_)) => {
            return Err(Status::ERROR_INITIALIZATION_FAILED)
        }
        _ => Algorithm::OpticalFlow {
            support: Support::PLAIN,
        },
    };
    let encoding = match case {
        "sdr" | "sdr-fp16" | "lossless" | "lossless-fp16" => Encoding::Sdr8,
        "sdr-high" => Encoding::SdrHighPrecision,
        "scrgb" => Encoding::ScRgbLinear,
        "hdr10" | "lossless-hdr10" => Encoding::Hdr10Pq,
        _ => return Err(Status::ERROR_INITIALIZATION_FAILED),
    };
    let fp16 = matches!(case, "sdr-fp16" | "lossless-fp16");
    let packed = case == "lossless-hdr10";
    let format = |usage| {
        if packed && usage == Usage::TRANSFER_SRC {
            vk::Format::A2B10G10R10_UNORM_PACK32
        } else {
            encoding.format()
        }
    };
    let options = Options {
        encoding,
        packed_sources: None,
        packed_output: packed,
        shader_float16: fp16,
        allow_fp16: fp16,
        algorithm,
        converted: &[],
    };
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
        let mut available = vk::PhysicalDeviceShaderFloat16Int8Features::default();
        let mut timeline = vk::PhysicalDeviceTimelineSemaphoreFeatures::default();
        let mut support = vk::PhysicalDeviceFeatures2::default()
            .push_next(&mut available)
            .push_next(&mut timeline);
        instance.get_physical_device_features2(physical, &mut support);
        if support.features.shader_storage_image_extended_formats == vk::FALSE
            || timeline.timeline_semaphore == vk::FALSE
            || (fp16 && available.shader_float16 == vk::FALSE)
        {
            return Err(Status::ERROR_FEATURE_NOT_PRESENT);
        }
        for transfer in [Usage::TRANSFER_SRC, Usage::TRANSFER_DST] {
            let limits = instance.get_physical_device_image_format_properties(
                physical,
                format(transfer),
                vk::ImageType::TYPE_2D,
                vk::ImageTiling::OPTIMAL,
                transfer | Usage::SAMPLED | Usage::STORAGE,
                vk::ImageCreateFlags::empty(),
            )?;
            if limits.max_extent.width < EXTENT.width
                || limits.max_extent.height < EXTENT.height
                || !limits.sample_counts.contains(vk::SampleCountFlags::TYPE_1)
            {
                return Err(Status::ERROR_FORMAT_NOT_SUPPORTED);
            }
        }
        let queues = [vk::DeviceQueueCreateInfo::default()
            .queue_family_index(family)
            .queue_priorities(&[1.0])];
        let features =
            vk::PhysicalDeviceFeatures::default().shader_storage_image_extended_formats(true);
        let mut timeline_feature =
            vk::PhysicalDeviceTimelineSemaphoreFeatures::default().timeline_semaphore(true);
        let mut precision =
            vk::PhysicalDeviceShaderFloat16Int8Features::default().shader_float16(fp16);
        let extensions = [ash::khr::timeline_semaphore::NAME.as_ptr()];
        let device = instance.create_device(
            physical,
            &vk::DeviceCreateInfo::default()
                .enabled_features(&features)
                .queue_create_infos(&queues)
                .enabled_extension_names(&extensions)
                .push_next(&mut precision)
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
        let bytes = PIXELS
            * if packed || encoding == Encoding::Sdr8 {
                4
            } else {
                8
            };
        let size = (CAPACITY * bytes) as u64;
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
        let mut exchange = Exchange {
            lossless: (matches!(algorithm, Algorithm::Lossless(_)) && !packed)
                .then(Lossless::default),
            packed: packed.then(Vec::new),
            device: &device,
            queue,
            pool,
            command,
            timeline,
            buffer,
            mapped,
            encoding,
            bytes,
        };
        let mut images = Vec::new();
        let mut image = |usage| {
            let info = vk::ImageCreateInfo::default()
                .image_type(vk::ImageType::TYPE_2D)
                .format(format(usage))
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
            family,
            queue,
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
        attach.sets = 0;
        assert!(matches!(
            backend::attach(&attach, options),
            Err(Status::ERROR_INITIALIZATION_FAILED)
        ));
        attach.sets = SETS as u32;
        DEVICE_PROC.set(attach.device_proc).unwrap();
        attach.device_proc = inject_pool_failure;
        assert!(matches!(
            backend::attach(&attach, options),
            Err(Status::ERROR_OUT_OF_DEVICE_MEMORY)
        ));
        assert_eq!(INJECTED.load(Ordering::Relaxed), 1);
        attach.device_proc = instance.fp_v1_0().get_device_proc_addr;
        if case == "sdr" {
            // An unavailable DLL. A device cannot be a parent directory.
            let missing = Options {
                algorithm: Algorithm::Lossless(Path::new("/dev/null/missing.dll")),
                ..options
            };
            assert!(matches!(
                backend::attach(&attach, missing),
                Err(Status::ERROR_UNKNOWN)
            ));
            println!("framegen-vulkan: missing DLL rejected");
        }
        let screen = packed.then(|| image(Usage::TRANSFER_SRC));
        if let Some(screen) = screen {
            SCREEN.set(screen).unwrap();
            PIPELINE.set(device.fp_v1_0().cmd_pipeline_barrier).unwrap();
            attach.device_proc = offscreen_proc;
        }
        let run =
            |exchange: &mut Exchange<'_>, attach: &Attach, book: bool| -> Result<usize, Status> {
                let mut context = backend::attach_direct(attach, options, screen.as_slice())?;
                assert_eq!(context.supports_direct(), packed);
                let binaries = vk::SemaphoreCreateInfo::default();
                let first = if book {
                    Some(backend::DirectOutput {
                        index: 0,
                        acquire: device.create_semaphore(&binaries, None)?,
                        signal: device.create_semaphore(&binaries, None)?,
                    })
                } else {
                    None
                };
                let mut outputs = 0;
                for (i, count) in [1, 2, 3, 4, 4, 4].into_iter().enumerate() {
                    let color = color(encoding, i);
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
                        // Alternate booked G1 with an unavailable image on the
                        // same context, including batches with later outputs.
                        let booked = first.filter(|_| generation && i % 2 == 0);
                        if let Some(target) = booked {
                            let signal = [target.acquire];
                            let submit = vk::SubmitInfo::default().signal_semaphores(&signal);
                            device.queue_submit(queue, &[submit], vk::Fence::null())?;
                        }
                        let release =
                            context.schedule_direct(queue, plan, set as u32, booked, None, None)?;
                        if let Some(target) = booked {
                            let wait = [target.signal];
                            let submit = vk::SubmitInfo::default()
                                .wait_semaphores(&wait)
                                .wait_dst_stage_mask(&[Stage::ALL_COMMANDS]);
                            device.queue_submit(queue, &[submit], vk::Fence::null())?;
                        }
                        exchange.complete(release);
                        assert!(context.ready()?);
                        if generation {
                            let start = set * CAPACITY;
                            let mut outputs_in_set =
                                attach.destinations[start..start + count].to_vec();
                            if booked.is_some() {
                                outputs_in_set[0] = screen.unwrap();
                            }
                            exchange.check(&outputs_in_set, release, color);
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
                context.close();
                if let Some(target) = first {
                    device.destroy_semaphore(target.acquire, None);
                    device.destroy_semaphore(target.signal, None);
                }
                Ok(outputs)
            };
        let mut outputs = run(&mut exchange, &attach, false)?;
        if packed {
            let reference = std::mem::take(exchange.packed.as_mut().unwrap());
            assert_eq!(reference.len(), outputs * bytes);
            device.destroy_semaphore(exchange.timeline, None);
            attach.timeline = device.create_semaphore(
                &vk::SemaphoreCreateInfo::default().push_next(&mut kind),
                None,
            )?;
            exchange.timeline = attach.timeline;
            let repeated = run(&mut exchange, &attach, true)?;
            assert_eq!(repeated, outputs);
            let actual = exchange.packed.as_ref().unwrap();
            assert_eq!(actual.len(), reference.len());
            assert_eq!(
                actual.iter().zip(reference).position(|(&a, b)| a != b),
                None,
                "direct versus private HDR10 byte mismatch"
            );
            assert!(PRESENTS.load(Ordering::Relaxed) > 0);
            outputs += repeated;
        }
        if let Some(stats) = &mut exchange.lossless {
            assert_eq!(stats.reference.len(), outputs * PIXELS);
            println!(
                "framegen-vulkan: {case} absolute RGBA error max={:?} mean={:.6?} worst_frame_mean={:.6?} peak_at(frame,x,y)={:?} interior_max={:?} interior_mean={:.6?} outliers_gt_{OUTLIER} border={} interior={} worst_frame_border={} max_inset={}",
                stats.peak, stats.mean(), stats.worst_mean, stats.peak_at, stats.interior_peak,
                stats.interior_mean(), stats.border_outliers, stats.interior_outliers,
                stats.worst_border, stats.max_outlier_inset,
            );
            stats.replay = Some(0);
            // The first context is closed and all transfers are idle. New
            // provider history starts on a fresh timeline at zero.
            device.destroy_semaphore(exchange.timeline, None);
            attach.timeline = device.create_semaphore(
                &vk::SemaphoreCreateInfo::default().push_next(&mut kind),
                None,
            )?;
            exchange.timeline = attach.timeline;
            let repeated = run(&mut exchange, &attach, false)?;
            let stats = exchange.lossless.as_ref().unwrap();
            assert_eq!(repeated, outputs);
            assert_eq!(stats.replay, Some(stats.reference.len()));
            println!(
                "framegen-vulkan: {case} repeat matched {} pixels",
                stats.reference.len()
            );
            assert!(
                stats.within_limits(),
                "Lossless color error exceeded limits"
            );
            outputs += repeated;
        }
        device.unmap_memory(readback);
        device.destroy_buffer(buffer, None);
        device.free_memory(readback, None);
        for (image, memory) in images {
            device.destroy_image(image, None);
            device.free_memory(memory, None);
        }
        device.destroy_semaphore(exchange.timeline, None);
        device.destroy_command_pool(pool, None);
        device.destroy_device(None);
        instance.destroy_instance(None);
        println!(
            "framegen-vulkan: attached probe passed, {outputs} generated outputs, {} pixels, case={case}",
            outputs * PIXELS
        );
    }
    Ok(())
}
