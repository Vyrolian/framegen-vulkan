// SPDX-License-Identifier: GPL-3.0-only
//! Hardware experiment. Run in an isolated Wayland session without the
//! implicit layer. The production Sleet backend renders on the output device.
#[path = "isolated-direct/device.rs"]
mod device;
#[path = "isolated-direct/display.rs"]
mod display;
#[path = "isolated-direct/share.rs"]
mod share;
#[path = "isolated-direct/window.rs"]
mod window;
use ash::{khr, vk};
use device::Gpu;
use display::{Readback, Screen};
use fgvk_backend::{flow, DirectOutput, Encoding, Exchange};
use share::Source;
use std::time::{Duration, Instant};
use window::Window;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const FORMAT: vk::Format = vk::Format::R8G8B8A8_UNORM;
const RANGE: vk::ImageSubresourceRange = vk::ImageSubresourceRange {
    aspect_mask: vk::ImageAspectFlags::COLOR,
    base_mip_level: 0,
    level_count: 1,
    base_array_layer: 0,
    layer_count: 1,
};
const DEPTH: usize = 3;
const BUDGET: u64 = 3_000_000_000;

struct Slot {
    draw: vk::CommandBuffer,
    draw_done: vk::Fence,
    take: vk::CommandBuffer,
    generated: vk::CommandBuffer,
    real: vk::CommandBuffer,
    acquire_g: vk::Semaphore,
    acquire_r: vk::Semaphore,
    rendered: vk::Semaphore,
    done: vk::Fence,
}

impl Slot {
    fn new(game: &mut Gpu, out: &mut Gpu) -> Result<Self> {
        // SAFETY: each fence stays on the device recording its command.
        unsafe {
            Ok(Self {
                draw: game.command()?,
                draw_done: game.handles.fence(&game.d)?,
                take: out.command()?,
                generated: out.command()?,
                real: out.command()?,
                acquire_g: out.handles.semaphore(&out.d)?,
                acquire_r: out.handles.semaphore(&out.d)?,
                rendered: out.handles.semaphore(&out.d)?,
                done: out.handles.fence(&out.d)?,
            })
        }
    }

    fn recycle(&self, out: &Gpu) -> Result<()> {
        // SAFETY: the display fence covers both the input wait and the last
        // read. Presentation uses its own semaphore per swapchain image.
        unsafe {
            out.d.wait_for_fences(&[self.done], true, BUDGET)?;
            out.d.reset_fences(&[self.done])?;
        }
        Ok(())
    }

    fn draw(&self, game: &Gpu, source: &Source, i: usize, load: u32) -> Result<()> {
        if i >= DEPTH {
            // SAFETY: this slot was submitted on the game device DEPTH frames ago.
            unsafe {
                game.d.wait_for_fences(&[self.draw_done], true, BUDGET)?;
                game.d.reset_fences(&[self.draw_done])?;
            }
        }
        let c = self.draw;
        game.start(c)?;
        let h = &source.game;
        h.transfer(game, c, false, i < 2);
        // Vary the load on the graphics queue without changing the last
        // colour or doing any more work on the output queue.
        for n in 0..load {
            let fill = vk::ClearColorValue {
                float32: [0.456, n as f32 * 0.001, 0.12, 1.],
            };
            let write = vk::AccessFlags::TRANSFER_WRITE;
            let barrier = vk::MemoryBarrier::default()
                .src_access_mask(write)
                .dst_access_mask(write);
            // SAFETY: the source belongs to the graphics family in GENERAL.
            unsafe {
                game.d
                    .cmd_clear_color_image(c, h.image, vk::ImageLayout::GENERAL, &fill, &[RANGE]);
                game.d.cmd_pipeline_barrier(
                    c,
                    vk::PipelineStageFlags::TRANSFER,
                    vk::PipelineStageFlags::TRANSFER,
                    vk::DependencyFlags::empty(),
                    &[barrier],
                    &[],
                    &[],
                );
            }
        }
        // A deterministic colour ramp makes a stale source observable.
        let color = vk::ClearColorValue {
            float32: [((i * 7 + 17) % 241) as f32 / 255., 0.33, 0.65, 1.],
        };
        // SAFETY: the return wait precedes all commands reusing a source.
        unsafe {
            game.d
                .cmd_clear_color_image(c, h.image, vk::ImageLayout::GENERAL, &color, &[RANGE]);
        }
        h.transfer(game, c, true, false);
        let back = [h.returned];
        game.submit(
            c,
            if i < 2 { &[] } else { &back },
            &[h.ready],
            &[],
            self.draw_done,
        )
    }
}

struct Trial {
    load: u32,
    free_running: bool,
    game: Gpu,
    out: Gpu,
    sources: [Source; 2],
    screen: Screen,
    slots: Vec<Slot>,
    timeline: vk::Semaphore,
    private: vk::Image,
    verify: Option<[Readback; 2]>,
}

impl Trial {
    fn model(&self, half: bool, direct: bool) -> Result<fgvk_backend::Context> {
        let dest = [self.private];
        let exchange = Exchange {
            device: &self.out.d,
            memory: &self.out.memory,
            set_data: None,
            family: self.out.family,
            sources: [self.sources[0].output.image, self.sources[1].output.image],
            outputs: 1,
            destinations: &dest,
            converted: &[],
            timeline: self.timeline,
            extent: self.screen.extent,
            encoding: Encoding::Sdr8,
            cache: None,
        };
        let model = flow::Model {
            fast: true,
            split: false,
            support: flow::Support {
                lanes: flow::Lanes::Required,
                matrices: half,
                wide: true,
            },
        };
        let screens = if direct {
            self.screen.images.as_slice()
        } else {
            &[]
        };
        let plan = flow::prepare_direct(&exchange, model, half, screens, None, false)?;
        // SAFETY: output device owns every descriptor and the two imported
        // views. The game never sees a lower image, its acquire or its signal.
        Ok(unsafe { plan.open(&exchange)? })
    }

    fn run(
        &self,
        window: &mut Window,
        frames: usize,
        step: Duration,
        half: bool,
        direct: bool,
    ) -> Result<Vec<Vec<u8>>> {
        let mut model = self.model(half, direct)?;
        if direct && !model.supports_direct() {
            return Err("Sleet did not accept direct targets".into());
        }
        let mut history = Vec::new();
        let mut point = 0;
        let start = Instant::now();
        let mut due = start;
        self.slots[0].draw(&self.game, &self.sources[0], 0, self.load)?;
        let mut submitted = 0;
        let mut first = None;
        for i in 0..frames {
            let slot = &self.slots[i % DEPTH];
            let h = &self.sources[i % 2].output;
            let prev = &self.sources[1 - i % 2].output;
            self.out.start(slot.take)?;
            h.transfer(&self.out, slot.take, false, false);
            self.out.submit(
                slot.take,
                &[h.ready],
                &[self.timeline],
                &[point + 1],
                vk::Fence::null(),
            )?;

            let pair = i > 0;
            let check = self.verify.as_ref();
            let g = if pair {
                Some(self.screen.acquire(slot.acquire_g)?)
            } else {
                None
            };
            let fast = g.filter(|_| direct).map(|index| DirectOutput {
                index,
                acquire: slot.acquire_g,
                signal: if check.is_some() {
                    slot.rendered
                } else {
                    self.screen.ready[index]
                },
            });
            // SAFETY: all previous output reads are on this queue. The source
            // signal above follows the preceding context point. Acquire is
            // consumed exactly once, by Sleet or by the comparison copy.
            point = unsafe {
                model.schedule_direct(
                    self.out.queue,
                    if pair { &[0.5] } else { &[] },
                    0,
                    fast,
                    None,
                    None,
                )?
            };
            if let Some(index) = g.filter(|_| !direct || check.is_some()) {
                self.out.start(slot.generated)?;
                if !direct {
                    // The private image was written by Sleet on the same queue.
                    // Make that write visible to the reference copy.
                    let barrier = vk::MemoryBarrier::default()
                        .src_access_mask(vk::AccessFlags::MEMORY_WRITE)
                        .dst_access_mask(vk::AccessFlags::TRANSFER_READ);
                    // SAFETY: both operations use the output queue.
                    unsafe {
                        self.out.d.cmd_pipeline_barrier(
                            slot.generated,
                            vk::PipelineStageFlags::ALL_COMMANDS,
                            vk::PipelineStageFlags::TRANSFER,
                            vk::DependencyFlags::empty(),
                            &[barrier],
                            &[],
                            &[],
                        );
                    }
                    self.screen
                        .copy(&self.out, slot.generated, self.private, index);
                }
                if let Some([generated, _]) = check {
                    generated.record(&self.out, slot.generated, &self.screen, index);
                }
                let wait = if direct {
                    slot.rendered
                } else {
                    slot.acquire_g
                };
                self.out.submit(
                    slot.generated,
                    &[wait],
                    &[self.screen.ready[index]],
                    &[],
                    vk::Fence::null(),
                )?;
            }

            // Submit the real copy ahead. No work on the output device for
            // the next pair until both images have been handed back to WSI.
            let r = self.screen.acquire(slot.acquire_r)?;
            self.out.start(slot.real)?;
            self.screen.copy(&self.out, slot.real, h.image, r);
            if let Some([_, real]) = check {
                real.record(&self.out, slot.real, &self.screen, r);
            }
            if pair {
                prev.transfer(&self.out, slot.real, true, false);
            }
            let signals = [self.screen.ready[r], prev.returned];
            self.out.submit(
                slot.real,
                &[slot.acquire_r],
                &signals[..if pair { 2 } else { 1 }],
                &[],
                slot.done,
            )?;

            // Both configurations submit the next game frame here. Only
            // the isolated configuration has a separate residency list.
            if i + 1 < frames {
                let next = &self.slots[(i + 1) % DEPTH];
                if i + 1 >= DEPTH && check.is_none() {
                    next.recycle(&self.out)?;
                }
                next.draw(&self.game, &self.sources[(i + 1) % 2], i + 1, self.load)?;
            }
            if let Some([generated, real]) = check {
                slot.recycle(&self.out)?;
                if pair {
                    history.push(generated.pixels(&self.out)?);
                }
                let data = real.pixels(&self.out)?;
                let expected = ((i * 7 + 17) % 241) as u8;
                if !data
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .all(|p| p[0] == expected && p[3] == 255)
                {
                    return Err(format!("wrong source pixels at {i}").into());
                }
                history.push(data);
            }
            if pair && !self.free_running && check.is_none() {
                // The worker normally waits for G1. Keep a full interval
                // for the real frame if G1 arrived late. The free-running
                // control instead submits both against an external clock.
                let semaphores = [self.timeline];
                let values = [point];
                let wait = vk::SemaphoreWaitInfo::default()
                    .semaphores(&semaphores)
                    .values(&values);
                // SAFETY: this is the signal from the accepted Sleet submit.
                unsafe { self.out.d.wait_semaphores(&wait, BUDGET)? };
                due = due.max(Instant::now());
            }
            for index in g.into_iter().chain([r]) {
                let deadline = due;
                due += step;
                let now = Instant::now();
                if deadline > now {
                    std::thread::sleep(deadline - now);
                }
                window.before_present(submitted as usize)?;
                self.screen.present(self.out.queue, index)?;
                first.get_or_insert_with(Instant::now);
                println!(
                    "present {} {} {} {}",
                    submitted,
                    i,
                    usize::from(index != r),
                    start.elapsed().as_nanos()
                );
                submitted += 1;
            }
        }
        let elapsed = first.unwrap().elapsed().as_secs_f64();
        self.game.idle()?;
        self.out.idle()?;
        drop(model);
        let generated = frames - 1;
        let drawn = if direct { generated } else { 0 };
        let rate = (submitted - 1) as f64 / elapsed;
        eprintln!("framegen-vulkan: isolation frames={frames} direct={drawn} generated={generated} real={frames} calls_per_second={rate:.2}");
        Ok(history)
    }

    fn close(self) {
        // SAFETY: the normal exit drained both devices and dropped Sleet.
        unsafe {
            self.screen.wsi.destroy_swapchain(self.screen.handle, None);
            for src in self.sources {
                src.destroy(&self.game, &self.out);
            }
        }
        self.game.destroy();
        self.out.destroy();
    }
}

fn main() -> Result<()> {
    if std::env::var("FGVK_IN_SANDBOX").as_deref() != Ok("1") {
        return Err("only for an isolated Wayland test".into());
    }
    let args: Vec<_> = std::env::args().skip(1).collect();
    let verify = args.first().is_some_and(|x| x == "verify");
    let shared = args.iter().any(|a| a == "shared");
    let free_running = args.iter().any(|a| a == "free");
    let extent = if args.iter().any(|a| a == "qhd") {
        vk::Extent2D {
            width: 2560,
            height: 1440,
        }
    } else {
        vk::Extent2D {
            width: 1280,
            height: 720,
        }
    };
    let option = |key: &str| {
        args.iter()
            .find_map(|s| s.strip_prefix(key))
            .map(str::parse::<u32>)
            .transpose()
    };
    let load = option("load=")?.unwrap_or(0);
    let micros = option("slot=")?.unwrap_or(16667);
    if load > 64 || !(1000..=50000).contains(&micros) {
        return Err("load must be 0..64 and slot 1000..50000 us".into());
    }
    let frames = if verify { 8 } else { 120 };
    let step = if verify {
        Duration::ZERO
    } else {
        Duration::from_micros(micros.into())
    };
    let half = !args.iter().any(|a| a == "fp32");
    let entry = ash::Entry::linked();
    let app = vk::ApplicationInfo::default().api_version(vk::API_VERSION_1_3);
    let ext = [
        khr::surface::NAME.as_ptr(),
        khr::wayland_surface::NAME.as_ptr(),
    ];
    let info = vk::InstanceCreateInfo::default()
        .enabled_extension_names(&ext)
        .application_info(&app);
    // SAFETY: all pointer members remain live until creation returns.
    let instance = unsafe { entry.create_instance(&info, None)? };
    let surface = khr::surface::Instance::new(&entry, &instance);
    let mut window = Window::new(&entry, &instance)?;
    // SAFETY: private instance, surface and devices, no other callers.
    let (physical, gf, cf) = unsafe {
        let devices = instance.enumerate_physical_devices()?;
        let physical = *devices
            .iter()
            .find(|&&p| {
                let mut driver = vk::PhysicalDeviceDriverProperties::default();
                let mut props = vk::PhysicalDeviceProperties2::default().push_next(&mut driver);
                instance.get_physical_device_properties2(p, &mut props);
                driver.driver_id == vk::DriverId::MESA_RADV
            })
            .ok_or("no RADV device")?;
        let families = instance.get_physical_device_queue_family_properties(physical);
        let graphics = families
            .iter()
            .position(|f| f.queue_flags.contains(vk::QueueFlags::GRAPHICS))
            .ok_or("no graphics queue")?;
        let compute = families
            .iter()
            .enumerate()
            .find(|(i, f)| {
                f.queue_flags.contains(vk::QueueFlags::COMPUTE)
                    && !f.queue_flags.contains(vk::QueueFlags::GRAPHICS)
                    && surface.get_physical_device_surface_support(physical, *i as u32, window.vk)
                        == Ok(true)
            })
            .ok_or("no dedicated compute family advertising presentation")?
            .0;
        (physical, graphics as u32, compute as u32)
    };
    let mut reference = None;
    for &direct in if verify {
        &[false, true][..]
    } else {
        &[true][..]
    } {
        let mut out = Gpu::open(&instance, physical, cf, true, half, shared.then_some(gf))?;
        let mut game = if shared {
            out.graphics(&instance, physical, gf)?
        } else {
            Gpu::open(&instance, physical, gf, false, false, None)?
        };
        let screen = Screen::open(
            &instance, physical, &surface, window.vk, &mut out, extent, verify,
        )?;
        let sources = [
            Source::create(&game, &out, extent)?,
            Source::create(&game, &out, extent)?,
        ];
        let slots = (0..DEPTH)
            .map(|_| Slot::new(&mut game, &mut out))
            .collect::<Result<Vec<_>>>()?;
        let desc = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(FORMAT)
            .extent(extent.into())
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .usage(vk::ImageUsageFlags::STORAGE | vk::ImageUsageFlags::TRANSFER_SRC);
        // SAFETY: private images stay alive until context teardown.
        let (timeline, private) = unsafe {
            (
                out.handles.timeline(&out.d)?,
                out.handles.image(&out.d, &out.memory, &desc)?,
            )
        };
        let check = if verify {
            Some([
                Readback::new(&mut out, extent)?,
                Readback::new(&mut out, extent)?,
            ])
        } else {
            None
        };
        let trial = Trial {
            load,
            free_running,
            game,
            out,
            sources,
            screen,
            slots,
            timeline,
            private,
            verify: check,
        };
        let pixels = trial.run(&mut window, frames, step, half, direct)?;
        trial.close();
        window.finish()?;
        if verify && !direct {
            reference = Some(pixels);
        } else if let Some(expected) = reference.take() {
            if pixels != expected {
                return Err("Direct differed from the copy reference".into());
            }
            if pixels.iter().skip(1).step_by(2).all(|p| p == &pixels[1]) {
                return Err("constant generated outputs".into());
            }
            eprintln!(
                "framegen-vulkan: {} direct frames matched the private outputs byte for byte",
                frames - 1
            );
        }
    }
    // SAFETY: both logical devices and all swapchains have been closed.
    unsafe {
        surface.destroy_surface(window.vk, None);
        instance.destroy_instance(None);
    }
    Ok(())
}
