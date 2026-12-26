// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Runs a graph once per source frame on a queue the caller names.
//!
//! The caller and this context take turns on one timeline. The caller signals
//! a value for each source it wrote. The context waits for it, then signals
//! one value per output, or a single one when it only records history.
use crate::{
    gpu::{barrier, Resources, Shader, STRIDE},
    graph::{Batch, Graph, PHASES},
    Error, Exchange, Result,
};
use ash::vk::{self, Handle};
use std::{hash::Hash, io::Write, slice, time::Duration};

/// Batches in flight. A phase's commands and constants repeat only after
/// more batches than this, so waiting for the oldest makes them idle.
const DEPTH: usize = 3;
const _: () = assert!(PHASES >= DEPTH);
const BUDGET: Duration = Duration::from_millis(250);

/// Words in one output's constants, and the one that holds its timestamp.
pub const CONSTANTS: usize = 12;
pub const TIMESTAMP: usize = 7;

/// Byte offset of one output's constants. Offset zero holds the fixed ones.
const fn offset(outputs: usize, phase: usize, output: usize) -> usize {
    (1 + phase * outputs + output) * STRIDE as usize
}

pub struct Context {
    resources: Resources,
    device: ash::Device,
    pool: vk::CommandPool,
    /// Submitted with the first batch only.
    first: Option<vk::CommandBuffer>,
    /// One per phase.
    source: Vec<vk::CommandBuffer>,
    /// One per phase, for models that work on source pairs.
    pair: Vec<vk::CommandBuffer>,
    /// One per phase and destination.
    generate: Vec<Vec<vk::CommandBuffer>>,
    /// The same for outputs exactly halfway, if the model treats them apart.
    midpoint: Vec<Vec<vk::CommandBuffer>>,
    constants: *mut u8,
    outputs: usize,
    sets: usize,
    timeline: vk::Semaphore,
    /// Last timeline value the current batch signals.
    released: u64,
    frame: usize,
    pending: [u64; DEPTH],
    lost: bool,
}

// SAFETY: the constant mapping belongs to this context alone, and every
// method that writes it needs exclusive access.
unsafe impl Send for Context {}

impl Context {
    /// # Safety
    /// The exchange must stay live and match its description until close.
    pub(crate) unsafe fn open<P: Copy + Eq + Hash>(
        exchange: &Exchange<'_>,
        graph: &Graph<P>,
        constants: [u32; CONSTANTS],
        shader: impl FnMut(P) -> Result<Shader>,
    ) -> Result<Self> {
        let destinations = exchange.destinations.len();
        let outputs = exchange.outputs;
        if outputs == 0 || destinations == 0 || !destinations.is_multiple_of(outputs) {
            return Err(Error::new("destinations do not form whole output sets"));
        }
        if !exchange.converted.is_empty() && exchange.converted.len() != destinations {
            return Err(Error::new("not every output has an image to convert into"));
        }
        let d = exchange.device;
        // SAFETY: the caller lends live handles. The context owns everything
        // it creates, so an early return releases it.
        unsafe {
            let info = vk::CommandPoolCreateInfo::default().queue_family_index(exchange.family);
            let pool = d.create_command_pool(&info, None)?;
            let mut context = Self {
                resources: Resources::new(d),
                device: d.clone(),
                pool,
                first: None,
                source: Vec::new(),
                pair: Vec::new(),
                generate: Vec::new(),
                midpoint: Vec::new(),
                constants: std::ptr::null_mut(),
                outputs,
                sets: destinations / outputs,
                timeline: exchange.timeline,
                released: 0,
                frame: 0,
                pending: [0; DEPTH],
                lost: false,
            };
            let size = offset(outputs, PHASES, 0);
            let mapped = context
                .resources
                .uniforms(exchange.memory, size, &graph.tables)?;
            context.constants = mapped;
            for slot in (0..size).step_by(STRIDE as usize) {
                let words = context.constants.add(slot).cast::<[u32; CONSTANTS]>();
                words.write(constants);
            }
            let borrowed = [&exchange.sources, exchange.destinations].concat();
            context.resources.build(
                exchange.memory,
                graph,
                &borrowed,
                size_of::<[u32; CONSTANTS]>() as u64,
                exchange.cache,
                shader,
            )?;
            context.record(exchange, graph)?;
            Ok(context)
        }
    }

    /// Record everything once. Later batches only submit, so a full pool can
    /// not interrupt a running game.
    unsafe fn record<P>(&mut self, exchange: &Exchange<'_>, graph: &Graph<P>) -> Result<()> {
        let d = self.device.clone();
        let destinations = exchange.destinations;
        let variants = 1 + usize::from(!graph.midpoint.is_empty());
        let each = 1 + usize::from(!graph.pair.is_empty()) + variants * destinations.len();
        // SAFETY: new command buffers from this context's own pool.
        unsafe {
            let info = vk::CommandBufferAllocateInfo::default()
                .command_pool(self.pool)
                .command_buffer_count((1 + PHASES * each) as u32);
            let mut commands = d.allocate_command_buffers(&info)?.into_iter();
            let mut record = |body: &dyn Fn(vk::CommandBuffer)| -> Result<_> {
                let command = commands.next().expect("allocated for every recording");
                if let Some(set_data) = exchange.set_data {
                    set_data(d.handle(), command.as_raw() as *mut _).result()?;
                }
                d.begin_command_buffer(command, &vk::CommandBufferBeginInfo::default())?;
                body(command);
                d.end_command_buffer(command)?;
                Ok(command)
            };
            let resources = &self.resources;
            self.first = Some(record(&|command| {
                resources.initialize(command);
                for phase in 1..graph.history {
                    resources.record(command, &graph.source[..graph.fill], phase, 0);
                }
            })?);
            for phase in 0..PHASES {
                self.source.push(record(&|command| {
                    self.order(command, &[]);
                    resources.record(command, &graph.source, phase, 0);
                })?);
                if !graph.pair.is_empty() {
                    self.pair.push(record(&|command| {
                        self.order(command, &[]);
                        resources.record(command, &graph.pair, phase, 0);
                    })?);
                }
                let mut row = |finish: &[Vec<Batch>]| -> Result<Vec<_>> {
                    let each = destinations.iter().zip(finish).enumerate();
                    each.map(|(index, (&image, finish))| {
                        let output = offset(self.outputs, phase, index % self.outputs) as u32;
                        record(&|command| {
                            // Every pixel is written, so the old content can go.
                            let discard = barrier(
                                image,
                                [vk::ImageLayout::UNDEFINED, vk::ImageLayout::GENERAL],
                                [vk::AccessFlags::empty(), vk::AccessFlags::SHADER_WRITE],
                            );
                            self.order(command, &[discard]);
                            for batches in [&graph.shared, finish] {
                                resources.record(command, batches, phase, output);
                            }
                            if let Some(&target) = exchange.converted.get(index) {
                                self.convert(command, image, target, exchange.extent);
                            }
                        })
                    })
                    .collect()
                };
                let [finish, midpoint] = [row(&graph.finish)?, row(&graph.midpoint)?];
                self.generate.push(finish);
                if !midpoint.is_empty() {
                    self.midpoint.push(midpoint);
                }
            }
        }
        Ok(())
    }

    /// Submission order lets one barrier cover all earlier batches on this
    /// queue. Only compute work touches the scratch images.
    unsafe fn order(&self, command: vk::CommandBuffer, images: &[vk::ImageMemoryBarrier<'_>]) {
        let access = vk::AccessFlags::SHADER_READ | vk::AccessFlags::SHADER_WRITE;
        let memory = vk::MemoryBarrier::default()
            .src_access_mask(vk::AccessFlags::SHADER_WRITE)
            .dst_access_mask(access);
        let stage = vk::PipelineStageFlags::COMPUTE_SHADER;
        // SAFETY: the caller is recording this command buffer.
        unsafe {
            self.device.cmd_pipeline_barrier(
                command,
                stage,
                stage,
                vk::DependencyFlags::empty(),
                &[memory],
                &[],
                images,
            );
        }
    }

    /// Blit a finished output into the format of the display. The caller's copy
    /// to the screen then moves plain bytes on any queue.
    unsafe fn convert(
        &self,
        command: vk::CommandBuffer,
        image: vk::Image,
        target: vk::Image,
        extent: vk::Extent2D,
    ) {
        use vk::{AccessFlags as Access, ImageLayout as Layout, PipelineStageFlags as Stage};
        let depend = |from, to, images: &[vk::ImageMemoryBarrier<'_>]| {
            let none = vk::DependencyFlags::empty();
            // SAFETY: the caller is recording this command buffer.
            unsafe {
                self.device
                    .cmd_pipeline_barrier(command, from, to, none, &[], &[], images);
            }
        };
        depend(
            Stage::COMPUTE_SHADER | Stage::TRANSFER,
            Stage::TRANSFER,
            &[
                barrier(
                    image,
                    [Layout::GENERAL, Layout::TRANSFER_SRC_OPTIMAL],
                    [Access::SHADER_WRITE, Access::TRANSFER_READ],
                ),
                barrier(
                    target,
                    [Layout::UNDEFINED, Layout::TRANSFER_DST_OPTIMAL],
                    [Access::empty(), Access::TRANSFER_WRITE],
                ),
            ],
        );
        let layers = vk::ImageSubresourceLayers::default()
            .aspect_mask(vk::ImageAspectFlags::COLOR)
            .layer_count(1);
        let corners = [
            vk::Offset3D::default(),
            vk::Offset3D {
                x: extent.width as i32,
                y: extent.height as i32,
                z: 1,
            },
        ];
        let region = vk::ImageBlit::default()
            .src_subresource(layers)
            .src_offsets(corners)
            .dst_subresource(layers)
            .dst_offsets(corners);
        // SAFETY: as above. The images have these layouts and this extent.
        unsafe {
            self.device.cmd_blit_image(
                command,
                image,
                Layout::TRANSFER_SRC_OPTIMAL,
                target,
                Layout::TRANSFER_DST_OPTIMAL,
                &[region],
                vk::Filter::NEAREST,
            );
        }
        // The next batch discards and overwrites the output after this read.
        // The timeline signal hands the target to its reader.
        depend(
            Stage::TRANSFER,
            Stage::COMPUTE_SHADER,
            &[
                barrier(
                    image,
                    [Layout::TRANSFER_SRC_OPTIMAL, Layout::GENERAL],
                    [Access::empty(), Access::empty()],
                ),
                barrier(
                    target,
                    [Layout::TRANSFER_DST_OPTIMAL, Layout::GENERAL],
                    [Access::TRANSFER_WRITE, Access::empty()],
                ),
            ],
        );
    }

    fn wait(&self, value: u64, budget: Duration) -> Result<bool> {
        let info = vk::SemaphoreWaitInfo::default()
            .semaphores(slice::from_ref(&self.timeline))
            .values(slice::from_ref(&value));
        // SAFETY: the timeline is live by the exchange contract.
        match unsafe { self.device.wait_semaphores(&info, budget.as_nanos() as u64) } {
            Ok(()) => Ok(true),
            Err(vk::Result::TIMEOUT) => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    /// Generate one output per timestamp, or only record history for none.
    /// Returns the last timeline value the batch signals.
    ///
    /// On failure nothing was submitted, unless the device is lost.
    ///
    /// # Safety
    /// The caller has exclusive use of this queue of the exchange's family,
    /// has submitted a source with the next timeline value, and has finished
    /// or ordered every earlier read of this output set.
    pub unsafe fn schedule(
        &mut self,
        queue: vk::Queue,
        samples: &[f32],
        set: usize,
    ) -> Result<u64> {
        let increasing = samples.windows(2).all(|w| w[0] < w[1]);
        let inside = samples.iter().all(|&t| t > 0.0 && t < 1.0);
        if self.lost || set >= self.sets || samples.len() > self.outputs || !increasing || !inside {
            return Err(Error {
                status: vk::Result::ERROR_INITIALIZATION_FAILED,
                message: "invalid generation request".into(),
            });
        }
        if !self.wait(self.pending[self.frame % DEPTH], BUDGET)? {
            return Err(Error::new("timed out waiting for an earlier batch"));
        }
        let phase = self.frame % PHASES;
        for (output, sample) in samples.iter().enumerate() {
            let at = offset(self.outputs, phase, output) + TIMESTAMP * size_of::<u32>();
            // SAFETY: inside the mapping. The wait above retired the last
            // batch that read this phase's constants.
            unsafe { self.constants.add(at).cast::<f32>().write(*sample) };
        }

        let source = self.released + 1;
        let mut commands: Vec<_> = self.first.into_iter().collect();
        commands.push(self.source[phase]);
        if !samples.is_empty() {
            commands.extend(self.pair.get(phase));
        }
        let generate: Vec<_> = samples
            .iter()
            .enumerate()
            .map(|(output, &sample)| {
                let halfway = self.midpoint.get(phase).filter(|_| sample == 0.5);
                halfway.unwrap_or(&self.generate[phase])[set * self.outputs + output]
            })
            .collect();
        let count = samples.len().max(1);
        let signals: Vec<_> = (0..count as u64).map(|i| source + 1 + i).collect();
        let timeline = slice::from_ref(&self.timeline);
        let mut values: Vec<_> = signals
            .chunks(1)
            .map(|signal| {
                vk::TimelineSemaphoreSubmitInfo::default().signal_semaphore_values(signal)
            })
            .collect();
        values[0] = values[0].wait_semaphore_values(slice::from_ref(&source));
        commands.extend(generate.first());
        let submits: Vec<_> = values
            .iter_mut()
            .enumerate()
            .map(|(i, values)| {
                let submit = vk::SubmitInfo::default()
                    .push_next(values)
                    .signal_semaphores(timeline);
                if i == 0 {
                    submit
                        .wait_semaphores(timeline)
                        .wait_dst_stage_mask(&[vk::PipelineStageFlags::ALL_COMMANDS])
                        .command_buffers(&commands)
                } else {
                    submit.command_buffers(&generate[i..=i])
                }
            })
            .collect();
        // One call accepts the whole batch or none of it.
        // SAFETY: the caller synchronizes the queue. All commands are idle.
        if let Err(status) = unsafe { self.device.queue_submit(queue, &submits, vk::Fence::null()) }
        {
            self.lost = status == vk::Result::ERROR_DEVICE_LOST;
            return Err(status.into());
        }
        self.first = None;
        self.released = source + count as u64;
        self.pending[self.frame % DEPTH] = self.released;
        self.frame += 1;
        Ok(self.released)
    }

    /// Skip a source that was copied but whose batch was refused.
    pub fn abandon(&mut self) -> Result<u64> {
        if self.lost {
            return Err(vk::Result::ERROR_DEVICE_LOST.into());
        }
        self.released += 1;
        self.frame += 1;
        Ok(self.released)
    }

    /// Whether every submitted batch has finished.
    pub fn ready(&self) -> Result<bool> {
        let latest = self.pending.into_iter().max().unwrap_or(0);
        self.wait(latest, Duration::ZERO)
    }
}

impl Drop for Context {
    fn drop(&mut self) {
        let latest = self.pending.into_iter().max().unwrap_or(0);
        if !self.lost && latest != 0 {
            match self.wait(latest, Duration::from_secs(2)) {
                Ok(true) => {}
                Err(error) if error.status == vk::Result::ERROR_DEVICE_LOST => {}
                _ => {
                    // Neither a timeout nor a host failure proves completion.
                    // Keep the command pool and all objects its commands use.
                    std::mem::forget(std::mem::replace(
                        &mut self.resources,
                        Resources::new(&self.device),
                    ));
                    let _ = writeln!(
                        std::io::stderr(),
                        "framegen-vulkan: keeping busy generation resources"
                    );
                    return;
                }
            }
        }
        // SAFETY: all work that used these commands has finished.
        unsafe { self.device.destroy_command_pool(self.pool, None) };
    }
}
