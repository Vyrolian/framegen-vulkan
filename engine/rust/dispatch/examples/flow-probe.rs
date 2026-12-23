// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! Generates frames from recorded ones with the built-in optical flow.
//!
//! flow-probe sleet|flow WIDTH HEIGHT ENCODING OUTPUTS FOLDER [fp16] < LIST
//!
//! Each line of LIST names a raw frame, then the times between the previous
//! frame and this one to generate, none for a frame that starts a scene.
//! Output n is written to FOLDER/n.raw. REPEAT runs the list that many times
//! more without reading results, and reports the time for each batch.
//! FGVK_FLOW_OVERRIDE names a folder with NAME.spv files to use instead of
//! the embedded shaders.
#[path = "support/gpu.rs"]
mod gpu;

use ash::vk::{
    self, AccessFlags as Access, ImageLayout as Layout, ImageUsageFlags as Usage,
    PipelineStageFlags as Stage,
};
use fgvk_backend::{
    flow::{self, Model},
    Encoding, Exchange,
};
use gpu::Gpu;
use std::{fs, io, path::Path, slice, time::Instant};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [model, width, height, encoding, outputs, folder, rest @ ..] = &args[..] else {
        panic!("at least six arguments expected, see the source");
    };
    let sleet = model == "sleet";
    let fp16 = rest.first().is_some_and(|word| word == "fp16");
    let outputs: usize = outputs.parse().unwrap();
    let extent = vk::Extent2D {
        width: width.parse().unwrap(),
        height: height.parse().unwrap(),
    };
    let encoding = match encoding.as_str() {
        "sdr" => Encoding::Sdr8,
        "sdr-high" => Encoding::SdrHighPrecision,
        "scrgb" => Encoding::ScRgbLinear,
        "hdr10" => Encoding::Hdr10Pq,
        _ => panic!("unknown encoding"),
    };
    let list: Vec<(String, Vec<f32>)> = io::stdin()
        .lines()
        .map(|line| {
            let line = line.unwrap();
            let mut words = line.split_whitespace();
            let path = words.next().expect("a frame").to_owned();
            (path, words.map(|t| t.parse().unwrap()).collect())
        })
        .collect();
    let repeat = std::env::var("REPEAT").map_or(0, |n| n.parse().unwrap());

    let gpu = Gpu::open(extent, fp16, sleet);
    let d = &gpu.device;
    let texel = if encoding == Encoding::Sdr8 { 4 } else { 8 };
    let bytes = (extent.width * extent.height * texel) as usize;
    let general = [Layout::GENERAL; 2];
    // SAFETY: this thread owns the only queue. Everything is idle at the end.
    unsafe {
        let mut kind =
            vk::SemaphoreTypeCreateInfo::default().semaphore_type(vk::SemaphoreType::TIMELINE);
        let info = vk::SemaphoreCreateInfo::default().push_next(&mut kind);
        let timeline = d.create_semaphore(&info, None).unwrap();
        let sources = [(); 2].map(|()| gpu.image(encoding.format(), Usage::TRANSFER_DST));
        let destinations: Vec<_> = (0..outputs)
            .map(|_| gpu.image(encoding.format(), Usage::TRANSFER_SRC))
            .collect();
        let upload = gpu.buffer(bytes);
        let readback = gpu.buffer(bytes * outputs);
        let images: Vec<_> = destinations.iter().map(|d| d.0).collect();
        let exchange = Exchange {
            device: d,
            memory: &gpu.memory,
            set_data: None,
            family: gpu.family,
            sources: sources.map(|s| s.0),
            destinations: &images,
            outputs,
            timeline,
            extent,
            encoding,
            cache: None,
        };
        let variable = |name: &str| std::env::var(name).ok();
        let model = Model::select(
            encoding,
            extent,
            outputs,
            sleet.then_some(gpu.sleet),
            variable,
        );
        let prepared = flow::prepare(&exchange, model, fp16).expect("model");
        let mut context = prepared.open(&exchange).expect("context");
        eprintln!(
            "framegen-vulkan: optical flow: {}",
            model.describe(fp16, outputs)
        );

        let finish = |value: u64| {
            let wait = vk::SemaphoreWaitInfo::default()
                .semaphores(slice::from_ref(&timeline))
                .values(slice::from_ref(&value));
            d.wait_semaphores(&wait, 10_000_000_000).unwrap();
        };
        let (mut last, mut frame, mut written) = (0, 0, 0);
        for round in 0..=repeat {
            let started = Instant::now();
            for (path, times) in &list {
                if round == 0 {
                    let data = fs::read(path).unwrap();
                    assert_eq!(data.len(), bytes, "{path}");
                    upload.2.copy_from(data.as_ptr(), bytes);
                }
                let source = sources[frame % 2].0;
                gpu.copy(timeline, last, true, |c| {
                    let to = [Layout::UNDEFINED, Layout::GENERAL];
                    gpu.transition(c, source, to, [Access::empty(), Access::TRANSFER_WRITE]);
                    let region = [gpu.region(0)];
                    d.cmd_copy_buffer_to_image(c, upload.0, source, Layout::GENERAL, &region);
                });
                last = context.schedule(gpu.queue, times, 0).expect("schedule");
                frame += 1;
                if round != 0 {
                    continue;
                }
                finish(last);
                if times.is_empty() {
                    continue;
                }
                gpu.copy(timeline, last, false, |c| {
                    for (i, &image) in images[..times.len()].iter().enumerate() {
                        let access = [Access::empty(), Access::TRANSFER_READ];
                        gpu.transition(c, image, general, access);
                        let region = [gpu.region(i * bytes)];
                        let layout = Layout::GENERAL;
                        d.cmd_copy_image_to_buffer(c, image, layout, readback.0, &region);
                    }
                    let barrier = [vk::MemoryBarrier::default()
                        .src_access_mask(Access::TRANSFER_WRITE)
                        .dst_access_mask(Access::HOST_READ)];
                    let none = vk::DependencyFlags::empty();
                    let stages = [Stage::TRANSFER, Stage::HOST];
                    d.cmd_pipeline_barrier(c, stages[0], stages[1], none, &barrier, &[], &[]);
                });
                d.queue_wait_idle(gpu.queue).unwrap();
                let data = slice::from_raw_parts(readback.2, bytes * times.len());
                for output in data.chunks(bytes) {
                    fs::write(Path::new(folder).join(format!("{written}.raw")), output).unwrap();
                    written += 1;
                }
                d.reset_command_pool(gpu.pool, vk::CommandPoolResetFlags::empty())
                    .unwrap();
            }
            finish(last);
            if round == repeat && round != 0 {
                let batch = started.elapsed().as_secs_f64() * 1000.0 / list.len() as f64;
                println!("batch_ms={batch:.3}");
            }
        }
        d.queue_wait_idle(gpu.queue).unwrap();
        drop(context);
        d.destroy_semaphore(timeline, None);
        for (image, memory) in sources.into_iter().chain(destinations) {
            d.destroy_image(image, None);
            d.free_memory(memory, None);
        }
        for (buffer, memory, _) in [upload, readback] {
            d.destroy_buffer(buffer, None);
            d.free_memory(memory, None);
        }
    }
    gpu.close();
}
