// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! Generates frames from recorded ones with the built-in optical flow.
//!
//! flow-probe sleet|flow WIDTH HEIGHT ENCODING OUTPUTS FOLDER [fp16] < LIST
//!
//! Each line of LIST names a raw frame, then the times between the previous
//! frame and this one to generate, none for a frame that starts a scene.
//! Output n is written to FOLDER/n.raw. REPEAT runs the list that many times
//! more without reading results, and reports the GPU time of the model for each
//! pair, without the uploads.
//! hdr10 takes RGBA16F. hdr10-abgr and hdr10-argb take the Vulkan packed
//! A2B10G10R10 and A2R10G10B10 UNORM inputs. All three return RGBA16F.
//! hdr10-blit and hdr10-packed return A2B10G10R10 from the same packed
//! input, using the conversion blit or the packed output shaders.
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
use std::{fs, io, path::Path, slice};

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
    let packed_output = encoding == "hdr10-packed";
    let blit = encoding == "hdr10-blit";
    let (encoding, packed) = match encoding.as_str() {
        "sdr" => (Encoding::Sdr8, None),
        "sdr-high" => (Encoding::SdrHighPrecision, None),
        "scrgb" => (Encoding::ScRgbLinear, None),
        "hdr10" => (Encoding::Hdr10Pq, None),
        "hdr10-abgr" | "hdr10-blit" | "hdr10-packed" => (
            Encoding::Hdr10Pq,
            Some(vk::Format::A2B10G10R10_UNORM_PACK32),
        ),
        "hdr10-argb" => (
            Encoding::Hdr10Pq,
            Some(vk::Format::A2R10G10B10_UNORM_PACK32),
        ),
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
    let output = vk::Format::A2B10G10R10_UNORM_PACK32;
    let texel = if encoding == Encoding::Sdr8 || blit || packed_output {
        4
    } else {
        8
    };
    let pixels = extent.width as usize * extent.height as usize;
    let bytes = pixels * texel;
    let input_bytes = if packed.is_some() { pixels * 4 } else { bytes };
    let input = |path: &str| {
        let data = fs::read(path).unwrap();
        assert_eq!(data.len(), input_bytes, "{path}");
        data
    };
    let general = [Layout::GENERAL; 2];
    // SAFETY: this thread owns the only queue. Everything is idle at the end.
    unsafe {
        let mut kind =
            vk::SemaphoreTypeCreateInfo::default().semaphore_type(vk::SemaphoreType::TIMELINE);
        let info = vk::SemaphoreCreateInfo::default().push_next(&mut kind);
        let timeline = d.create_semaphore(&info, None).unwrap();
        let source = packed.unwrap_or(encoding.format());
        let sources = [(); 2].map(|()| gpu.image(source, Usage::SAMPLED | Usage::TRANSFER_DST));
        let target = if packed_output {
            output
        } else {
            encoding.format()
        };
        let converted: Vec<_> = (0..if blit { outputs } else { 0 })
            .map(|_| gpu.image(output, Usage::TRANSFER_SRC | Usage::TRANSFER_DST))
            .collect();
        let lower: Vec<_> = converted.iter().map(|d| d.0).collect();
        let destinations: Vec<_> = (0..outputs)
            .map(|_| gpu.image(target, Usage::STORAGE | Usage::TRANSFER_SRC))
            .collect();
        let upload = gpu.buffer(input_bytes);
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
            converted: &lower,
            timeline,
            extent,
            encoding,
            cache: None,
        };
        let variable = |name: &str| std::env::var(name).ok();
        let model = Model::select(gpu.sleet, variable);
        let images = if blit { &lower } else { &images };
        let prepared = flow::prepare_direct(&exchange, model, fp16, &[], packed, packed_output)
            .expect("model");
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
        // Timed rounds need every picture at once. The marks enclose the model
        // only: one after each upload, one before the next.
        let pictures: Vec<_> = list
            .iter()
            .filter(|_| repeat != 0)
            .map(|(path, _)| {
                let buffer = gpu.buffer(input_bytes);
                buffer.2.copy_from(input(path).as_ptr(), input_bytes);
                buffer
            })
            .collect();
        let info = vk::QueryPoolCreateInfo::default()
            .query_type(vk::QueryType::TIMESTAMP)
            .query_count(2 * list.len() as u32 + 2);
        let marks = d.create_query_pool(&info, None).unwrap();
        let period = f64::from(
            gpu.instance
                .get_physical_device_properties(gpu.physical)
                .limits
                .timestamp_period,
        );
        let mut costs = vec![Vec::new(); list.len()];
        let (mut last, mut frame, mut written) = (0, 0, 0);
        for round in 0..=repeat {
            for (n, (path, times)) in list.iter().enumerate() {
                if round == 0 {
                    upload.2.copy_from(input(path).as_ptr(), input_bytes);
                }
                let source = sources[frame % 2].0;
                let from = pictures.get(n).map_or(upload.0, |p| p.0);
                gpu.copy(timeline, last, true, |c| {
                    if n == 0 {
                        d.cmd_reset_query_pool(c, marks, 0, 2 * list.len() as u32 + 2);
                    }
                    d.cmd_write_timestamp(c, Stage::BOTTOM_OF_PIPE, marks, 2 * n as u32);
                    let to = [Layout::UNDEFINED, Layout::GENERAL];
                    gpu.transition(c, source, to, [Access::empty(), Access::TRANSFER_WRITE]);
                    let region = [gpu.region(0)];
                    d.cmd_copy_buffer_to_image(c, from, source, Layout::GENERAL, &region);
                    d.cmd_write_timestamp(c, Stage::BOTTOM_OF_PIPE, marks, 2 * n as u32 + 1);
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
            if round != 0 {
                gpu.copy(timeline, last, false, |c| {
                    let end = 2 * list.len() as u32;
                    d.cmd_write_timestamp(c, Stage::BOTTOM_OF_PIPE, marks, end);
                });
                d.queue_wait_idle(gpu.queue).unwrap();
                let mut ticks = vec![0u64; 2 * list.len() + 1];
                let flags = vk::QueryResultFlags::TYPE_64 | vk::QueryResultFlags::WAIT;
                d.get_query_pool_results(marks, 0, &mut ticks, flags)
                    .unwrap();
                d.reset_command_pool(gpu.pool, vk::CommandPoolResetFlags::empty())
                    .unwrap();
                for (n, cost) in costs.iter_mut().enumerate() {
                    cost.push((ticks[2 * n + 2] - ticks[2 * n + 1]) as f64 * period / 1e6);
                }
            }
            finish(last);
            if round == repeat && round != 0 {
                // The median of the rounds for each pair, then their average.
                let medians: Vec<f64> = list
                    .iter()
                    .zip(&mut costs)
                    .filter(|((_, times), _)| !times.is_empty())
                    .map(|(_, cost)| {
                        cost.sort_by(f64::total_cmp);
                        cost[cost.len() / 2]
                    })
                    .collect();
                let mean = medians.iter().sum::<f64>() / medians.len() as f64;
                let most = medians.iter().copied().fold(0.0, f64::max);
                println!("batch_ms={mean:.3} most={most:.3}");
            }
        }
        d.queue_wait_idle(gpu.queue).unwrap();
        drop(context);
        d.destroy_query_pool(marks, None);
        d.destroy_semaphore(timeline, None);
        for (image, memory) in sources.into_iter().chain(destinations).chain(converted) {
            d.destroy_image(image, None);
            d.free_memory(memory, None);
        }
        for (buffer, memory, _) in pictures.into_iter().chain([upload, readback]) {
            d.destroy_buffer(buffer, None);
            d.free_memory(memory, None);
        }
    }
    gpu.close();
}
