// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Provider history is shared. Each mixed render slot owns its own destinations.
use super::{
    copy, loader, slot_for, Direct, Factory, Interrupt, Request, Result, FAILED, TIMEOUT,
    UNSUPPORTED,
};
use crate::{
    backend::{self, Attach, Context},
    handles::Handles,
    layer::surface::Trace,
};
use ash::vk::{self, Handle, ImageUsageFlags as Usage};
use fgvk_policy::{
    profile::{CopyMode, Multiplier, Resources},
    Plan,
};
mod cadence;
mod caller;
pub(super) use caller::Caller;
mod fault;
mod live;
pub(in crate::layer) use live::Profiles;
pub(super) use live::{Handed, Live, Turn};
pub(super) mod color;
use super::first::{First, Writer};
use super::storage::image;
use color::Color;
use std::{mem, ptr, sync::Arc, time::Duration};

use super::gpu::Calibration;
use crate::backend::{Algorithm, Options, Support};

#[derive(Clone)]
pub(super) struct Setup {
    physical: vk::PhysicalDevice,
    instance: vk::Instance,
    families: vk::PFN_vkGetPhysicalDeviceQueueFamilyProperties,
    format: vk::PFN_vkGetPhysicalDeviceFormatProperties,
    instance_proc: vk::PFN_vkGetInstanceProcAddr,
    device_proc: vk::PFN_vkGetDeviceProcAddr,
    pub(super) capacity: usize,
    cadence_period: Option<f32>,
    calibration: Option<Calibration>,
    profiles: Option<Profiles>,
    pub(super) continuous: bool,
    pub(super) measure: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum FirstDraw {
    Disabled,
    Sleet,
    PackedLossless,
}

impl FirstDraw {
    /// Only Sleet can fall back to a blit into a non-storage display image.
    pub(super) fn supported(self, packed: bool) -> bool {
        match self {
            Self::Sleet => true,
            Self::PackedLossless => packed,
            Self::Disabled => false,
        }
    }
}

#[test]
fn lossless_direct_requires_a_packed_storage_destination() {
    for packed in [false, true] {
        assert_eq!(FirstDraw::PackedLossless.supported(packed), packed);
        assert!(FirstDraw::Sleet.supported(packed));
        assert!(!FirstDraw::Disabled.supported(packed));
    }
}

impl Setup {
    /// The first generated frame of a batch can be generated in its screen
    /// image. The rest are copied. In compatibility mode all are.
    pub(super) fn first_draw(&self) -> FirstDraw {
        self.profiles
            .as_ref()
            .filter(|_| self.capacity > 0)
            .map_or(FirstDraw::Disabled, Profiles::first_draw)
    }

    pub(super) fn requested_copy(&self) -> CopyMode {
        self.profiles
            .as_ref()
            .map(Profiles::copy_queue)
            .unwrap_or_default()
    }

    /// Real frames are copied on the game's queue, into images that are held
    /// for them. This works with every model and in compatibility mode.
    pub(super) fn places_real(&self) -> bool {
        self.capacity > 0 && self.requested_copy() == CopyMode::Graphics
    }

    pub(super) fn live(&self) -> bool {
        self.profiles.is_some()
    }

    pub(super) fn tuning(&self) -> fgvk_policy::tuning::Tuning {
        self.profiles
            .as_ref()
            .map(|p| p.startup.startup.tuning)
            .unwrap_or_default()
    }

    pub(super) fn matrices(&self) -> bool {
        self.profiles
            .as_ref()
            .and_then(|p| p.sleet)
            .is_some_and(|s| s.matrices)
    }

    pub(super) fn fp16(&self) -> bool {
        self.profiles.as_ref().is_some_and(Profiles::fp16)
    }

    pub(super) fn subgroup_required(&self) -> bool {
        self.profiles
            .as_ref()
            .and_then(|p| p.sleet)
            .is_some_and(|s| s.lanes == crate::backend::Lanes::Required)
    }

    pub(super) fn prefer_mailbox(&self) -> bool {
        self.profiles
            .as_ref()
            .is_some_and(|p| p.startup.startup.prefer_mailbox)
    }

    pub(super) fn isolate_output(&self) -> bool {
        self.profiles.as_ref().is_some_and(|p| {
            p.startup.startup.isolate_output
                && (p.sleet.is_some() || !p.startup.resources.optical_flow)
        }) && matches!(
            self.requested_copy(),
            CopyMode::Auto | CopyMode::Compute | CopyMode::Transfer
        )
    }

    pub(super) unsafe fn on_display(
        &mut self,
        instance: &loader::Instance,
        physical: vk::PhysicalDevice,
        device: &loader::Device,
    ) {
        self.device_proc = device.get_proc;
        // SAFETY: the display device belongs to this physical device and instance.
        self.calibration = self
            .cadence_period
            .and_then(|_| unsafe { Calibration::load(instance, physical, device) });
    }

    pub(super) fn buffer_copy(&self) -> Option<bool> {
        self.profiles.as_ref()?.startup.startup.buffer_copy
    }

    /// The selected profile asks for a target rate.
    pub(super) fn target(&self) -> bool {
        self.profiles.as_ref().is_some_and(Profiles::target)
    }

    /// The device can run the selected model.
    pub(super) fn startable(&self) -> bool {
        self.profiles.as_ref().is_none_or(Profiles::startable)
    }

    pub(super) unsafe fn new(
        instance: &loader::Instance,
        physical: vk::PhysicalDevice,
        lower: &loader::Device,
        cadence_period: Option<f32>,
        size: Option<usize>,
        independent: bool,
        profiles: Option<Profiles>,
    ) -> Result<Option<Self>> {
        if !independent && std::env::var("FGVK_RUST_PROBE_GENERATE").as_deref() != Ok("1") {
            return Ok(None);
        }
        let capacity = match (&profiles, size) {
            (Some(p), None) => p.startup.reserved(),
            (None, Some(n)) => n - 1,
            _ => return Err(UNSUPPORTED),
        };
        // SAFETY: the parent remains live until all descendants retire.
        unsafe {
            let calibration = cadence_period
                .filter(|_| profiles.is_some())
                .and_then(|_| Calibration::load(instance, physical, lower));
            let instance_proc = instance.get_proc;
            let instance = instance.handle;
            // Resolve only these two physical queries. Global loader commands
            // can be unavailable through the next layer's instance resolver.
            let families = instance_proc(
                instance,
                c"vkGetPhysicalDeviceQueueFamilyProperties".as_ptr(),
            )
            .ok_or(FAILED)?;
            let format = instance_proc(instance, c"vkGetPhysicalDeviceFormatProperties".as_ptr())
                .ok_or(FAILED)?;
            Ok(Some(Self {
                physical,
                instance,
                families: mem::transmute::<
                    unsafe extern "system" fn(),
                    vk::PFN_vkGetPhysicalDeviceQueueFamilyProperties,
                >(families),
                format: mem::transmute::<
                    unsafe extern "system" fn(),
                    vk::PFN_vkGetPhysicalDeviceFormatProperties,
                >(format),
                instance_proc,
                device_proc: if !independent
                    && std::env::var("FGVK_RUST_PROBE_FAULT").as_deref() == Ok("generated-backend")
                {
                    fault::install(lower)?
                } else {
                    lower.get_proc
                },
                capacity,
                cadence_period,
                calibration,
                profiles,
                continuous: !independent
                    && matches!(
                        std::env::var("FGVK_RUST_PROBE_FAULT").as_deref(),
                        Ok("generated-stream" | "generated-overlap")
                    ),
                measure: !independent
                    && matches!(
                        std::env::var("FGVK_RUST_PROBE_FAULT").as_deref(),
                        Ok("generated-overlap" | "generated-overlap-dll")
                    ),
            }))
        }
    }

    /// Choose packed sources and, independently of lower image availability,
    /// check the private destination format for the same exchange.
    fn check(
        &self,
        factory: &Factory,
        color: Color,
        extent: vk::Extent2D,
        sleet: bool,
    ) -> Result<(Option<vk::Format>, bool)> {
        // SAFETY: both queries belong to this physical device's instance. The
        // array holds the count that it is given.
        let families = unsafe {
            let mut count = 0;
            (self.families)(self.physical, &mut count, ptr::null_mut());
            let mut props = vec![vk::QueueFamilyProperties::default(); count as usize];
            (self.families)(self.physical, &mut count, props.as_mut_ptr());
            props.truncate(count as usize);
            props
        };
        if !families
            .get(factory.families.generate() as usize)
            .is_some_and(|f| f.queue_flags.contains(vk::QueueFlags::COMPUTE))
        {
            return Err(UNSUPPORTED);
        }
        let plain = color.encoding.format();
        let (exchange, flags) = crate::copy::exchange(color.format, plain);
        let mut packed = None;
        let mut output = false;
        for format in [color.format, exchange, plain] {
            let mut props = vk::FormatProperties::default();
            // SAFETY: as above.
            unsafe { (self.format)(self.physical, format, &mut props) };
            let mut required = vk::FormatFeatureFlags::BLIT_SRC | vk::FormatFeatureFlags::BLIT_DST;
            if format == plain {
                required |=
                    vk::FormatFeatureFlags::STORAGE_IMAGE | vk::FormatFeatureFlags::SAMPLED_IMAGE;
            }
            if !props.optimal_tiling_features.contains(required) {
                return Err(UNSUPPORTED);
            }
            if format != color.format {
                continue;
            }
            if color.packed_sources(sleet, props.optimal_tiling_features) {
                match factory.support.check_image(
                    format,
                    extent,
                    1,
                    Usage::SAMPLED | Usage::TRANSFER_DST,
                    vk::ImageCreateFlags::empty(),
                ) {
                    Ok(()) => packed = Some(format),
                    Err(vk::Result::ERROR_FORMAT_NOT_SUPPORTED) => {}
                    Err(error) => return Err(error),
                }
            }
            // Lossless converts its floating-point result to PQ in a separate
            // pass. Only Sleet's packed finish also requires packed sources.
            if (!sleet || packed.is_some())
                && color.packed_output()
                && factory.split().is_some()
                && (!factory.uses.draws || factory.packed)
                && props
                    .optimal_tiling_features
                    .contains(vk::FormatFeatureFlags::STORAGE_IMAGE)
            {
                match factory.support.check_image(
                    format,
                    extent,
                    1,
                    Usage::STORAGE | Usage::TRANSFER_SRC,
                    vk::ImageCreateFlags::empty(),
                ) {
                    Ok(()) => output = true,
                    Err(vk::Result::ERROR_FORMAT_NOT_SUPPORTED) => {}
                    Err(error) => return Err(error),
                }
            }
        }
        for transfer in [Usage::TRANSFER_DST, Usage::TRANSFER_SRC] {
            if packed.is_some() && transfer == Usage::TRANSFER_DST {
                continue;
            }
            factory.support.check_image(
                exchange,
                extent,
                1,
                Usage::SAMPLED | Usage::STORAGE | transfer,
                flags,
            )?;
        }
        Ok((packed, output))
    }
}

#[derive(Default)]
struct Source {
    command: vk::CommandBuffer,
    fence: vk::Fence,
    pending: bool,
}

#[derive(Default)]
pub(super) struct Overlap {
    queued: u64,
    completed: u64,
    timeouts: u64,
}

impl Overlap {
    pub(super) fn report(self) {
        log!(
            "framegen-vulkan: copies queued before batch completion={}",
            self.queued
        );
        log!(
            "framegen-vulkan: first copies completed before batch end={} timeouts={}",
            self.completed,
            self.timeouts
        );
    }
}

// The attached provider signals one timeline value per completed output.
// History and an abandoned input advance the cursor but expose no copies.
#[derive(Clone, Copy, Default)]
struct Outputs {
    source: u64,
    count: usize,
}

impl Outputs {
    // The full batch end. Each GPU copy also waits for its own slot.
    fn ready(self) -> Result<u64> {
        self.value(self.count.checked_sub(1).ok_or(FAILED)?)
    }

    fn value(self, slot: usize) -> Result<u64> {
        if slot >= self.count {
            return Err(FAILED);
        }
        self.source.checked_add(slot as u64 + 1).ok_or(FAILED)
    }
}

#[derive(Default)]
pub(super) struct Generator {
    /// The initial Sleet exchange can own its images without ever getting a source.
    context: Option<Context>,
    first: Option<Arc<First>>,
    handles: Handles,
    images: Vec<vk::Image>,
    /// Chosen at allocation, also for a deferred first attachment.
    packed_sources: Option<vk::Format>,
    packed_output: bool,
    /// The outputs in the display's format, if the generator writes another.
    converted: Vec<vk::Image>,
    sources: [Source; super::BATCHES],
    stamps: Vec<cadence::Stamp>,
    first_stamp: Option<cadence::Stamp>,
    target_clock: Option<cadence::Target>,
    /// Only the last accepted target batch can supply the next admission.
    rate_source: Option<u64>,
    capacity: usize,
    /// Batches whose images can be waiting for their output times.
    sets: usize,
    outputs: Outputs,
    timeline: vk::Semaphore,
    inputs: u64,
    caller_sources: u64,
    generated: u64,
    continuous: bool,
    quarantined: bool,
    release: u64,
}

pub(super) struct Generated {
    pub timeline: vk::Semaphore,
    stamp: Option<cadence::Stamp>,
    outputs: Outputs,
    images: [vk::Image; 4],
}

impl Generated {
    /// With fixed 2× the end of the batch is also G1. Keep that identity
    /// across a failed query, without treating a recovery midpoint as G1.
    pub fn timed_pair(&self) -> bool {
        self.outputs.count == 1
            && self
                .stamp
                .is_some_and(|s| s.clock == Some(cadence::Clock::G1))
    }

    /// Called only after the timeline reached the first output of this set.
    pub fn first_tick(
        &self,
        device: &ash::Device,
        trace: Option<&Trace>,
    ) -> Result<Option<cadence::Tick>> {
        match self.stamp {
            Some(stamp) => stamp.read(device, trace, self.outputs.count),
            None => Ok(None),
        }
    }

    /// The caller has observed the signal it needs to start presentation.
    /// A whole-batch wait must use the final output, even when tracing G1.
    pub fn target_tick(
        &self,
        device: &ash::Device,
        trace: Option<&Trace>,
        per_image: bool,
    ) -> Result<Option<cadence::Tick>> {
        if per_image || self.outputs.count == 1 {
            return self.first_tick(device, trace);
        }
        let Some(stamp) = self.stamp else {
            return Ok(None);
        };
        if stamp.split && trace.is_some() {
            self.first_tick(device, trace)?;
        }
        stamp.end_tick(device, self.outputs.count)
    }

    /// Timeline value for a generated output in presentation order.
    pub fn output(&self, index: usize) -> Result<u64> {
        self.outputs.value(index)
    }

    pub fn ready(&self) -> Result<u64> {
        self.outputs.ready()
    }

    /// The real frame is drawn and copied. Nothing of it can be shown before.
    pub fn drawn(&self) -> u64 {
        self.outputs.source
    }

    /// The end of the batch. One without outputs still ends its history.
    pub fn finished(&self) -> u64 {
        self.outputs.source + self.outputs.count.max(1) as u64
    }
}

pub(super) enum Previous<'a> {
    Fence(Option<vk::Fence>),
    Ring {
        pending: bool,
        pool: &'a crate::transport::Pool,
    },
}

impl Generator {
    /// Read only the previous accepted target batch, before the next source
    /// can reset this set. A recycled query may still hold an older result
    /// until its GPU reset executes, so availability alone is insufficient.
    fn rate_end(
        &self,
        device: &ash::Device,
        source: u64,
        start: fgvk_policy::Time,
        observed: fgvk_policy::Time,
    ) -> Result<Option<fgvk_policy::Time>> {
        let Some(stamp) = self.first_stamp.filter(|s| {
            self.rate_source == Some(source) && s.clock == Some(cadence::Clock::Target)
        }) else {
            return Ok(None);
        };
        // SAFETY: this live exchange owns the timeline and query pool. The
        // producer cannot submit a replacement while inspecting this source.
        match unsafe { device.get_semaphore_counter_value(self.timeline) } {
            Ok(reached) if reached >= self.release => Ok(stamp
                .end_tick(device, self.outputs.count)?
                .and_then(|tick| tick.target_time(start, observed))),
            Err(vk::Result::ERROR_DEVICE_LOST) => Err(vk::Result::ERROR_DEVICE_LOST),
            _ => Ok(None),
        }
    }

    pub(super) fn snapshot(&self, set: usize) -> Generated {
        let mut images = [vk::Image::null(); 4];
        let outputs = match self.converted.as_slice() {
            [] => &self.images[2..],
            converted => converted,
        };
        let start = set * self.capacity;
        images[..self.capacity].copy_from_slice(&outputs[start..start + self.capacity]);
        Generated {
            timeline: self.timeline,
            stamp: self.first_stamp,
            outputs: self.outputs,
            images,
        }
    }

    fn create(
        factory: &Factory,
        setup: &Setup,
        color: Color,
        extent: vk::Extent2D,
        resources: Resources,
        eager: Option<Algorithm<'_>>,
        first: Option<Arc<First>>,
    ) -> Result<Self> {
        let mut result = Self {
            first,
            ..Self::default()
        };
        if let Err(error) = result.allocate(factory, setup, color, extent, resources, eager) {
            // SAFETY: no source was submitted on this unpublished exchange.
            unsafe { result.free(&factory.device) };
            return Err(error);
        }
        Ok(result)
    }

    fn allocate(
        &mut self,
        factory: &Factory,
        setup: &Setup,
        color: Color,
        extent: vk::Extent2D,
        resources: Resources,
        eager: Option<Algorithm<'_>>,
    ) -> Result<()> {
        self.continuous = setup.continuous;
        (self.packed_sources, self.packed_output) =
            setup.check(factory, color, extent, resources.optical_flow)?;
        // An uncapped source on an even grid holds an output for about
        // one source interval more. Elsewhere, a deeper queue only adds
        // delay after a hitch.
        self.sets = match factory.families.caller {
            true if resources.target > 0 && live::even_grid() => super::BATCHES,
            true => super::SLOTS,
            false => 1,
        };
        self.capacity = resources.capacity();
        let (format, flags) = crate::copy::exchange(color.format, color.encoding.format());
        // Copies on a compute queue only move bytes, so there the generator's
        // queue converts first. One set of raw outputs is then enough.
        let convert =
            !self.packed_output && factory.split().is_some() && crate::copy::converts(color.format);
        let sets = if convert { 1 } else { self.sets };
        self.exchange_images(factory, format, flags, extent, sets)?;
        if convert {
            self.converted_images(factory, color.format, extent)?;
        }
        self.source_commands(factory)?;
        self.target_clock = setup
            .calibration
            .filter(|_| resources.target != 0 && factory.families.caller)
            .map(cadence::Target::new);
        let clock = if self.target_clock.is_some() {
            Some(cadence::Clock::Target)
        } else {
            cadence::Clock::select(setup.tuning(), self.capacity, resources.target)
        };
        let split = setup.live() && Trace::log_gpu();
        if let Some(period) = setup
            .cadence_period
            .filter(|_| factory.families.caller && self.capacity > 0 && (clock.is_some() || split))
        {
            self.stamps = match cadence::record(
                factory,
                &mut self.handles,
                self.sets,
                period,
                clock,
                split,
            ) {
                Ok(stamps) => stamps,
                Err(vk::Result::ERROR_DEVICE_LOST) => return Err(vk::Result::ERROR_DEVICE_LOST),
                Err(_) => Vec::new(),
            };
        }
        // SAFETY: a live device. The handles keep the timeline.
        self.timeline = unsafe { self.handles.timeline(&factory.device)? };
        if let Some(algorithm) = eager {
            self.context = Some(self.attach(factory, setup, color, extent, resources, algorithm)?);
        }
        Ok(())
    }

    /// The caller checks the outstanding transfers separately. An unused
    /// exchange has no backend submissions to drain.
    fn ready(&self, signaled: impl Fn(vk::Fence) -> Result<bool>) -> Result<bool> {
        // A rejected generation can leave a source outside the backend's
        // pending batches. A timeline signal alone does not retire its fence.
        for source in self.sources.iter().filter(|s| s.pending) {
            if !signaled(source.fence)? {
                return Ok(false);
            }
        }
        match &self.context {
            Some(context) => context.ready(),
            None => Ok(self.inputs == 0 && !self.quarantined),
        }
    }

    /// Open before recording or submitting the first source. On failure the
    /// real frame still owns all its waits and recovery can retry from zero.
    fn ensure_attached(&mut self, open: impl FnOnce(&Self) -> Result<Context>) -> Result<bool> {
        if self.context.is_none() {
            self.context = match open(self) {
                Ok(context) => Some(context),
                Err(vk::Result::ERROR_DEVICE_LOST) => return Err(vk::Result::ERROR_DEVICE_LOST),
                Err(error) => {
                    log!("framegen-vulkan: Sleet setup failed ({error:?}), presenting real frames");
                    return Ok(false);
                }
            };
        }
        Ok(true)
    }

    /// Two sources, then every output of every set.
    fn exchange_images(
        &mut self,
        factory: &Factory,
        format: vk::Format,
        flags: vk::ImageCreateFlags,
        extent: vk::Extent2D,
        sets: usize,
    ) -> Result<()> {
        let families = factory.families.distinct();
        let desc = image(format, extent, families).flags(flags);
        let both = Usage::SAMPLED | Usage::STORAGE;
        let source = match self.packed_sources {
            Some(packed) => {
                image(packed, extent, families).usage(Usage::SAMPLED | Usage::TRANSFER_DST)
            }
            None => desc.usage(both | Usage::TRANSFER_DST),
        };
        let output = if self.packed_output {
            image(vk::Format::A2B10G10R10_UNORM_PACK32, extent, families)
                .usage(Usage::STORAGE | Usage::TRANSFER_SRC)
        } else {
            desc.usage(both | Usage::TRANSFER_SRC)
        };
        for i in 0..2 + self.capacity * sets {
            let desc = if i < 2 { source } else { output };
            // SAFETY: the setup checked this format, extent and usage. The
            // handles keep every image, even if a later step fails.
            let image = unsafe {
                self.handles
                    .image(&factory.device, &factory.memory, &desc)?
            };
            self.images.push(image);
        }
        Ok(())
    }

    /// Every output of every set, as the screen's images store it.
    fn converted_images(
        &mut self,
        factory: &Factory,
        format: vk::Format,
        extent: vk::Extent2D,
    ) -> Result<()> {
        let usage = Usage::TRANSFER_DST | Usage::TRANSFER_SRC;
        let none = vk::ImageCreateFlags::empty();
        factory
            .support
            .check_image(format, extent, 1, usage, none)?;
        let families = factory.split().ok_or(FAILED)?;
        let desc = image(format, extent, Some(families)).usage(usage);
        for _ in 0..self.capacity * self.sets {
            // SAFETY: checked above. The handles keep every image.
            let image = unsafe {
                self.handles
                    .image(&factory.device, &factory.memory, &desc)?
            };
            self.converted.push(image);
        }
        Ok(())
    }

    fn source_commands(&mut self, factory: &Factory) -> Result<()> {
        let d = &factory.device;
        let family = factory.families.source();
        let count = if self.sets == 1 { 2 } else { self.sets as u32 };
        // SAFETY: a live device and its own pool. The handles keep the pool
        // and the fences.
        unsafe {
            let pool = self.handles.commands(
                d,
                &vk::CommandPoolCreateInfo::default()
                    .queue_family_index(family)
                    .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER),
            )?;
            let commands = d.allocate_command_buffers(
                &vk::CommandBufferAllocateInfo::default()
                    .command_pool(pool)
                    .command_buffer_count(count),
            )?;
            for (source, command) in self.sources.iter_mut().zip(commands) {
                source.command = command;
                (factory.set_data)(d.handle(), command.as_raw() as *mut _).result()?;
                source.fence = self.handles.fence(d)?;
            }
        }
        Ok(())
    }

    fn attach(
        &self,
        factory: &Factory,
        setup: &Setup,
        color: Color,
        extent: vk::Extent2D,
        resources: Resources,
        algorithm: Algorithm<'_>,
    ) -> Result<Context> {
        let mut destinations = [vk::Image::null(); 4 * super::BATCHES];
        // Converted outputs share one set of destinations.
        let written = self.images[2..].iter().cycle();
        for (slot, &image) in destinations[..self.capacity * self.sets]
            .iter_mut()
            .zip(written)
        {
            *slot = image;
        }
        let fp16 = setup.profiles.as_ref().is_some_and(Profiles::fp16);
        let options = Options {
            encoding: color.encoding,
            packed_sources: self.packed_sources,
            packed_output: self.packed_output,
            shader_float16: fp16,
            allow_fp16: fp16,
            algorithm,
            converted: &self.converted,
        };
        let context = factory.private.schedule(|queue| {
            let request = Attach {
                family: factory.families.generate(),
                queue,
                instance: setup.instance,
                physical: setup.physical,
                device: factory.device.handle(),
                instance_proc: setup.instance_proc,
                device_proc: setup.device_proc,
                set_data: Some(factory.set_data),
                sources: [self.images[0], self.images[1]],
                destinations,
                timeline: self.timeline,
                extent,
                capacity: self.capacity as u32,
                sets: self.sets as u32,
                flow: 1.0 / resources.scale,
                performance: u32::from(resources.lighter),
            };
            // SAFETY: every handle belongs to this live device, and the
            // exchange keeps its images longer than the context.
            if let Some(first) = &self.first {
                // SAFETY: lower images belong to this swapchain and outlive every
                // attached context, including a replacement in progress.
                match unsafe { backend::attach_direct(&request, options, first.images()) } {
                    Ok(context) => return Ok(context),
                    Err(vk::Result::ERROR_DEVICE_LOST) => return Err(vk::Result::ERROR_DEVICE_LOST),
                    Err(error) => {
                        log!("framegen-vulkan: first-direct setup failed {error:?}, using private outputs");
                    }
                }
            }
            // SAFETY: the same exchange owns the ordinary private destinations.
            unsafe { backend::attach(&request, options) }
        })?;
        let clock = self.stamps.first().and_then(|s| s.clock);
        log!("framegen-vulkan: attached encoding={:?} fp16={} lossless={} generation_queue={} separate_queue={} packed_output={} g1_timestamps={} real_timestamps={} generation_gpu_trace={} target_timestamps={}",
            color.encoding,
            fp16,
            matches!(options.algorithm, Algorithm::Lossless(_)),
            if factory.display.is_some() { "display" } else if factory.families.caller { "caller" } else { "private" },
            factory.private.copies(), self.packed_output, clock == Some(cadence::Clock::G1),
            clock == Some(cadence::Clock::Real),
            self.stamps.first().is_some_and(|s| s.split), clock == Some(cadence::Clock::Target));
        if self.first.is_some() {
            log!(
                "framegen-vulkan: first-direct backend={} conversion={} capacity={}",
                context.supports_direct(),
                !self.converted.is_empty(),
                self.capacity
            );
        }
        Ok(context)
    }

    pub(super) fn count(&self) -> usize {
        if self.inputs == 0 || (!self.continuous && self.inputs.is_multiple_of(2)) {
            0
        } else {
            self.capacity
        }
    }

    fn run(
        &mut self,
        owner: &Factory,
        extent: vk::Extent2D,
        source: vk::Image,
        plan: Plan,
        fault: Option<Interrupt>,
        mut caller: Option<&mut Caller<'_>>,
    ) -> Result<Option<usize>> {
        let mut count = plan.samples().len();
        let context = self.context.as_ref().ok_or(FAILED)?;
        let (index, signal) = context.source().ok_or(FAILED)?;
        if owner.families.caller != caller.is_some() {
            return Err(FAILED);
        }
        let set = caller.as_ref().map_or(0, |c| c.set);
        let slot = caller.as_ref().map_or(index, |c| c.set);
        let queue = caller.as_ref().map(|c| c.queue);
        self.first_stamp = caller.as_ref().and_then(|c| {
            let mut stamp = *self.stamps.get(set)?;
            let eligible = if let Some(clock) = self.target_clock.as_mut() {
                count != 0
                    && c.time_first
                    && stamp.calibrate(clock, &owner.device, c.time_last && count > 1)
            } else {
                c.time_first && count == self.capacity
            };
            stamp.for_batch(count, eligible, c.trace)
        });
        self.record_source(&owner.device, slot, index, source, extent)?;
        let status = if fault == Some(Interrupt::SourceAllocation) {
            vk::Result::ERROR_OUT_OF_DEVICE_MEMORY
        } else {
            self.submit_source(owner, slot, signal, caller.as_deref_mut())
        };
        if crate::transport::allocation_error(status) {
            // Neither submit was accepted. Keep the old source cursor.
            log!("framegen-vulkan: source allocation failed before submission, presenting real frames");
            return Ok(None);
        }
        status.result()?;
        self.sources[slot].pending = true;
        // The rejection probe has a single set. Set 1 is valid in a live ring.
        let inject = fault == Some(Interrupt::RejectedBatch) && self.inputs == 1;
        let set = if inject { 1 } else { set as u32 };
        // Only try when the actual plan still has generated outputs. Skipped
        // batches, history and failed source submissions never hold an image.
        let mut screen = caller.and_then(|c| Some((c.screen?, c))).filter(|_| {
            let direct = self.context.as_ref().is_some_and(Context::supports_direct);
            count > 0 && fault.is_none() && direct
        });
        let stamp = |on: bool| on.then(Trace::arrival_time).unwrap_or(0);
        let trace = screen.as_ref().is_some_and(|(_, c)| c.trace);
        let asked = stamp(trace);
        let claim = match screen.as_ref().map(|(first, _)| first.claim(owner)) {
            Some(Err(error)) => {
                if error != vk::Result::ERROR_DEVICE_LOST {
                    self.abandon(
                        &owner.device,
                        queue.filter(|_| owner.display.is_none()),
                        signal,
                    )?;
                }
                return Err(error);
            }
            claim => claim.and_then(Result::unwrap_or_default),
        };
        let had = stamp(trace);
        let output = claim.as_ref().map(|c| c.output);
        let scheduled = self.schedule(owner, queue, plan, set, fault, output);
        if let (Some((first, caller)), Some(claim)) = (&mut screen, claim) {
            match scheduled {
                Ok(_) => {
                    let times = [asked, had, stamp(trace)];
                    caller.drawn = Some(first.written(claim, Writer::Generator(times)));
                }
                Err(vk::Result::ERROR_DEVICE_LOST) => {}
                // The backend accepts all outputs in one submit or none.
                Err(_) => first.abandon(owner, claim)?,
            }
        }
        self.release = match scheduled {
            Err(vk::Result::ERROR_INITIALIZATION_FAILED) if inject => {
                // SAFETY: the source was accepted, and the provider submitted
                // nothing for this set.
                let released = unsafe { self.context.as_mut().ok_or(FAILED)?.abandon()? };
                if released != signal {
                    return Err(FAILED);
                }
                count = 0;
                log!("framegen-vulkan: rejected batch abandoned source={signal}");
                released
            }
            Err(error)
                if error != vk::Result::ERROR_DEVICE_LOST
                    && owner.backend.as_ref().is_some_and(Setup::live) =>
            {
                self.abandon(
                    &owner.device,
                    queue.filter(|_| owner.display.is_none()),
                    signal,
                )?;
                return Ok(None);
            }
            Ok(_) if inject => return Err(FAILED),
            other => other?,
        };
        self.inputs += 1;
        self.generated += count as u64;
        self.outputs = Outputs {
            source: signal,
            count,
        };
        if count != 0 && self.outputs.ready()? != self.release {
            return Err(FAILED);
        }
        Ok(Some(count))
    }

    /// Record the copy of the application's image into the exchange.
    fn record_source(
        &mut self,
        d: &ash::Device,
        slot: usize,
        index: usize,
        source: vk::Image,
        extent: vk::Extent2D,
    ) -> Result<()> {
        // The first source also stands in for its missing predecessor.
        let targets = if self.inputs == 0 {
            &self.images[..2]
        } else {
            &self.images[index..=index]
        };
        let slot = &mut self.sources[slot];
        // SAFETY: the fence proves that the command buffer is unused. Its
        // pool matches the selected source family, and all images are live.
        unsafe {
            if slot.pending {
                d.wait_for_fences(&[slot.fence], true, TIMEOUT)?;
                d.reset_fences(&[slot.fence])?;
                slot.pending = false;
            }
            d.begin_command_buffer(
                slot.command,
                &vk::CommandBufferBeginInfo::default()
                    .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
            )?;
            if let Some(stamp) = self.first_stamp {
                stamp.before_copy(d, slot.command);
            }
            copy::source(d, slot.command, source, targets, extent);
            if let Some(stamp) = self.first_stamp {
                stamp.copied(d, slot.command);
            }
            d.end_command_buffer(slot.command)
        }
    }

    /// Both paths order the copy after application waits, provider release
    /// and previous output reads, including across alternating callers.
    fn submit_source(
        &mut self,
        owner: &Factory,
        slot: usize,
        signal: u64,
        caller: Option<&mut Caller<'_>>,
    ) -> vk::Result {
        let slot = &self.sources[slot];
        let submit = owner.device.fp_v1_0().queue_submit;
        if let Some(caller) = caller {
            // SAFETY: the caller holds access to its queue. The slot was
            // just recorded, and its fence is unsignaled.
            let mut issue = || unsafe {
                caller.source(
                    submit,
                    slot.command,
                    slot.fence,
                    self.timeline,
                    self.release,
                    signal,
                )
            };
            let status = if owner.display.is_some() {
                owner
                    .private
                    .schedule(|_| issue().result())
                    .err()
                    .unwrap_or(vk::Result::SUCCESS)
            } else {
                issue()
            };
            if status == vk::Result::SUCCESS {
                self.caller_sources += 1;
            }
            return status;
        }
        let semaphores = [self.timeline];
        let waits = [self.release];
        let signals = [signal];
        let commands = [slot.command];
        let mut timeline = vk::TimelineSemaphoreSubmitInfo::default()
            .wait_semaphore_values(&waits)
            .signal_semaphore_values(&signals);
        let info = vk::SubmitInfo::default()
            .push_next(&mut timeline)
            .wait_semaphores(&semaphores)
            .wait_dst_stage_mask(&[vk::PipelineStageFlags::ALL_COMMANDS])
            .command_buffers(&commands)
            .signal_semaphores(&semaphores);
        // SAFETY: as above, on the private queue that this device owns.
        crate::transport::retry_allocation(|| unsafe {
            owner.private.submit(submit, &info, slot.fence)
        })
    }

    /// Submit the generation. The caller's queue is never kept across
    /// present calls.
    fn schedule(
        &mut self,
        owner: &Factory,
        queue: Option<vk::Queue>,
        plan: Plan,
        set: u32,
        fault: Option<Interrupt>,
        first: Option<backend::DirectOutput>,
    ) -> Result<u64> {
        let context = self.context.as_mut().ok_or(FAILED)?;
        // SAFETY: the source copy was accepted and signals the value that the
        // provider waits for. The caller or the lock holds the queue.
        let mut submit = |queue| unsafe {
            match fault {
                Some(Interrupt::ProviderSubmit) => {
                    fault::reject(|| context.schedule(queue, plan, set))
                }
                _ => context.schedule_direct(
                    queue,
                    plan,
                    set,
                    first,
                    self.first_stamp.and_then(cadence::Stamp::command),
                    self.first_stamp.and_then(cadence::Stamp::last_command),
                ),
            }
        };
        match queue {
            Some(queue) if owner.display.is_none() => submit(queue),
            _ => owner.private.schedule(submit),
        }
    }

    /// The source was accepted, but its generation was not. Only the provider
    /// knows if the prepass or any outputs were submitted afterwards.
    fn abandon(&mut self, d: &ash::Device, queue: Option<vk::Queue>, signal: u64) -> Result<()> {
        // SAFETY: the source copy was accepted and signals this value.
        match unsafe { self.context.as_mut().ok_or(FAILED)?.abandon() } {
            Ok(value) if value == signal => {
                self.release = value;
                self.inputs += 1;
                log!("framegen-vulkan: provider rejected before submission, abandoned source={value}");
            }
            Ok(_) => return Err(FAILED),
            Err(vk::Result::ERROR_DEVICE_LOST) => return Err(vk::Result::ERROR_DEVICE_LOST),
            Err(_) => {
                self.quarantined = true;
                // A partial batch has no reliable completion fence. Drain it
                // while the caller still owns this queue. Private queues
                // drain on retirement.
                if let Some(queue) = queue {
                    // SAFETY: the caller holds access to its live queue.
                    unsafe { d.queue_wait_idle(queue)? };
                }
                log!("framegen-vulkan: provider quarantined until swapchain retirement");
            }
        }
        Ok(())
    }

    pub(super) unsafe fn free(self, d: &ash::Device) {
        // SAFETY: only after device drain, loss or unpublished setup.
        unsafe {
            if let Some(context) = self.context {
                context.close();
                log!(
                    "framegen-vulkan: provider inputs={} generated={} release={}",
                    self.inputs,
                    self.generated,
                    self.release
                );
            }
            if self.caller_sources != 0 {
                log!(
                    "framegen-vulkan: caller source copies={}",
                    self.caller_sources
                );
            }
            self.handles.free(d);
        }
    }
}

pub(super) enum Exchange {
    Scripted(Box<Generator>),
    Live(Box<Live>),
}

impl Exchange {
    pub(super) fn create(
        factory: &Factory,
        setup: &Setup,
        app: &vk::SwapchainCreateInfoKHR<'_>,
        color: Color,
        first: Option<Arc<First>>,
    ) -> Result<Self> {
        if let Some(profiles) = &setup.profiles {
            let live = Live::new(factory, setup, profiles, app, color, first)?;
            return Ok(Self::Live(Box::new(live)));
        }
        let multiplier = match setup.capacity {
            1 => Multiplier::Two,
            2 => Multiplier::Three,
            3 => Multiplier::Four,
            4 => Multiplier::Five,
            _ => return Err(UNSUPPORTED),
        };
        Generator::create(
            factory,
            setup,
            color,
            app.image_extent,
            Resources {
                optical_flow: true,
                dll: 0,
                multiplier,
                scale: 1.,
                lighter: false,
                target: 0,
            },
            Some(Algorithm::OpticalFlow {
                support: Support::PLAIN,
            }),
            None,
        )
        .map(Box::new)
        .map(Self::Scripted)
    }

    fn active(&self) -> &Generator {
        match self {
            Self::Scripted(g) => g,
            Self::Live(live) => live.runtime.active(),
        }
    }

    /// The worker has joined. A source may have been accepted even when no
    /// real copy could be submitted, and a skipped output or a history-only
    /// batch may still use the exchange on the caller queue.
    pub(super) unsafe fn drain(&mut self, device: &ash::Device) -> Result<()> {
        let generator = match self {
            Self::Scripted(g) => g,
            Self::Live(live) => live.runtime.active_mut(),
        };
        for slot in generator.sources.iter().filter(|s| s.pending) {
            // SAFETY: a live fence of this device with a submitted signal.
            unsafe { device.wait_for_fences(&[slot.fence], true, TIMEOUT)? };
        }
        match &mut generator.context {
            Some(context) => context.drain(Duration::from_nanos(TIMEOUT)),
            None => Ok(()),
        }
    }

    pub(super) unsafe fn free(self, d: &ash::Device) {
        // SAFETY: every context is either unused or externally drained.
        unsafe {
            match self {
                Self::Scripted(g) => g.free(d),
                Self::Live(live) => live.free(d),
            }
        }
    }
}

impl Direct {
    pub(super) fn generate(
        &mut self,
        index: u32,
        caller: Option<&mut Caller<'_>>,
    ) -> Result<usize> {
        let generator = self.resources.generator.as_mut().ok_or(FAILED)?;
        let previous = self
            .copies
            .checked_sub(1)
            .map(|i| self.resources.slots[slot_for(i)].copy);
        let source = self.resources.sources[index as usize];
        match generator {
            Exchange::Scripted(g) => g
                .run(
                    &self.owner,
                    self.extent,
                    source,
                    Plan::fixed(g.count()).map_err(|_| FAILED)?,
                    self.interrupt,
                    None,
                )?
                .ok_or(vk::Result::ERROR_OUT_OF_DEVICE_MEMORY),
            Exchange::Live(live) => {
                let fault = if matches!(
                    self.interrupt,
                    Some(Interrupt::SourceAllocation | Interrupt::ProviderSubmit)
                ) && self.copies >= 9
                {
                    self.interrupt.take()
                } else {
                    None
                };
                live.run(
                    &self.owner,
                    self.extent,
                    source,
                    Previous::Fence(previous),
                    fault,
                    caller,
                )
            }
        }
    }

    pub(super) fn copy_generated(
        &mut self,
        acquire: vk::PFN_vkAcquireNextImageKHR,
        handle: vk::SwapchainKHR,
        slot: usize,
        batch: Option<&Generated>,
        ends: bool,
        look: &mut super::Look<'_>,
    ) -> Result<(Request, bool)> {
        let local;
        let batch = match batch {
            Some(batch) => batch,
            None => {
                local = self
                    .resources
                    .generator
                    .as_ref()
                    .ok_or(FAILED)?
                    .active()
                    .snapshot(0);
                &local
            }
        };
        let waits = [batch.outputs.value(slot)?, 0];
        let end = batch.outputs.ready()?;
        let released = batch.timeline;
        let (copy, suboptimal) = self.prepare(acquire, handle, batch.images[slot], true, look)?;
        let semaphores = [released, copy.acquired];
        let commands = [copy.command];
        let separate = self.copy_lane() == super::Lane::Copy;
        let send = |release: Option<(vk::Semaphore, u64)>| {
            let (handle, value) = release.unwrap_or_default();
            let (signals, values) = ([copy.copied, handle], [0, value]);
            let count = 1 + usize::from(release.is_some());
            let mut timeline = vk::TimelineSemaphoreSubmitInfo::default()
                .wait_semaphore_values(&waits)
                .signal_semaphore_values(&values[..count]);
            let submit = vk::SubmitInfo::default()
                .push_next(&mut timeline)
                .wait_semaphores(&semaphores)
                .wait_dst_stage_mask(&[vk::PipelineStageFlags::ALL_COMMANDS; 2])
                .command_buffers(&commands)
                .signal_semaphores(&signals[..count]);
            // SAFETY: wait independently for generation and lower acquisition.
            // Only a subsequent real copy can consume the pending source job.
            crate::transport::retry_allocation(|| unsafe {
                let lower = self.owner.device.fp_v1_0().queue_submit;
                if separate {
                    // The copy fence covers the generated read.
                    return self.owner.private.submit_copy(lower, &submit, copy.fence);
                }
                self.owner.private.submit(lower, &submit, copy.fence)
            })
        };
        // A real copy releases every generated image read before it. Without
        // one the last generated copy has to, or the next batch in this set
        // would overwrite an image that is still being read.
        if ends && separate {
            self.pool.order(super::Lane::Copy, |handle, value| {
                send(Some((handle, value)))
            })
        } else {
            send(None)
        }
        .result()?;
        // SAFETY: the timeline and the copy fence are live.
        unsafe {
            // Only the explicit measurement waits here. Observe the first
            // fence before reading the last timeline value a second time.
            if let Some(stats) = &mut self.resources.overlap {
                let device = &self.owner.device;
                if device.get_semaphore_counter_value(released)? < end {
                    stats.queued += 1;
                    if slot == 0 {
                        match device.wait_for_fences(&[copy.fence], true, 50_000_000) {
                            Ok(()) => {
                                stats.completed +=
                                    u64::from(device.get_semaphore_counter_value(released)? < end)
                            }
                            Err(vk::Result::TIMEOUT) => stats.timeouts += 1,
                            Err(e) => return Err(e),
                        }
                    }
                }
            }
        }
        self.copied(handle, copy.index, copy.copied, suboptimal)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retiring_a_generator_checks_abandoned_source_fences() {
        let mut generator = Generator::default();
        generator.sources[0].pending = true;
        generator.sources[0].fence = vk::Fence::from_raw(17);
        assert_eq!(
            generator.ready(|f| {
                assert_eq!(f.as_raw(), 17);
                Ok(false)
            }),
            Ok(false)
        );
        let lost = vk::Result::ERROR_DEVICE_LOST;
        assert_eq!(generator.ready(|_| Err(lost)), Err(lost));
        assert_eq!(generator.ready(|_| Ok(true)), Ok(true));
    }

    #[test]
    fn a_failed_first_attachment_leaves_the_exchange_unused_and_retirable() {
        let mut generator = Generator::default();
        assert_eq!(generator.ready(|_| unreachable!()), Ok(true));
        for error in [
            vk::Result::ERROR_OUT_OF_DEVICE_MEMORY,
            vk::Result::ERROR_OUT_OF_HOST_MEMORY,
            vk::Result::ERROR_INITIALIZATION_FAILED,
        ] {
            assert_eq!(generator.ensure_attached(|_| Err(error)), Ok(false));
            assert!(generator.context.is_none());
            assert_eq!(generator.ready(|_| unreachable!()), Ok(true));
            assert_eq!((generator.inputs, generator.release), (0, 0));
            assert!(generator.sources.iter().all(|slot| !slot.pending));
        }
        let lost = vk::Result::ERROR_DEVICE_LOST;
        assert_eq!(generator.ensure_attached(|_| Err(lost)), Err(lost));
    }

    #[test]
    fn submitted_sets_keep_their_images_and_exact_signal_after_the_next_schedule() {
        for capacity in 1..=4 {
            let mut generator = Generator {
                capacity,
                images: (1..=2 + 3 * capacity)
                    .map(|i| vk::Image::from_raw(i as u64))
                    .collect(),
                ..Default::default()
            };
            let mut packets = Vec::new();
            for set in 0..3 {
                generator.outputs = Outputs {
                    source: 10 * set as u64 + 1,
                    count: capacity,
                };
                packets.push(generator.snapshot(set));
            }
            for (set, packet) in packets.iter().enumerate() {
                for pass in 0..capacity {
                    assert_eq!(
                        packet.images[pass].as_raw(),
                        (3 + capacity * set + pass) as u64
                    );
                    assert_eq!(packet.output(pass), Ok((10 * set + 2 + pass) as u64));
                }
                assert_eq!(packet.output(capacity), Err(FAILED));
                assert_eq!(packet.ready(), Ok((10 * set + 1 + capacity) as u64));
            }
        }
    }

    #[test]
    fn host_observes_the_batch_and_gpu_waits_for_each_output() {
        for count in 0..=4 {
            let outputs = Outputs {
                source: 0x1_0000_0001,
                count,
            };
            for slot in 0..count {
                assert_eq!(outputs.value(slot), Ok(0x1_0000_0002 + slot as u64));
            }
            assert_eq!(outputs.value(count), Err(FAILED));
            assert_eq!(
                outputs.ready(),
                if count == 0 {
                    Err(FAILED)
                } else {
                    Ok(0x1_0000_0001 + count as u64)
                }
            );
        }
        assert_eq!(
            Outputs {
                source: u64::MAX,
                count: 1
            }
            .value(0),
            Err(FAILED)
        );
    }
}
