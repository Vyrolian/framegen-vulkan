// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Decides whether a swapchain can be managed, and builds it.
use super::first::{Ahead, Uses};
use super::{
    aim, dmabuf, generation, gpu, output, present, slots, support, vk, Arc, AtomicBool, Direct,
    Interrupt, Ordering, Pool, Private, Profiles, Result, Route, Scheduled, State, Status, Storage,
    Worker, FAILED, MUTABLE, PRESENT_ID2, PRESENT_TIMING, PRESENT_WAIT2, UNSUPPORTED,
};
use crate::{
    device::Created, feed::Feed, layout::Layouts, loader, private::Timeline, registry::Registry,
    transport::Commands, wsi,
};
use fgvk_policy::{profile::CopyMode, tuning::Rule};
use std::{mem, ptr, sync::Mutex, time::Duration};

// Surface-specific queue views share one logical device. Only device loss
// survives swapchain replacement. A newly created device gets a fresh flag.
#[derive(Default, Clone)]
pub(in crate::layer::swapchain) struct Health(Arc<AtomicBool>);

impl Health {
    pub(in crate::layer::swapchain) fn observe(&self, status: Status) {
        if status == Status::ERROR_DEVICE_LOST {
            self.0.store(true, Ordering::Release);
        }
    }

    pub(in crate::layer::swapchain) fn lost(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

#[cfg(test)]
#[test]
fn device_loss_survives_replacement_but_not_device_recreation() {
    let device = Health::default();
    let surface = device.clone();
    for status in [
        Status::SUBOPTIMAL_KHR,
        Status::ERROR_OUT_OF_DATE_KHR,
        Status::ERROR_SURFACE_LOST_KHR,
    ] {
        surface.observe(status);
        assert!(!device.lost());
    }
    surface.observe(Status::ERROR_DEVICE_LOST);
    device.observe(Status::SUCCESS);
    assert!(device.lost());
    assert!(!Health::default().lost());
}

/// Whether the application's own images can stand in for the driver's: it can
/// fill them, and needs nothing that an ordinary image does not offer.
fn drawable(usage: vk::ImageUsageFlags) -> bool {
    use vk::ImageUsageFlags as Usage;
    let fill = Usage::COLOR_ATTACHMENT | Usage::TRANSFER_DST | Usage::STORAGE;
    let read = Usage::TRANSFER_SRC | Usage::SAMPLED | Usage::INPUT_ATTACHMENT;
    // Zink can sample the colour attachment while drawing. The game's
    // images retain its usage flags, including the feedback loop.
    let feedback = Usage::ATTACHMENT_FEEDBACK_LOOP_EXT;
    usage.intersects(fill)
        && (fill | read | feedback).contains(usage)
        && (!usage.contains(feedback)
            || (usage.contains(Usage::COLOR_ATTACHMENT)
                && usage.intersects(Usage::SAMPLED | Usage::INPUT_ATTACHMENT)))
}

#[cfg(test)]
#[test]
fn a_game_may_read_the_images_it_draws() {
    use vk::ImageUsageFlags as Usage;
    // Path of Exile 2 asks for these.
    assert!(drawable(
        Usage::TRANSFER_SRC | Usage::SAMPLED | Usage::COLOR_ATTACHMENT
    ));
    assert!(drawable(Usage::TRANSFER_DST) && drawable(Usage::STORAGE | Usage::SAMPLED));
    assert!(!drawable(Usage::SAMPLED | Usage::TRANSFER_SRC));
    assert!(!drawable(
        Usage::COLOR_ATTACHMENT | Usage::DEPTH_STENCIL_ATTACHMENT
    ));
}

#[cfg(test)]
#[test]
fn zink_colour_feedback_keeps_the_other_usage_checks() {
    use vk::ImageUsageFlags as Usage;
    let feedback = Usage::ATTACHMENT_FEEDBACK_LOOP_EXT;
    let colour = feedback | Usage::COLOR_ATTACHMENT;
    let zink = colour
        | Usage::TRANSFER_SRC
        | Usage::TRANSFER_DST
        | Usage::SAMPLED
        | Usage::INPUT_ATTACHMENT;
    assert!(drawable(zink));
    assert!(drawable(colour | Usage::SAMPLED));
    assert!(drawable(colour | Usage::INPUT_ATTACHMENT));
    assert!(!drawable(colour | Usage::TRANSFER_SRC));
    assert!(!drawable(feedback | Usage::STORAGE | Usage::SAMPLED));
    assert!(!drawable(zink | Usage::TRANSIENT_ATTACHMENT));
}

/// # Safety
/// The physical device must belong to this live instance.
unsafe fn memory_properties(
    instance: &loader::Instance,
    physical: vk::PhysicalDevice,
) -> Result<vk::PhysicalDeviceMemoryProperties> {
    // SAFETY: the caller supplies the handles. The name selects the type.
    unsafe {
        let raw = (instance.get_proc)(
            instance.handle,
            c"vkGetPhysicalDeviceMemoryProperties".as_ptr(),
        )
        .ok_or(FAILED)?;
        let query = mem::transmute::<
            unsafe extern "system" fn(),
            vk::PFN_vkGetPhysicalDeviceMemoryProperties,
        >(raw);
        let mut memory = vk::PhysicalDeviceMemoryProperties::default();
        query(physical, &mut memory);
        Ok(memory)
    }
}

/// Tell the driver's latency tools that this queue is not the game's own.
///
/// # Safety
/// The queue must belong to this live device, which enabled low latency.
unsafe fn mark_out_of_band(lower: &loader::Device, queue: vk::Queue) {
    // SAFETY: the caller supplies the handles. The name selects the type.
    unsafe {
        let name = c"vkQueueNotifyOutOfBandNV".as_ptr();
        if let Some(notify) = (lower.get_proc)(lower.handle, name) {
            let notify = mem::transmute::<
                unsafe extern "system" fn(),
                vk::PFN_vkQueueNotifyOutOfBandNV,
            >(notify);
            super::super::reflex::mark_queue(notify, queue);
        }
    }
}

/// The failure that a test run asks for.
fn probe_fault() -> Option<Interrupt> {
    Some(match std::env::var("FGVK_RUST_PROBE_FAULT").as_deref() {
        Ok("acquired") => Interrupt::Acquired,
        Ok("late") => Interrupt::Late,
        Ok("generated-backend") => Interrupt::ProviderSubmit,
        Ok("generated-recovery") => Interrupt::SourceAllocation,
        Ok("generated-reject") => Interrupt::RejectedBatch,
        Ok("copied" | "batch-failure" | "generated-failure") => Interrupt::Copied,
        Ok("cancelled" | "ahead") => Interrupt::Cancelled,
        Ok("enqueued") => Interrupt::Enqueued,
        Ok("suboptimal") => Interrupt::Suboptimal,
        Ok("retry") => Interrupt::Retry,
        Ok("drain") => Interrupt::Drain,
        _ => return None,
    })
}

/// The presents per batch that a test run asks for.
fn probe_group() -> Result<Option<usize>> {
    match std::env::var("FGVK_RUST_PROBE_BATCH") {
        Ok(value) => value
            .parse()
            .ok()
            .filter(|n| (2..=slots::MAX).contains(n))
            .map(Some)
            .ok_or(UNSUPPORTED),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(_) => Err(UNSUPPORTED),
    }
}

/// The queue families that make one swapchain's outputs.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Families {
    /// Generation, presentation and optionally a separate copy family.
    indices: [u32; 3],
    count: usize,
    /// The game's own queue generates, in its present calls. Without a
    /// launcher, in a test, a private one does.
    pub(super) caller: bool,
}

impl Families {
    pub(super) fn new(generate: u32, copy: u32, caller: bool) -> Self {
        Self {
            indices: [generate, copy, copy],
            count: if generate == copy { 1 } else { 2 },
            caller,
        }
    }

    pub(super) fn copying_on(mut self, family: u32) -> Self {
        debug_assert!(self.caller && self.count == 2 && !self.indices.contains(&family));
        self.indices[2] = family;
        self.count = 3;
        self
    }

    pub(super) fn separate_copy(&self) -> bool {
        self.count == 3
    }

    /// Use the actual route, including a failed separate queue or placement request.
    fn copy_mode(&self, requested: CopyMode, places: bool, nvidia: bool) -> CopyMode {
        if self.distinct().is_none() || places {
            CopyMode::Graphics
        } else if !self.separate_copy() {
            CopyMode::Compute
        } else if nvidia && requested != CopyMode::Transfer {
            CopyMode::Encode
        } else {
            CopyMode::Transfer
        }
    }

    pub(super) fn generate(&self) -> u32 {
        self.indices[0]
    }

    pub(super) fn copy(&self) -> u32 {
        self.indices[2]
    }

    /// The family that reads the game's images for the generator.
    pub(super) fn source(&self) -> u32 {
        self.indices[usize::from(!self.caller)]
    }

    /// All families that share images on this route.
    pub(super) fn distinct(&self) -> Option<&[u32]> {
        (self.count > 1).then_some(&self.indices[..self.count])
    }
}

#[test]
fn display_images_follow_the_effective_queue() {
    use CopyMode::*;
    let compute = Families::new(0, 1, true);
    let separate = compute.copying_on(2);
    for requested in [Auto, Transfer, Compute, Graphics, Encode] {
        assert_eq!(compute.copy_mode(requested, false, true), Compute);
        assert_eq!(compute.copy_mode(requested, true, false), Graphics);
        assert_eq!(
            Families::new(0, 0, true).copy_mode(requested, false, true),
            Graphics
        );
    }
    assert_eq!(separate.copy_mode(Auto, false, false), Transfer);
    assert_eq!(separate.copy_mode(Auto, false, true), Encode);
    assert_eq!(separate.copy_mode(Transfer, false, true), Transfer);
    assert_eq!(separate.copy_mode(Encode, false, true), Encode);
}

#[derive(Clone)]
pub(in crate::layer::swapchain) struct Factory {
    pub(super) parent: Option<(loader::Instance, vk::PhysicalDevice)>,
    pub(in crate::layer::swapchain) display: Option<Arc<super::isolation::Display>>,
    pub(in crate::layer::swapchain) health: Health,
    pub(super) families: Families,
    /// Screen images that are held ahead on this lower swapchain.
    pub(super) first_slots: usize,
    /// Lower images support Sleet's optional packed HDR10 storage writes.
    pub(super) packed: bool,
    /// What they are for.
    pub(super) uses: Uses,
    /// The window that the layer presents on by itself, for this swapchain only.
    pub(super) claim: Option<dmabuf::Claim>,
    /// Compute presentation that the driver does not advertise.
    pub(in crate::layer::swapchain) unadvertised: bool,
    /// The device can present at absolute times.
    pub(super) timed: bool,
    /// The device enabled the extensions for direct output.
    pub(super) dma_buf: bool,
    pub(super) get_proc: vk::PFN_vkGetDeviceProcAddr,
    pub(super) interrupt: Arc<Mutex<Option<Interrupt>>>,
    pub(super) device: ash::Device,
    pub(super) host: Option<support::Host>,
    /// Follows the game's submissions.
    pub(in crate::layer::swapchain) feed: Arc<Feed>,
    pub(super) clock: Option<gpu::Clock>,
    pub(super) support: support::Queries,
    /// How late a wait in the driver can end.
    pub(super) lateness: Duration,
    pub(super) memory: vk::PhysicalDeviceMemoryProperties,
    pub(super) queues: Vec<vk::Queue>,
    /// Includes non-presenting families such as the game's upload queue.
    pub(super) application_families: Vec<u32>,
    /// The application presents from another queue family. Shared by all
    /// swapchains of the device, whose later ones stay native.
    pub(super) foreign: Arc<AtomicBool>,
    /// The family of the game's work queue.
    pub(super) graphics: u32,
    /// The family of the private worker, or `graphics` without one.
    pub(super) compute: u32,
    /// Only the compute WSI route uses this additional family.
    pub(super) wsi_copy: Option<u32>,
    pub(super) private_graphics: bool,
    pub(super) set_data: loader::SetDeviceData,
    pub(in crate::layer::swapchain) private: Arc<Private>,
    pub(super) deferred: bool,
    pub(super) independent: bool,
    /// The device can create display images without compression.
    pub(super) uncompressed: bool,
    pub(super) group_size: Option<usize>,
    pub(super) backend: Option<generation::Setup>,
    pub(super) layouts: Arc<Layouts>,
}

impl Factory {
    /// Copies on RADV's transfer queue need display images without compression
    /// on cards where the device was created with the control for it.
    pub(in crate::layer::swapchain) fn uncompressed(&self) -> bool {
        self.families.separate_copy() && self.uncompressed
    }

    pub(in crate::layer::swapchain) unsafe fn new(
        instance: &loader::Instance,
        physical: vk::PhysicalDevice,
        created: &Created,
        layouts: Arc<Layouts>,
        independent: bool,
        profiles: Option<Profiles>,
        gpu_enabled: bool,
    ) -> Result<Arc<Self>> {
        let queues = created.queues.as_ref().ok_or(UNSUPPORTED)?;
        let present = queues.private_present().ok_or(UNSUPPORTED)?;
        // The optical flow runs on the presenting queue of the application, so
        // compute output works without a private graphics queue.
        let family = queues.work.location.family;
        if !created.maintenance
            || !created.timeline
            || (!independent && queues.application.len() != 1)
            || queues.graphics.is_some_and(|q| q.location.family != family)
            || (queues.graphics.is_none() && (!independent || present.location.family == family))
        {
            return Err(UNSUPPORTED);
        }
        let lower = &created.device;
        // SAFETY: use the parent and device's downstream dispatch exclusively.
        unsafe {
            let memory = memory_properties(instance, physical)?;
            let device = ash::Device::load_with(
                |name| {
                    (lower.get_proc)(lower.handle, name.as_ptr())
                        .map_or(ptr::null(), |f| f as *const _)
                },
                lower.handle,
            );
            let shared = !independent
                && std::env::var("FGVK_RUST_PROBE_FAULT").as_deref() == Ok("generated-shared");
            let worker = queues.worker.filter(|_| !shared);
            // Allocate the shared private graphics tail lazily.
            let wsi_copy = queues.copy.map(|q| q.location.family);
            let private = Arc::new(
                Private::create(lower.handle, present.handle, worker.map(|q| q.handle), None)
                    .with_wsi_copy(queues.copy.map(|q| q.handle)),
            );
            if created.reflex {
                mark_out_of_band(lower, worker.unwrap_or(present).handle);
                // The driver must not count private copies as game work.
                if let Some(copy) = queues.copy {
                    mark_out_of_band(lower, copy.handle);
                }
            }
            let (interrupt, group_size) = if independent {
                (None, None)
            } else {
                (probe_fault(), probe_group()?)
            };
            let backend = generation::Setup::new(
                instance,
                physical,
                lower,
                created.cadence_period,
                group_size,
                independent,
                profiles,
            )?;
            let group_size = backend
                .as_ref()
                .map(|setup| setup.capacity + 1)
                .or(group_size);
            let compute = worker.unwrap_or(present).location.family;
            let support = support::Queries::load(instance, physical)?;
            // Setup enabled timelines on this device.
            let feed = Arc::new(Feed::new(
                device.handle(),
                device.fp_v1_0().create_semaphore,
                device.fp_v1_0().destroy_semaphore,
                device.fp_v1_2().get_semaphore_counter_value,
            ));
            Ok(Arc::new(Self {
                backend,
                group_size,
                parent: Some((*instance, physical)),
                display: None,
                health: Health::default(),
                families: Families::new(compute, family, false),
                first_slots: 0,
                packed: false,
                uses: Uses::default(),
                claim: None,
                unadvertised: false,
                timed: created.timed,
                dma_buf: queues.dma_buf,
                get_proc: lower.get_proc,
                host: support::Host::load(instance, physical, lower),
                feed,
                clock: if gpu_enabled {
                    gpu::Clock::load(
                        instance,
                        physical,
                        lower,
                        [family, compute],
                        wsi_copy,
                        created.host_query_reset,
                    )
                } else {
                    None
                },
                interrupt: Arc::new(Mutex::new(interrupt)),
                device,
                lateness: support.lateness(),
                support,
                memory,
                queues: queues
                    .application
                    .iter()
                    .filter(|q| q.location.family == family)
                    .map(|q| q.handle)
                    .collect(),
                application_families: queues.families.iter().map(|q| q.family).collect(),
                foreign: Arc::default(),
                graphics: family,
                compute,
                wsi_copy,
                private_graphics: queues.graphics.is_some(),
                set_data: lower.set_data,
                private,
                independent,
                uncompressed: created.uncompressed,
                deferred: independent
                    || std::env::var("FGVK_RUST_PROBE_WORKER").as_deref() == Ok("1"),
                layouts,
            }))
        }
    }

    /// # Safety
    /// The original create chain and all referenced arrays must remain
    /// readable throughout preparation.
    pub(in crate::layer::swapchain) unsafe fn prepare(
        &self,
        state: &State,
        app: &vk::SwapchainCreateInfoKHR<'_>,
    ) -> Result<super::mailbox::Modes> {
        let flags = if self.independent {
            PRESENT_ID2 | PRESENT_WAIT2 | PRESENT_TIMING | MUTABLE
        } else {
            0
        };
        if self.foreign.load(Ordering::Acquire) {
            return Err(UNSUPPORTED);
        }
        if !self
            .backend
            .as_ref()
            .is_none_or(generation::Setup::startable)
        {
            log!("framegen-vulkan: this GPU or its driver cannot run the built-in optical flow, which needs Vulkan 1.3 and subgroups of 32. Select Lossless Scaling and restart the game");
            return Err(UNSUPPORTED);
        }
        if self.independent {
            generation::color::Color::classify(app, state.origins.wine_wayland(app.surface))?;
        } else if !matches!(
            app.image_format,
            vk::Format::B8G8R8A8_UNORM | vk::Format::R8G8B8A8_UNORM
        ) || app.image_color_space != vk::ColorSpaceKHR::SRGB_NONLINEAR
        {
            return Err(UNSUPPORTED);
        }
        // Generated pictures carry opaque alpha.
        if app.composite_alpha.intersects(
            vk::CompositeAlphaFlagsKHR::PRE_MULTIPLIED
                | vk::CompositeAlphaFlagsKHR::POST_MULTIPLIED,
        ) || app.image_array_layers != 1
            || app.flags.as_raw() & !flags != 0
            || app.image_sharing_mode != vk::SharingMode::EXCLUSIVE
            || !drawable(app.image_usage)
            || (!self.independent && !app.p_next.is_null())
            || !(2..=8).contains(&app.min_image_count)
        {
            return Err(UNSUPPORTED);
        }
        // The application's images need the same formats as the driver's.
        // SAFETY: the original creation chain is live.
        if app.flags.as_raw() & MUTABLE != 0 && unsafe { support::view_formats(app) }.is_empty() {
            return Err(UNSUPPORTED);
        }
        if self.group_size.is_some_and(|count| {
            !self.deferred || (self.backend.is_none() && count > app.min_image_count as usize)
        }) {
            return Err(UNSUPPORTED);
        }
        if state.release_images().is_none() {
            return Err(UNSUPPORTED);
        }
        // SAFETY: the original creation chain and all its arrays remain
        // live through publication. Only owned modes enter the mapping.
        let modes = unsafe { output::id::declared_modes(app)? };
        self.support.check(app).map_err(|status| match status {
            // Extra transfer usage is a layer requirement alone.
            Status::ERROR_FORMAT_NOT_SUPPORTED => UNSUPPORTED,
            other => other,
        })?;
        let prefer_mailbox = self
            .backend
            .as_ref()
            .is_some_and(generation::Setup::prefer_mailbox)
            && (app.present_mode == vk::PresentModeKHR::IMMEDIATE
                || modes.contains(&vk::PresentModeKHR::IMMEDIATE))
            && state.origins.wayland(app.surface)
            && self.support.allows_mailbox(app, &modes);
        Ok(super::mailbox::Modes {
            declared: modes,
            prefer_mailbox,
        })
    }

    /// The source copies use graphics commands on the presenting queue. Ask
    /// an application that presents elsewhere for a native swapchain instead.
    pub(super) fn foreign(&self, call: &present::Managed<'_>) -> bool {
        let foreign = self.independent && !self.queues.contains(&call.queue);
        if foreign && !self.foreign.swap(true, Ordering::AcqRel) {
            log!("framegen-vulkan: the application presents from another queue family, continuing without frame generation");
        }
        foreign
    }

    /// The stage for presents at absolute times, if this surface has them.
    pub(in crate::layer::swapchain) fn timed_stage(&self, surface: vk::SurfaceKHR) -> Option<u32> {
        (self.timed && self.claim.is_none())
            .then(|| self.support.timed_stage(surface))
            .flatten()
    }

    /// Mixed output shares images across the generating, copying and
    /// presenting families. Copies on these routes only move bytes.
    pub(in crate::layer::swapchain) fn split(&self) -> Option<&[u32]> {
        self.families.distinct().filter(|_| self.families.caller)
    }

    pub(in crate::layer::swapchain) fn transport(&self) -> Option<&Arc<dmabuf::Transport>> {
        self.claim.as_ref().map(|claim| &claim.transport)
    }

    pub(super) fn copy_mode(&self, requested: CopyMode, places: bool) -> CopyMode {
        self.families.copy_mode(
            requested,
            places,
            self.families.separate_copy() && self.support.proprietary_nvidia(),
        )
    }

    fn image_settings(&self, places: bool) -> support::DisplayImages {
        use Rule::*;
        let Some(backend) = &self.backend else {
            return support::DisplayImages {
                total: 0,
                generated: 3,
            };
        };
        let rules = backend.tuning().rules;
        let (total, generated) = match self.copy_mode(backend.requested_copy(), places) {
            CopyMode::Transfer => (TotalTransfer, ReservedTransfer),
            CopyMode::Compute => (TotalCompute, ReservedCompute),
            CopyMode::Graphics => (TotalGraphics, ReservedGraphics),
            CopyMode::Encode => (TotalEncode, ReservedEncode),
            CopyMode::Auto => unreachable!("the queue has already been selected"),
        };
        support::DisplayImages {
            total: rules[total].into(),
            generated: rules[generated].into(),
        }
    }

    pub(super) fn generated_slots(&self) -> usize {
        if !self.uses.draws {
            0
        } else if self.uses.places {
            self.first_slots
                .min(self.image_settings(true).generated as usize)
        } else {
            self.first_slots
        }
    }

    /// The reservation budget belongs to the lower swapchain.
    /// Always keep the original virtual image count and source usage.
    pub(in crate::layer::swapchain) fn first_request(
        &self,
        state: &State,
        app: &vk::SwapchainCreateInfoKHR<'_>,
        modes: &[vk::PresentModeKHR],
        allow_packed: bool,
        retry_base: bool,
    ) -> Option<Ahead> {
        let backend = self.backend.as_ref()?;
        if self.transport().is_some() || self.split().is_none() || !self.independent {
            return None;
        }
        let places = backend.places_real();
        let mut settings = self.image_settings(places);
        if retry_base {
            settings.total = 0;
            settings.generated = settings.generated.min(3);
        }
        let draw = if settings.generated == 0 {
            generation::FirstDraw::Disabled
        } else {
            backend.first_draw()
        };
        let packed = allow_packed
            && draw != generation::FirstDraw::Disabled
            && app.image_format == vk::Format::A2B10G10R10_UNORM_PACK32
            && generation::color::Color::classify(app, state.origins.wine_wayland(app.surface))
                .is_ok_and(|color| color.packed_output());
        let wanted = Uses {
            draws: draw.supported(packed),
            places,
        };
        if wanted.count() == 0 {
            return None;
        }
        let used = self.support.output_mode_override(app);
        let used = used.unwrap_or(app.present_mode);
        if !(self.support.mesa_syncobj || self.support.proprietary_nvidia()) {
            return None;
        }
        // Images that cannot be drawn into can still take copies.
        let copies = Uses {
            draws: false,
            ..wanted
        };
        let found = [(wanted, packed), (wanted, false), (copies, false)]
            .into_iter()
            .skip(usize::from(!packed))
            .filter(|(uses, packed)| !uses.draws || draw.supported(*packed))
            .filter(|(uses, _)| uses.count() > 0)
            .find_map(|(uses, packed)| {
                self.support.ahead(app, modes, used, uses, packed, settings)
            });
        let Some(ahead) = found else {
            log!(
                "framegen-vulkan: first direct unavailable format={:?} requested={} mode={:?}",
                app.image_format,
                app.min_image_count,
                used
            );
            return None;
        };
        if !self.first_sync(state, app.surface) {
            log!("framegen-vulkan: first direct unavailable without explicit sync");
            return None;
        }
        Some(ahead)
    }

    fn first_sync(&self, state: &State, surface: vk::SurfaceKHR) -> bool {
        if self.support.mesa_syncobj {
            match state.origins.sampler(surface) {
                Some(sampler) => sampler.has_syncobj(),
                None => state.origins.x11_syncobj(surface),
            }
        } else {
            self.support.proprietary_nvidia() && state.origins.known(surface)
        }
    }

    /// A real frame keeps its image until it is shown. At a target rate that
    /// takes longer, and the application would wait for an image.
    pub(super) fn source_count(&self, app: &vk::SwapchainCreateInfoKHR<'_>) -> u32 {
        let target = self.families.caller && self.backend.as_ref().is_some_and(|b| b.target());
        if target {
            (app.min_image_count + 1).min(8)
        } else {
            app.min_image_count
        }
    }

    pub(in crate::layer::swapchain) fn publish(
        self: &Arc<Self>,
        state: &State,
        handle: vk::SwapchainKHR,
        app: &vk::SwapchainCreateInfoKHR<'_>,
        modes: &super::mailbox::Modes,
        stage: Option<u32>,
        ahead: Option<Ahead>,
    ) -> Result<()> {
        // Creation may dispatch new registry events, so ask again.
        if ahead.is_some() && !self.first_sync(state, app.surface) {
            return Err(UNSUPPORTED);
        }
        let f = self.device.fp_v1_0();
        let commands = Commands {
            timeline: Timeline {
                create: f.create_semaphore,
                destroy: f.destroy_semaphore,
            },
            submit: f.queue_submit,
            counter: self.host.map(|h| h.counter),
            import: self.host.map(|h| h.import),
        };
        if self.host.is_some() {
            // SAFETY: the queue belongs to this timeline-enabled device.
            unsafe { self.private.enable_tail(&commands.timeline) };
        }
        // SAFETY: feature enablement and same-family private queue checked at setup.
        let mut pool =
            unsafe { Pool::create(self.source_count(app), self.private.clone(), None, commands)? };
        let mut owner = self.clone();
        if let Some(ahead) = ahead {
            let owner = Arc::make_mut(&mut owner);
            owner.first_slots = ahead.slots;
            owner.packed = ahead.packed;
            owner.uses = ahead.uses;
            if owner.generated_slots() == owner.first_slots {
                owner.uses.places = false;
            }
        }
        let mut resources = Storage::default();
        let setup = resources
            .allocate(&owner, state, handle, app, &mut pool)
            .and_then(|()| {
                let images = if let Some(crossing) = &pool.crossing {
                    crossing.sources.iter().map(|s| s.game.image).collect()
                } else {
                    resources.sources.clone()
                };
                let registration = self.layouts.track_with_usage(
                    &images,
                    app.image_usage,
                    self.split().is_some(),
                )?;
                let images = wsi::Images::new(&pool, images.into_boxed_slice())?;
                let schedule = self
                    .group_size
                    .map(|size| Scheduled::new(size, self.families.caller))
                    .transpose()?;
                let worker = if self.deferred && schedule.is_none() {
                    let queue = self.private.clone();
                    let releases = pool.clone();
                    let present = state.lower.present;
                    Some(Worker::start(move |request| {
                        request.on_private(&queue, &releases, present, None)
                    })?)
                } else {
                    None
                };
                Ok((registration, images, worker, schedule))
            });
        let (registration, images, worker, schedule) = match setup {
            Ok(data) => data,
            Err(error) => {
                // SAFETY: no submission can reference unpublished resources.
                unsafe { resources.free(&self.device, pool) };
                state.outputs.remove(handle);
                state.ids.forget(handle);
                return Err(error);
            }
        };
        if let Some(Ahead { count, uses, .. }) = ahead {
            let generated = owner.generated_slots();
            let path = if !uses.draws {
                "none"
            } else if owner.packed {
                "packed-capable"
            } else if crate::copy::converts(app.image_format) {
                "blit"
            } else {
                "shader"
            };
            log!(
                "framegen-vulkan: first direct path={path} format={:?} game={} requested={count} lower={} reservations={} real_on_graphics={} generated_reserved={} real_reserved={}",
                app.image_format,
                app.min_image_count,
                resources.targets.len(),
                owner.first_slots,
                owner.uses.places,
                generated,
                owner.first_slots - generated
            );
        }
        // Direct DMA-BUF commits bypass Mesa's WSI. Only a driver-backed
        // swapchain can have a different mode below the layer.
        let forced = if self.transport().is_none() {
            self.support.output_mode_override(app)
        } else {
            None
        };
        if let Some(output) = forced {
            log!(
                "framegen-vulkan: Mesa WSI present mode override application={:?} output={output:?}",
                app.present_mode
            );
        }
        let mut trace = state.origins.trace(app.surface);
        if let Some(trace) = &mut trace {
            trace.set_output_mode_override(forced);
            trace.capture_calls(pool.swapchain());
        }
        let reflex = state.reflex.track(
            self.device.handle(),
            handle,
            state.sleep_mode,
            pool.swapchain(),
        );
        if let Some(generation::Exchange::Live(live)) = &mut resources.generator {
            live.attach(state.origins.refresh(app.surface), reflex);
            if live.optimize_waits() {
                state.anti_lag.track(&live.token);
            }
        }
        if self.families.caller {
            if let (Some(clock), Some(trace)) = (self.clock, trace.as_ref()) {
                // SAFETY: the device and timestamp-capable mixed family are live.
                resources.gpu = unsafe {
                    gpu::Queries::new(
                        &mut resources.handles,
                        &self.device,
                        clock,
                        self.families.separate_copy(),
                        trace,
                    )
                };
            }
        }
        let refresh = || state.origins.refresh(app.surface);
        let direct = self.transport().filter(|t| t.timed());
        let direct = direct.map(|_| aim::Aim::direct(refresh()));
        let aim = stage.and_then(|stage| {
            let device = self.device.handle();
            let access = pool.swapchain().clone();
            let refresh = refresh();
            // SAFETY: creation succeeded with the timing flag.
            unsafe { aim::Aim::new(self.get_proc, device, handle, access, stage, refresh) }.ok()
        });
        let aim = aim.or(direct);
        let direct = Direct {
            trace,
            aim,
            sampler: state.origins.sampler(app.surface),
            owner,
            pool,
            resources,
            registration,
            worker,
            handoffs: 0,
            queue_drains: 0,
            device_drains: 0,
            outstanding: None,
            drain_fence: None,
            interrupt: self.interrupt.lock().unwrap().take(),
            modes: modes.declared.clone(),
            prefer_mailbox: modes.prefer_mailbox && self.transport().is_none(),
            timing: app.flags.as_raw() & PRESENT_TIMING != 0,
            id2: app.flags.as_raw() & PRESENT_ID2 != 0,
            extent: app.image_extent,
            copies: 0,
            drained: 0,
            completed: 0,
            failure: None,
        };
        if direct.prefer_mailbox {
            log!("framegen-vulkan: using MAILBOX for IMMEDIATE requests on RADV Wayland");
        }
        let route = match schedule {
            Some(schedule) => {
                Route::Scheduled(schedule.attach(direct, state, handle, app.present_mode, forced))
            }
            None => Route::Single(Box::new(direct)),
        };
        publish(&state.live, handle, route, images).inspect_err(|_| {
            state.outputs.remove(handle);
            state.ids.forget(handle);
        })
    }
}

fn publish(
    live: &Registry<Route>,
    handle: vk::SwapchainKHR,
    direct: Route,
    images: Arc<wsi::Images>,
) -> Result<()> {
    if let Err(unpublished) = live.publish_internal(handle, direct, &images) {
        drop(images);
        let unpublished = unpublished.into_direct()?;
        drop(unpublished.worker);
        drop(unpublished.registration);
        // SAFETY: no command can reference an unpublished allocation.
        unsafe {
            unpublished
                .resources
                .free(&unpublished.owner.device, unpublished.pool)
        };
        return Err(Status::ERROR_OUT_OF_HOST_MEMORY);
    }
    Ok(())
}
