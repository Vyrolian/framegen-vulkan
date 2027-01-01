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
/// For a context that is dropped without a drain.
const CLOSE: Duration = Duration::from_secs(2);

/// Words in one output's constants, and the one that holds its timestamp.
pub const CONSTANTS: usize = 12;
pub const TIMESTAMP: usize = 7;

/// Byte offset of one output's constants. Offset zero holds the fixed ones.
const fn offset(outputs: usize, phase: usize, output: usize) -> usize {
    (1 + phase * outputs + output) * STRIDE as usize
}

/// One acquired image and the binary semaphores guarding its write.
/// The index is in the provider's list of direct images in swapchain order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DirectOutput {
    pub index: usize,
    pub acquire: vk::Semaphore,
    pub signal: vk::Semaphore,
}

impl DirectOutput {
    fn valid(self, count: usize, timeline: vk::Semaphore) -> bool {
        self.index < count
            && !self.acquire.is_null()
            && !self.signal.is_null()
            && self.acquire != self.signal
            && self.acquire != timeline
            && self.signal != timeline
    }
}

fn destination(
    output: usize,
    set: usize,
    sets: usize,
    outputs: usize,
    first: Option<DirectOutput>,
) -> usize {
    match first {
        Some(target) if output == 0 => sets * outputs + target.index,
        _ => set * outputs + output,
    }
}

#[derive(Clone, Copy)]
struct Target {
    /// Index of the finish passes, their storage image and uniform slot.
    finish: usize,
    image: vk::Image,
    output: usize,
    convert: Option<vk::Image>,
    present: bool,
}

/// Private images form complete sets, followed by one alternative for
/// output zero per display image. Converted sets already share one raw
/// scratch set and publish only their blit results.
fn targets(
    destinations: &[vk::Image],
    converted: &[vk::Image],
    outputs: usize,
    direct: &[vk::Image],
) -> Vec<Target> {
    let private = destinations
        .iter()
        .enumerate()
        .map(|(index, &image)| Target {
            finish: index,
            image,
            output: index % outputs,
            convert: converted.get(index).copied(),
            present: false,
        });
    let acquired = direct.iter().enumerate().map(|(index, &image)| {
        let blit = !converted.is_empty();
        Target {
            finish: if blit { 0 } else { destinations.len() + index },
            image: if blit { destinations[0] } else { image },
            output: 0,
            convert: blit.then_some(image),
            present: true,
        }
    });
    private.chain(acquired).collect()
}

pub struct Context {
    resources: Resources,
    device: ash::Device,
    pool: vk::CommandPool,
    /// Submitted with the first batch only.
    first: Option<vk::CommandBuffer>,
    /// One per phase.
    source: Vec<vk::CommandBuffer>,
    /// Per phase, zero, one or three consecutive buffers.
    pair: Vec<vk::CommandBuffer>,
    /// Private timeline for the two boundaries within a split pair.
    split: vk::Semaphore,
    /// One per phase and destination.
    generate: Vec<Vec<vk::CommandBuffer>>,
    /// The same for outputs exactly halfway, if the model treats them apart.
    midpoint: Vec<Vec<vk::CommandBuffer>>,
    constants: *mut u8,
    outputs: usize,
    sets: usize,
    direct: usize,
    timeline: vk::Semaphore,
    /// Last timeline value the current batch signals.
    released: u64,
    frame: usize,
    pending: [u64; DEPTH],
    lost: bool,
    /// Whether nothing can use these objects any more, once drained.
    idle: Option<bool>,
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
        // SAFETY: same exchange, with no additional display images.
        unsafe { Self::open_direct(exchange, graph, constants, &[], shader) }
    }

    /// # Safety
    /// The exchange and direct images must match the graph and remain live
    /// until close. Direct storage views use the graph's output format.
    pub(crate) unsafe fn open_direct<P: Copy + Eq + Hash>(
        exchange: &Exchange<'_>,
        graph: &Graph<P>,
        constants: [u32; CONSTANTS],
        direct: &[vk::Image],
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
        let storage = if exchange.converted.is_empty() {
            direct
        } else {
            &[]
        };
        let images = destinations + storage.len();
        if graph.finish.len() != images
            || (!graph.midpoint.is_empty() && graph.midpoint.len() != images)
        {
            return Err(Error::new("incorrect number of destination passes"));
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
                split: vk::Semaphore::null(),
                generate: Vec::new(),
                midpoint: Vec::new(),
                constants: std::ptr::null_mut(),
                outputs,
                sets: destinations / outputs,
                direct: direct.len(),
                timeline: exchange.timeline,
                released: 0,
                frame: 0,
                pending: [0; DEPTH],
                lost: false,
                idle: None,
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
                (&borrowed, storage),
                size_of::<[u32; CONSTANTS]>() as u64,
                exchange.cache,
                shader,
            )?;
            context.record(exchange, graph, direct)?;
            Ok(context)
        }
    }

    /// Record everything once. Later batches only submit, so a full pool can
    /// not interrupt a running game.
    unsafe fn record<P>(
        &mut self,
        exchange: &Exchange<'_>,
        graph: &Graph<P>,
        direct: &[vk::Image],
    ) -> Result<()> {
        let d = self.device.clone();
        let destinations = targets(
            exchange.destinations,
            exchange.converted,
            self.outputs,
            direct,
        );
        let variants = 1 + usize::from(!graph.midpoint.is_empty());
        let pair = &graph.pair;
        let pieces = match graph.pair_splits {
            Some([a, b]) if self.outputs == 1 && 0 < a && a < b && b < pair.len() => {
                vec![&pair[..a], &pair[a..b], &pair[b..]]
            }
            Some(_) => return Err(Error::new("invalid generation split")),
            None if pair.is_empty() => Vec::new(),
            None => vec![&pair[..]],
        };
        let each = 1 + pieces.len() + variants * destinations.len();
        // SAFETY: new command buffers from this context's own pool.
        unsafe {
            if graph.pair_splits.is_some() {
                let mut kind = vk::SemaphoreTypeCreateInfo::default()
                    .semaphore_type(vk::SemaphoreType::TIMELINE);
                let info = vk::SemaphoreCreateInfo::default().push_next(&mut kind);
                self.split = d.create_semaphore(&info, None)?;
            }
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
                for piece in &pieces {
                    self.pair.push(record(&|command| {
                        self.order(command, &[]);
                        resources.record(command, piece, phase, 0);
                    })?);
                }
                let mut row = |finish: &[Vec<Batch>]| -> Result<Vec<_>> {
                    if finish.is_empty() {
                        return Ok(Vec::new());
                    }
                    destinations
                        .iter()
                        .map(|target| {
                            let image = target.image;
                            let finish = &finish[target.finish];
                            let output = offset(self.outputs, phase, target.output) as u32;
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
                                if let Some(convert) = target.convert {
                                    self.convert(
                                        command,
                                        image,
                                        convert,
                                        exchange.extent,
                                        target.present,
                                    );
                                } else if target.present {
                                    self.to_present(command, image);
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

    /// Make the synthesis and its HUD restoration visible to presentation.
    unsafe fn to_present(&self, command: vk::CommandBuffer, image: vk::Image) {
        use vk::{AccessFlags as Access, ImageLayout as Layout, PipelineStageFlags as Stage};
        let handoff = barrier(
            image,
            [Layout::GENERAL, Layout::PRESENT_SRC_KHR],
            [Access::SHADER_WRITE, Access::empty()],
        );
        // SAFETY: the owner acquires the image before this command runs.
        unsafe {
            self.device.cmd_pipeline_barrier(
                command,
                Stage::COMPUTE_SHADER,
                Stage::BOTTOM_OF_PIPE,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &[handoff],
            );
        }
    }

    /// Blit into a private image or directly into an acquired image.
    unsafe fn convert(
        &self,
        command: vk::CommandBuffer,
        image: vk::Image,
        target: vk::Image,
        extent: vk::Extent2D,
        present: bool,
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
        // The timeline or presentation semaphore hands the target to its reader.
        let (next, layout) = if present {
            (
                Stage::COMPUTE_SHADER | Stage::BOTTOM_OF_PIPE,
                Layout::PRESENT_SRC_KHR,
            )
        } else {
            (Stage::COMPUTE_SHADER, Layout::GENERAL)
        };
        depend(
            Stage::TRANSFER,
            next,
            &[
                barrier(
                    image,
                    [Layout::TRANSFER_SRC_OPTIMAL, Layout::GENERAL],
                    [Access::empty(), Access::empty()],
                ),
                barrier(
                    target,
                    [Layout::TRANSFER_DST_OPTIMAL, layout],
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

    /// Whether this model has pre-recorded any display destinations.
    pub fn supports_direct(&self) -> bool {
        self.direct != 0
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
        // SAFETY: the ordinary schedule supplies no external image.
        unsafe { self.schedule_direct(queue, samples, set, None, None, None) }
    }

    /// Optionally replace the first private destination with an acquired
    /// image. The first submission waits for its acquire. Completing the
    /// first output signals presentation. All outputs retain the usual values.
    ///
    /// # Safety
    /// The contract of `schedule` applies. The direct image must be acquired
    /// and accessible to this queue family without an ownership transfer.
    /// The corresponding binary acquire must be signalled by that acquire
    /// and the binary signal semaphore must be free for presentation.
    /// Optional timestamp commands follow the first and last outputs in
    /// their own submissions. They must be live on this queue family and
    /// only write their own queries. Retain both through completion.
    pub unsafe fn schedule_direct(
        &mut self,
        queue: vk::Queue,
        samples: &[f32],
        set: usize,
        first: Option<DirectOutput>,
        stamp: Option<vk::CommandBuffer>,
        last_stamp: Option<vk::CommandBuffer>,
    ) -> Result<u64> {
        let increasing = samples.windows(2).all(|w| w[0] < w[1]);
        let inside = samples.iter().all(|&t| t > 0.0 && t < 1.0);
        let invalid = (stamp.is_some() && samples.is_empty())
            || (last_stamp.is_some() && samples.len() < 2)
            || first.is_some_and(|target| {
                samples.is_empty() || !target.valid(self.direct, self.timeline)
            });
        if self.lost
            || set >= self.sets
            || samples.len() > self.outputs
            || !increasing
            || !inside
            || invalid
        {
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
        let pair_start = commands.len();
        if !samples.is_empty() {
            let stride = self.pair.len() / PHASES;
            commands.extend_from_slice(&self.pair[phase * stride..(phase + 1) * stride]);
        }
        let generate: Vec<_> = samples
            .iter()
            .enumerate()
            .map(|(output, &sample)| {
                let halfway = self.midpoint.get(phase).filter(|_| sample == 0.5);
                let index = destination(output, set, self.sets, self.outputs, first);
                halfway.unwrap_or(&self.generate[phase])[index]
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
        // Timeline submit info requires a value for every semaphore,
        // including the ignored entry for each binary semaphore.
        let width = 1 + usize::from(first.is_some());
        let waits = [
            self.timeline,
            first.map_or(vk::Semaphore::null(), |f| f.acquire),
        ];
        let ready = [
            self.timeline,
            first.map_or(vk::Semaphore::null(), |f| f.signal),
        ];
        let stages = [vk::PipelineStageFlags::ALL_COMMANDS; 2];
        let source_values = [source, 0];
        let ready_values = [signals[0], 0];
        commands.extend(generate.first());
        commands.extend(stamp);

        // Keep the original acquire wait at the front. Each internal point
        // orders one piece before the next, including across command buffers.
        // The next source is strictly above both points even after a skip.
        let split = !self.split.is_null() && !samples.is_empty();
        let mut submits = Vec::with_capacity(count + if split { 2 } else { 0 });
        let private = slice::from_ref(&self.split);
        let points = [source, signals[0]];
        let mut links = [vk::TimelineSemaphoreSubmitInfo::default(); 2];
        let mut input = &waits[..width];
        let mut incoming = &source_values[..width];
        let mut remaining = &commands[..];
        if split {
            for (i, link) in links.iter_mut().enumerate() {
                let (piece, tail) = remaining.split_at(if i == 0 { pair_start + 1 } else { 1 });
                let point = &points[i..=i];
                *link = link
                    .wait_semaphore_values(incoming)
                    .signal_semaphore_values(point);
                submits.push(
                    vk::SubmitInfo::default()
                        .push_next(link)
                        .wait_semaphores(input)
                        .wait_dst_stage_mask(&stages[..input.len()])
                        .command_buffers(piece)
                        .signal_semaphores(private),
                );
                input = private;
                incoming = point;
                remaining = tail;
            }
        }
        values[0] = values[0]
            .wait_semaphore_values(incoming)
            .signal_semaphore_values(&ready_values[..width]);
        // Timestamps and external signals stay with the output they measure.
        let last = last_stamp.map(|cmd| [generate[count - 1], cmd]);
        submits.extend(values.iter_mut().enumerate().map(|(i, values)| {
            let submit = vk::SubmitInfo::default().push_next(values);
            if i == 0 {
                submit
                    .wait_semaphores(input)
                    .wait_dst_stage_mask(&stages[..input.len()])
                    .signal_semaphores(&ready[..width])
                    .command_buffers(remaining)
            } else {
                let output = match &last {
                    Some(pair) if i + 1 == count => &pair[..],
                    _ => &generate[i..=i],
                };
                submit.signal_semaphores(timeline).command_buffers(output)
            }
        }));
        // One call accepts the whole batch or none of it.
        // SAFETY: the caller synchronizes the queue. All commands are idle.
        if let Err(status) = unsafe { self.device.queue_submit(queue, &submits, vk::Fence::null()) }
        {
            self.lost = status == vk::Result::ERROR_DEVICE_LOST;
            return Err(status.into());
        }
        self.first = None;
        self.idle = None;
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
        self.wait(self.latest(), Duration::ZERO)
    }

    fn latest(&self) -> u64 {
        self.pending.into_iter().max().unwrap_or(0)
    }

    /// Wait for every submitted batch before the context is closed. This is
    /// the only such wait, the drop goes by its result.
    pub fn drain(&mut self, budget: Duration) -> Result<bool> {
        let done = match self.latest() {
            _ if self.lost => Err(vk::Result::ERROR_DEVICE_LOST.into()),
            0 => Ok(true),
            latest => self.wait(latest, budget),
        };
        // A lost device runs nothing. Neither a timeout nor a host failure
        // proves completion.
        self.idle = Some(match &done {
            Ok(done) => *done,
            Err(error) => error.status == vk::Result::ERROR_DEVICE_LOST,
        });
        done
    }
}

impl Drop for Context {
    fn drop(&mut self) {
        if self.idle.is_none() {
            let _ = self.drain(CLOSE);
        }
        if self.idle != Some(true) {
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
        // SAFETY: all work that used these commands has finished.
        unsafe {
            if !self.split.is_null() {
                self.device.destroy_semaphore(self.split, None);
            }
            self.device.destroy_command_pool(self.pool, None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_first_output_uses_the_acquired_destination() {
        let lower = [90, 91, 92, 93].map(vk::Image::from_raw);
        for outputs in 1..=4 {
            for sets in 1..=4 {
                let n = outputs * sets;
                let private: Vec<_> = (1..=n as u64).map(vk::Image::from_raw).collect();
                let converted: Vec<_> = (31..31 + n as u64).map(vk::Image::from_raw).collect();
                let shader = targets(&private, &[], outputs, &lower);
                let blit = targets(&private, &converted, outputs, &lower);
                assert_eq!(shader.len(), n + lower.len());
                assert_eq!(blit.len(), shader.len());
                for set in 0..sets {
                    for (index, &image) in lower.iter().enumerate() {
                        let first = DirectOutput {
                            index,
                            acquire: vk::Semaphore::from_raw(1),
                            signal: vk::Semaphore::from_raw(2),
                        };
                        let i = destination(0, set, sets, outputs, Some(first));
                        assert_eq!(i, n + index);
                        assert_eq!(shader[i].image, image);
                        assert_eq!(shader[i].finish, i);
                        assert_eq!(shader[i].convert, None);
                        assert_eq!(blit[i].convert, Some(image));
                        assert_eq!(blit[i].image, private[0]);
                        assert_eq!(blit[i].finish, 0);
                        for target in [shader[i], blit[i]] {
                            assert_eq!(target.output, 0);
                            assert!(target.present);
                        }
                        for output in 0..outputs {
                            let j = destination(output, set, sets, outputs, None);
                            assert_eq!(j, set * outputs + output);
                            if output != 0 {
                                assert_eq!(destination(output, set, sets, outputs, Some(first)), j);
                            }
                            for target in [shader[j], blit[j]] {
                                assert_eq!(target.output, output);
                                assert_eq!(target.image, private[j]);
                                assert_eq!(target.finish, j);
                                assert!(!target.present);
                            }
                            assert_eq!(blit[j].convert, Some(converted[j]));
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn direct_semaphores_are_binary_and_distinct_from_the_timeline() {
        let timeline = vk::Semaphore::from_raw(3);
        let target = DirectOutput {
            index: 2,
            acquire: vk::Semaphore::from_raw(1),
            signal: vk::Semaphore::from_raw(2),
        };
        assert!(target.valid(3, timeline));
        assert!(!target.valid(2, timeline));
        for acquire in [target.signal, timeline, vk::Semaphore::null()] {
            assert!(!DirectOutput { acquire, ..target }.valid(3, timeline));
        }
        for signal in [target.acquire, timeline, vk::Semaphore::null()] {
            assert!(!DirectOutput { signal, ..target }.valid(3, timeline));
        }
    }
}
