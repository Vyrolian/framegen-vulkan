// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! Controlled Xlib transfer client for the explicit Rust layer. Run only
//! inside the separate headless server started by test-layer-probe.sh.
#[path = "private-probe/live.rs"]
mod live;
#[path = "private-probe/passes.rs"]
mod passes;
#[path = "private-probe/replace.rs"]
mod replace;

use ash::{
    ext, khr,
    vk::{self, ImageLayout as Layout, Result as Status},
    Entry,
};
use std::{
    ffi::{c_char, c_int, c_uint, c_ulong},
    process::ExitCode,
    ptr, slice,
    time::Instant,
};

type Result<T> = std::result::Result<T, Status>;
const FRAMES: usize = 24;
const TIMEOUT: u64 = 2_000_000_000;
const INVALID: Status = Status::ERROR_VALIDATION_FAILED_EXT;

#[link(name = "X11")]
extern "C" {
    fn XInitThreads() -> c_int;
    fn XOpenDisplay(name: *const c_char) -> *mut vk::Display;
    fn XDefaultRootWindow(display: *mut vk::Display) -> vk::Window;
    fn XCreateSimpleWindow(
        display: *mut vk::Display,
        parent: vk::Window,
        x: c_int,
        y: c_int,
        width: c_uint,
        height: c_uint,
        border: c_uint,
        border_color: c_ulong,
        background: c_ulong,
    ) -> vk::Window;
    fn XMapWindow(display: *mut vk::Display, window: vk::Window) -> c_int;
    fn XSync(display: *mut vk::Display, discard: c_int) -> c_int;
    fn XDestroyWindow(display: *mut vk::Display, window: vk::Window) -> c_int;
    fn XCloseDisplay(display: *mut vk::Display) -> c_int;
}

struct Client {
    device: ash::Device,
    swaps: khr::swapchain::Device,
    maintenance: ext::swapchain_maintenance1::Device,
    queue: vk::Queue,
    family: u32,
    generate: bool,
    legacy: bool,
    continuous: bool,
    passes: Option<khr::create_renderpass2::Device>,
}

#[derive(Clone, Copy, PartialEq)]
enum Cycle {
    Normal,
    Interrupted,
    DeferredFailure(Status),
    BatchFailure,
    GenerationFailure,
    Suboptimal,
    Ahead,
}

enum Source<'a> {
    Fixed(usize),
    Editing(&'a mut live::Script),
    Stable,
}

impl Client {
    unsafe fn new(
        instance: &ash::Instance,
        physical: vk::PhysicalDevice,
        family: u32,
        replacement: bool,
        provision: bool,
        legacy: bool,
    ) -> Result<Self> {
        let generate = std::env::var("FGVK_RUST_PROBE_GENERATE").as_deref() == Ok("1");
        let render = std::env::var("FGVK_RUST_PROBE_FAULT").as_deref() == Ok("generated-pass");
        let mut extensions = vec![khr::swapchain::NAME.as_ptr()];
        if !provision {
            extensions.push(ext::swapchain_maintenance1::NAME.as_ptr());
        }
        if !provision && (generate || replacement) {
            extensions.push(khr::timeline_semaphore::NAME.as_ptr());
        }
        if replacement {
            extensions.extend([
                khr::present_id::NAME.as_ptr(),
                khr::present_wait::NAME.as_ptr(),
            ]);
        }
        if render {
            extensions.push(khr::create_renderpass2::NAME.as_ptr());
        }
        let mut imageless =
            vk::PhysicalDeviceImagelessFramebufferFeatures::default().imageless_framebuffer(true);
        let queues = [vk::DeviceQueueCreateInfo::default()
            .queue_family_index(family)
            .queue_priorities(&[1.0])];
        let mut maintenance = vk::PhysicalDeviceSwapchainMaintenance1FeaturesEXT::default()
            .swapchain_maintenance1(true);
        let mut sync = vk::PhysicalDeviceSynchronization2Features::default().synchronization2(true);
        let mut ids = vk::PhysicalDevicePresentIdFeaturesKHR::default().present_id(true);
        let mut waits = vk::PhysicalDevicePresentWaitFeaturesKHR::default().present_wait(true);
        let features =
            vk::PhysicalDeviceFeatures::default().shader_storage_image_extended_formats(true);
        let mut info = vk::DeviceCreateInfo::default()
            .queue_create_infos(&queues)
            .enabled_extension_names(&extensions);
        if !provision {
            info = info.push_next(&mut maintenance);
        }
        if !legacy {
            info = info.push_next(&mut sync);
        }
        if replacement {
            info = info.push_next(&mut ids).push_next(&mut waits);
        } else if generate {
            info = info.enabled_features(&features);
        }
        if render {
            info = info.push_next(&mut imageless);
        }
        // SAFETY: the selected family supports presentation and graphics.
        unsafe {
            let device = instance.create_device(physical, &info, None)?;
            Ok(Self {
                generate,
                legacy,
                passes: render.then(|| khr::create_renderpass2::Device::new(instance, &device)),
                continuous: matches!(
                    std::env::var("FGVK_RUST_PROBE_FAULT").as_deref(),
                    Ok("generated-stream"
                        | "generated-overlap"
                        | "generated-overlap-dll"
                        | "generated-live"
                        | "generated-backend"
                        | "generated-partial"
                        | "generated-recovery"
                        | "generated-shared")
                ),
                swaps: khr::swapchain::Device::new(instance, &device),
                maintenance: ext::swapchain_maintenance1::Device::new(instance, &device),
                queue: device.get_device_queue(family, 0),
                family,
                device,
            })
        }
    }

    fn color(&self, turn: usize) -> vk::ClearColorValue {
        let turn = if self.continuous {
            5
        } else if self.generate {
            turn / 2
        } else {
            turn
        };
        vk::ClearColorValue {
            float32: [
                (turn % 2) as f32,
                ((turn / 2) % 2) as f32,
                (turn * 10) as f32 / 255.0,
                1.0,
            ],
        }
    }

    fn paint(
        &self,
        cmd: vk::CommandBuffer,
        image: vk::Image,
        turn: usize,
        initial: bool,
    ) -> Result<()> {
        let range = vk::ImageSubresourceRange::default()
            .aspect_mask(vk::ImageAspectFlags::COLOR)
            .level_count(1)
            .layer_count(1);
        let change = |old, new, before| {
            let access = vk::AccessFlags::TRANSFER_WRITE;
            let src = if before {
                vk::AccessFlags::empty()
            } else {
                access
            };
            let dst = if before {
                access
            } else {
                vk::AccessFlags::empty()
            };
            // SAFETY: one complete acquired image and a primary recording command.
            unsafe {
                if self.legacy || turn.is_multiple_of(2) {
                    let barrier = vk::ImageMemoryBarrier::default()
                        .old_layout(old)
                        .new_layout(new)
                        .image(image)
                        .subresource_range(range)
                        .src_access_mask(src)
                        .dst_access_mask(dst)
                        .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                        .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED);
                    self.device.cmd_pipeline_barrier(
                        cmd,
                        vk::PipelineStageFlags::ALL_COMMANDS,
                        vk::PipelineStageFlags::ALL_COMMANDS,
                        vk::DependencyFlags::empty(),
                        &[],
                        &[],
                        &[barrier],
                    );
                } else {
                    let barriers = [vk::ImageMemoryBarrier2::default()
                        .old_layout(old)
                        .new_layout(new)
                        .image(image)
                        .subresource_range(range)
                        .src_access_mask(vk::AccessFlags2::from_raw(u64::from(src.as_raw())))
                        .dst_access_mask(vk::AccessFlags2::from_raw(u64::from(dst.as_raw())))
                        .src_stage_mask(vk::PipelineStageFlags2::ALL_COMMANDS)
                        .dst_stage_mask(vk::PipelineStageFlags2::ALL_COMMANDS)
                        .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                        .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)];
                    self.device.cmd_pipeline_barrier2(
                        cmd,
                        &vk::DependencyInfo::default().image_memory_barriers(&barriers),
                    );
                }
            }
        };
        // SAFETY: each frame owns a fresh command buffer until the final drain.
        unsafe {
            self.device
                .begin_command_buffer(cmd, &vk::CommandBufferBeginInfo::default())?;
            change(
                if initial {
                    Layout::UNDEFINED
                } else {
                    Layout::PRESENT_SRC_KHR
                },
                Layout::TRANSFER_DST_OPTIMAL,
                true,
            );
            let clear = self.color(turn);
            self.device.cmd_clear_color_image(
                cmd,
                image,
                Layout::TRANSFER_DST_OPTIMAL,
                &clear,
                &[range],
            );
            change(Layout::TRANSFER_DST_OPTIMAL, Layout::PRESENT_SRC_KHR, false);
            self.device.end_command_buffer(cmd)
        }
    }

    fn cycle(
        &self,
        info: &vk::SwapchainCreateInfoKHR<'_>,
        cycle: Cycle,
        mut source: Source<'_>,
    ) -> Result<()> {
        let d = &self.device;
        // SAFETY: this process owns all handles. On an error it terminates the
        // isolated client without guessing which submissions completed.
        unsafe {
            // Pass creation deliberately precedes the first swapchain.
            let mut pass_set = self
                .passes
                .as_ref()
                .map(|khr| passes::Passes::new(d, khr, info))
                .transpose()?;
            let handle = self.swaps.create_swapchain(info, None)?;
            let images = self.swaps.get_swapchain_images(handle)?;
            let mut count = 1;
            if let Some(passes) = &mut pass_set {
                passes.bind(&images)?;
            }
            let mut prefix = vk::Image::null();
            let got = (self.swaps.fp().get_swapchain_images_khr)(
                d.handle(),
                handle,
                &mut count,
                &mut prefix,
            );
            if images.len() != info.min_image_count as usize
                || got != Status::INCOMPLETE
                || count != 1
                || images.first() != Some(&prefix)
            {
                return Err(INVALID);
            }
            let fence = d.create_fence(&vk::FenceCreateInfo::default(), None)?;
            let (released, _) =
                self.swaps
                    .acquire_next_image(handle, TIMEOUT, vk::Semaphore::null(), fence)?;
            d.wait_for_fences(&[fence], true, TIMEOUT)?;
            self.maintenance.release_swapchain_images(
                &vk::ReleaseSwapchainImagesInfoEXT::default()
                    .swapchain(handle)
                    .image_indices(&[released]),
            )?;
            d.destroy_fence(fence, None);
            let pool = d.create_command_pool(
                &vk::CommandPoolCreateInfo::default().queue_family_index(self.family),
                None,
            )?;
            let commands = d.allocate_command_buffers(
                &vk::CommandBufferAllocateInfo::default()
                    .command_pool(pool)
                    .command_buffer_count(FRAMES as u32),
            )?;
            let mut semaphores = Vec::new();
            let mut seen = vec![false; images.len()];
            let mut render = |turn: usize| -> Result<(u32, vk::Semaphore)> {
                let command = commands[turn];
                let acquired = d.create_semaphore(&vk::SemaphoreCreateInfo::default(), None)?;
                let rendered = d.create_semaphore(&vk::SemaphoreCreateInfo::default(), None)?;
                semaphores.extend([acquired, rendered]);
                let (index, suboptimal) = if turn.is_multiple_of(2) {
                    self.swaps
                        .acquire_next_image(handle, TIMEOUT, acquired, vk::Fence::null())?
                } else {
                    self.swaps.acquire_next_image2(
                        &vk::AcquireNextImageInfoKHR::default()
                            .swapchain(handle)
                            .timeout(TIMEOUT)
                            .semaphore(acquired)
                            .device_mask(1),
                    )?
                };
                // Real WSI can independently report suboptimal on any frame.
                if cycle == Cycle::Suboptimal && turn == 4 && !suboptimal {
                    eprintln!("framegen-vulkan: unexpected acquire feedback frame={turn} suboptimal={suboptimal}");
                    return Err(INVALID);
                }
                let i = index as usize;
                if i != (released as usize + 1 + turn) % images.len() {
                    return Err(INVALID);
                }
                if let Some(passes) = &mut pass_set {
                    passes.paint(command, i, turn, self.color(turn))?;
                } else {
                    self.paint(command, images[i], turn, !seen[i])?;
                }
                seen[i] = true;
                let submit = vk::SubmitInfo::default()
                    .wait_semaphores(slice::from_ref(&acquired))
                    .wait_dst_stage_mask(&[vk::PipelineStageFlags::ALL_COMMANDS])
                    .command_buffers(slice::from_ref(&command))
                    .signal_semaphores(slice::from_ref(&rendered));
                d.queue_submit(self.queue, &[submit], vk::Fence::null())?;
                Ok((index, rendered))
            };
            let mut ahead = None;
            let mut group = 0;
            let mut complete = 0u64;
            let mut first = None;
            let idle_turn = match cycle {
                Cycle::BatchFailure => 5,
                Cycle::GenerationFailure => 1,
                _ => 3,
            };
            for turn in 0..FRAMES {
                if let Source::Editing(script) = &mut source {
                    script.before_frame(turn)?;
                }
                let (index, rendered) = match ahead.take() {
                    Some(frame) => frame,
                    None => render(turn)?,
                };
                // Submit the next source before the worker can report the
                // interruption. No scheduling or GPU speed assumption.
                if cycle == Cycle::Ahead && turn == 3 {
                    ahead = Some(render(turn + 1)?);
                }
                let mut result = [Status::ERROR_UNKNOWN];
                let present = vk::PresentInfoKHR::default()
                    .swapchains(slice::from_ref(&handle))
                    .image_indices(slice::from_ref(&index))
                    .wait_semaphores(slice::from_ref(&rendered))
                    .results(&mut result);
                group += 1;
                let interval = match &source {
                    Source::Editing(_) => None,
                    Source::Stable => Some(1_000_000_000 / live::FINAL_CAP),
                    Source::Fixed(batch) => {
                        let boundary = if self.continuous {
                            turn > 0
                        } else if self.generate {
                            turn % 2 == 1
                        } else {
                            group == *batch
                        };
                        boundary.then_some(*batch as u64 * 1_000_000_000 / 60)
                    }
                };
                if interval.is_some() && first.is_none() {
                    first = Some(Instant::now());
                }
                let outcome = self.swaps.queue_present(self.queue, &present);
                if let Some(interval) = interval {
                    let required = complete * interval;
                    if first.unwrap().elapsed().as_nanos() < u128::from(required) {
                        eprintln!("framegen-vulkan: early source return at frame {turn}");
                        return Err(INVALID);
                    }
                    complete += 1;
                    group = 0;
                }
                if (cycle == Cycle::Interrupted && turn == 3)
                    || (cycle == Cycle::Ahead && turn == 4)
                {
                    if outcome != Err(Status::ERROR_OUT_OF_DATE_KHR)
                        || result != [Status::ERROR_OUT_OF_DATE_KHR]
                    {
                        return Err(INVALID);
                    }
                    break;
                }
                let suboptimal = outcome?;
                if result
                    != [if suboptimal {
                        Status::SUBOPTIMAL_KHR
                    } else {
                        Status::SUCCESS
                    }]
                {
                    return Err(INVALID);
                }
                if turn == idle_turn && cycle != Cycle::Ahead {
                    group = 0;
                    d.queue_wait_idle(self.queue)?;
                    let expected = match cycle {
                        Cycle::DeferredFailure(error) => error,
                        Cycle::BatchFailure | Cycle::GenerationFailure => {
                            Status::ERROR_OUT_OF_DATE_KHR
                        }
                        _ => continue,
                    };
                    let fence = d.create_fence(&vk::FenceCreateInfo::default(), None)?;
                    let next = self.swaps.acquire_next_image(
                        handle,
                        TIMEOUT,
                        vk::Semaphore::null(),
                        fence,
                    );
                    if next != Err(expected) {
                        eprintln!("framegen-vulkan: unexpected deferred acquire result {next:?}");
                        return Err(INVALID);
                    }
                    d.destroy_fence(fence, None);
                    println!("framegen-vulkan: deferred failure reached acquire");
                    break;
                }
            }
            d.device_wait_idle()?;
            for semaphore in semaphores {
                d.destroy_semaphore(semaphore, None)
            }
            d.destroy_command_pool(pool, None);
            if let Some(passes) = pass_set {
                passes.destroy();
            }
            self.swaps.destroy_swapchain(handle, None);
            let frames = match cycle {
                Cycle::Normal | Cycle::Suboptimal => FRAMES,
                Cycle::Interrupted => 3,
                Cycle::BatchFailure => 6,
                Cycle::GenerationFailure => 2,
                Cycle::DeferredFailure(_) | Cycle::Ahead => 4,
            };
            println!(
                "framegen-vulkan: client private frames={frames} released=1 images={}",
                images.len()
            );
            Ok(())
        }
    }
}

fn run(replacement: bool) -> Result<()> {
    let mut script = live::Script::start()?;
    let entry = Entry::linked();
    let legacy = replacement && std::env::var("FGVK_RUST_PROBE_VULKAN12").as_deref() == Ok("1");
    if legacy {
        println!("framegen-vulkan: client requests Vulkan 1.2 without synchronization2");
    }
    let app = vk::ApplicationInfo::default()
        .application_name(if replacement {
            c"fgvk-replacement"
        } else {
            c"fgvk-private-probe"
        })
        .api_version(if legacy {
            vk::API_VERSION_1_2
        } else {
            vk::API_VERSION_1_3
        });
    let modes = std::env::var("FGVK_RUST_PROBE_MODES").as_deref() == Ok("1");
    let provision = replacement && !modes;
    let mut names = vec![
        khr::surface::NAME.as_ptr(),
        khr::xlib_surface::NAME.as_ptr(),
    ];
    if provision {
        println!("framegen-vulkan: client requests no maintenance or timeline extensions");
    } else {
        names.extend([
            khr::get_surface_capabilities2::NAME.as_ptr(),
            ext::surface_maintenance1::NAME.as_ptr(),
        ]);
    }
    let info = vk::InstanceCreateInfo::default()
        .application_info(&app)
        .enabled_extension_names(&names);
    // SAFETY: initialize threaded Xlib before opening the display. Keep it
    // alive until the swapchains, device and surface have been destroyed.
    unsafe {
        if XInitThreads() == 0 {
            return Err(Status::ERROR_INITIALIZATION_FAILED);
        }
        let display = XOpenDisplay(ptr::null());
        if display.is_null() {
            return Err(Status::ERROR_INITIALIZATION_FAILED);
        }
        let measure = matches!(
            std::env::var("FGVK_RUST_PROBE_FAULT").as_deref(),
            Ok("generated-overlap" | "generated-overlap-dll")
        );
        let window = XCreateSimpleWindow(
            display,
            XDefaultRootWindow(display),
            0,
            0,
            if measure { 1280 } else { 320 },
            if measure { 720 } else { 180 },
            0,
            0,
            0,
        );
        XMapWindow(display, window);
        XSync(display, 0);
        let instance = entry.create_instance(&info, None)?;
        let surfaces = khr::surface::Instance::new(&entry, &instance);
        let surface = khr::xlib_surface::Instance::new(&entry, &instance).create_xlib_surface(
            &vk::XlibSurfaceCreateInfoKHR::default()
                .dpy(display)
                .window(window),
            None,
        )?;
        let physical = instance
            .enumerate_physical_devices()?
            .into_iter()
            .next()
            .ok_or(INVALID)?;
        let family = instance
            .get_physical_device_queue_family_properties(physical)
            .iter()
            .position(|f| f.queue_flags.contains(vk::QueueFlags::GRAPHICS))
            .ok_or(INVALID)? as u32;
        if !surfaces.get_physical_device_surface_support(physical, family, surface)? {
            return Err(INVALID);
        }
        let caps = surfaces.get_physical_device_surface_capabilities(physical, surface)?;
        let pair = surfaces
            .get_physical_device_surface_formats(physical, surface)?
            .into_iter()
            .find(|f| {
                matches!(
                    f.format,
                    vk::Format::B8G8R8A8_UNORM | vk::Format::R8G8B8A8_UNORM
                ) && f.color_space == vk::ColorSpaceKHR::SRGB_NONLINEAR
            })
            .ok_or(INVALID)?;
        let mut usage = vk::ImageUsageFlags::TRANSFER_DST;
        if std::env::var("FGVK_RUST_PROBE_FAULT").as_deref() == Ok("generated-pass") {
            usage = vk::ImageUsageFlags::COLOR_ATTACHMENT;
        }
        let alpha = vk::CompositeAlphaFlagsKHR::OPAQUE;
        if !caps.supported_usage_flags.contains(usage)
            || !caps.supported_composite_alpha.contains(alpha)
        {
            return Err(Status::ERROR_FEATURE_NOT_PRESENT);
        }
        let client = Client::new(&instance, physical, family, replacement, provision, legacy)?;
        let batch = match std::env::var("FGVK_RUST_PROBE_BATCH") {
            Ok(value) => value
                .parse::<usize>()
                .ok()
                .filter(|n| (2..=5).contains(n))
                .ok_or(INVALID)?,
            Err(_) => 0,
        };
        let count = caps
            .min_image_count
            .max(2)
            .max(if client.generate { 0 } else { batch as u32 });
        if caps.max_image_count != 0 && count > caps.max_image_count {
            return Err(Status::ERROR_FEATURE_NOT_PRESENT);
        }
        let info = vk::SwapchainCreateInfoKHR::default()
            .surface(surface)
            .min_image_count(count)
            .image_format(pair.format)
            .image_color_space(pair.color_space)
            .image_extent(caps.current_extent)
            .image_array_layers(1)
            .image_usage(usage)
            .pre_transform(caps.current_transform)
            .composite_alpha(alpha)
            .present_mode(vk::PresentModeKHR::FIFO)
            .clipped(true);
        let cycle = match std::env::var("FGVK_RUST_PROBE_FAULT").as_deref() {
            Ok("acquired" | "copied") => Cycle::Interrupted,
            Ok("cancelled" | "enqueued") => Cycle::DeferredFailure(Status::ERROR_OUT_OF_DATE_KHR),
            Ok("drain") => Cycle::DeferredFailure(Status::ERROR_OUT_OF_DEVICE_MEMORY),
            Ok("suboptimal") => Cycle::Suboptimal,
            Ok("ahead") => Cycle::Ahead,
            Ok("batch-failure") => Cycle::BatchFailure,
            Ok("generated-failure") => Cycle::GenerationFailure,
            _ => Cycle::Normal,
        };
        let readback = usage | vk::ImageUsageFlags::TRANSFER_SRC;
        if !replacement && !caps.supported_usage_flags.contains(readback) {
            return Err(Status::ERROR_FEATURE_NOT_PRESENT);
        }
        let checked = info.image_usage(readback);
        if replacement {
            let wait = khr::present_wait::Device::new(&instance, &client.device);
            if modes {
                let (modes, minimum) = replace::compatible(&entry, &instance, physical, surface)?;
                let mut declaration =
                    vk::SwapchainPresentModesCreateInfoEXT::default().present_modes(&modes);
                let create = info
                    .min_image_count(minimum.max(count))
                    .push_next(&mut declaration);
                client.replace(&wait, &create, Some(modes))?;
            } else {
                client.replace(&wait, &info, None)?;
            }
        } else if std::env::var("FGVK_RUST_PROBE_FAULT").as_deref() == Ok("generated-overlap-dll") {
            for _ in 0..2 {
                client.cycle(&info, Cycle::Normal, Source::Stable)?;
            }
        } else if matches!(
            std::env::var("FGVK_RUST_PROBE_FAULT").as_deref(),
            Ok("generated-recovery"
                | "generated-shared"
                | "generated-backend"
                | "generated-partial")
        ) {
            for _ in 0..2 {
                client.cycle(&checked, Cycle::Normal, Source::Stable)?;
            }
        } else if let Some(script) = script.as_mut() {
            client.cycle(&checked, Cycle::Normal, Source::Editing(script))?;
            client.cycle(&checked, Cycle::Normal, Source::Stable)?;
            println!("framegen-vulkan: live profile probe complete");
        } else {
            client.cycle(
                if matches!(cycle, Cycle::Normal | Cycle::Suboptimal)
                    && std::env::var("FGVK_RUST_PROBE_FAULT").as_deref() != Ok("generated-reject")
                {
                    &info
                } else {
                    &checked
                },
                cycle,
                Source::Fixed(batch),
            )?;
            client.cycle(&checked, Cycle::Normal, Source::Fixed(batch))?;
        }
        client.device.destroy_device(None);
        surfaces.destroy_surface(surface, None);
        instance.destroy_instance(None);
        XDestroyWindow(display, window);
        XCloseDisplay(display);
        Ok(())
    }
}

fn main() -> ExitCode {
    let replacement = std::env::var_os("FGVK_RUST_CLIENT")
        .is_some_and(|path| std::env::current_exe().is_ok_and(|exe| exe.as_os_str() == path));
    if (!replacement && std::env::var("FGVK_RUST_PROBE_PRIVATE").as_deref() != Ok("1"))
        || std::env::args().len() != 2
        || std::env::var("DISPLAY").is_err()
        || std::env::var("DISPLAY").ok() == std::env::args().nth(1)
    {
        eprintln!("framegen-vulkan: private probe requires an isolated test display");
        return ExitCode::FAILURE;
    }
    match run(replacement) {
        Ok(()) => ExitCode::SUCCESS,
        Err(status) => {
            eprintln!("framegen-vulkan: private probe failed {status:?}");
            ExitCode::FAILURE
        }
    }
}
