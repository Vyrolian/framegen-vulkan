// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Device queue reservation and family routing. Never borrow a game queue
//! for private work or infer surface support from a family's capabilities.
use ash::vk::{
    self, DeviceQueueCreateInfo as Request, QueueFamilyProperties as Family, QueueFlags,
};
use fgvk_policy::profile::CopyMode;
use std::{ffi::CStr, slice};

const AMD: u32 = 0x1002;
const INTEL: u32 = 0x8086;
const NVIDIA: u32 = 0x10de;
pub(crate) const DMA: [&CStr; 7] = [
    c"VK_EXT_external_memory_dma_buf",
    c"VK_EXT_image_drm_format_modifier",
    c"VK_EXT_queue_family_foreign",
    c"VK_KHR_external_memory_fd",
    c"VK_KHR_external_semaphore_fd",
    c"VK_KHR_external_fence_fd",
    c"VK_EXT_physical_device_drm",
];

#[derive(Default, Clone, Copy, Debug)]
pub struct Settings {
    pub provisioned: bool,
    pub worker_requested: bool,
    pub compute_present: bool,
    pub gamescope: bool,
    pub dma_buf: bool,
    /// Kepler and Maxwell keep every private operation in the graphics family.
    pub nvidia_graphics: bool,
    pub nvidia_copy: Option<CopyQueue>,
    /// Full lower family index after checking the Mesa driver and features.
    pub mesa_transfer: Option<u32>,
    /// The copies above need display images without compression.
    pub uncompressed: bool,
    /// Our launcher made the driver offer its transfer queues. The game would
    /// not see them without it, and does not get to see them with it.
    pub hidden_transfer: bool,
}

/// A separate queue for image copies. Presentation stays on compute.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CopyQueue {
    Encode,
    Transfer,
}

impl CopyQueue {
    pub(crate) fn nvidia(mode: CopyMode) -> Option<Self> {
        match mode {
            CopyMode::Compute | CopyMode::Graphics => None,
            CopyMode::Transfer => Some(Self::Transfer),
            CopyMode::Auto | CopyMode::Encode => Some(Self::Encode),
        }
    }

    fn supports(self, flags: QueueFlags) -> bool {
        if !flags.contains(QueueFlags::TRANSFER)
            || flags.intersects(QueueFlags::GRAPHICS | QueueFlags::COMPUTE)
        {
            return false;
        }
        match self {
            Self::Encode => flags.contains(QueueFlags::VIDEO_ENCODE_KHR),
            Self::Transfer => !flags.intersects(
                QueueFlags::VIDEO_DECODE_KHR
                    | QueueFlags::VIDEO_ENCODE_KHR
                    | QueueFlags::OPTICAL_FLOW_NV,
            ),
        }
    }

    fn reserve(self, requests: &[Request<'_>], families: &[Family]) -> Option<Queue> {
        families
            .iter()
            .enumerate()
            .filter_map(|(i, properties)| {
                let family = i as u32;
                if !self.supports(properties.queue_flags)
                    || !spare(requests, family, properties.queue_count)
                    || family_requests(requests, family).any(|q| !q.flags.is_empty())
                {
                    return None;
                }
                let index = match family_requests(requests, family).next() {
                    Some(q) if q.queue_count > 0 && !q.p_queue_priorities.is_null() => {
                        q.queue_count
                    }
                    Some(_) => return None,
                    None => 0,
                };
                Some(Queue { family, index })
            })
            // Prefer the family where advertise held back a queue. A lone
            // transfer queue is still fine when the game has left it unused.
            .min_by_key(|q| self == Self::Transfer && families[q.family as usize].queue_count == 1)
    }
}

fn output_family(family: &Family) -> bool {
    family.queue_flags.contains(QueueFlags::COMPUTE)
        && !family.queue_flags.contains(QueueFlags::GRAPHICS)
}

/// The vendors whose Mesa drivers present from the compute queue. Intel is
/// treated like AMD.
fn mesa(vendor: u32) -> bool {
    matches!(vendor, AMD | INTEL)
}

impl Settings {
    /// NVIDIA PCI display families for Kepler and Maxwell, including mobile
    /// variants. GP100 (Pascal) occupies intervening IDs at 15xx and 172x.
    pub(crate) fn legacy_nvidia(device: u32) -> bool {
        matches!(device,
            0x0fc0..=0x103f | 0x1180..=0x11ff | 0x1280..=0x12bf | 0x130b
            | 0x1340..=0x143f | 0x1600..=0x167f | 0x1740..=0x17ff)
    }

    /// Select from the complete lower list, even for short application queries.
    /// Keep a singleton visible if hiding its capabilities would lose the
    /// device's only sparse or protected queue, or affect an unknown operation.
    pub(crate) fn mesa_family(families: &[Family]) -> Option<u32> {
        if !families.iter().any(output_family) {
            return None;
        }
        let family = CopyQueue::Transfer.reserve(&[], families)?.family;
        let chosen = families[family as usize];
        if chosen.queue_count == 1 {
            let extra = chosen.queue_flags & !QueueFlags::TRANSFER;
            if !(QueueFlags::SPARSE_BINDING | QueueFlags::PROTECTED).contains(extra)
                || !families
                    .iter()
                    .any(|f| f.queue_flags.contains(QueueFlags::GRAPHICS | extra))
            {
                return None;
            }
        }
        Some(family)
    }

    /// Pass exactly the prefix returned by the lower query. For Properties2
    /// project each element onto its queue_family_properties field.
    pub fn advertise<'a>(self, vendor: u32, families: impl IntoIterator<Item = &'a mut Family>) {
        if !self.provisioned || !self.worker_requested {
            return;
        }
        if vendor == NVIDIA && self.nvidia_graphics {
            // Leave room for graphics WSI even when the game requests every
            // advertised queue. Never take the only graphics queue.
            if let Some(f) = families
                .into_iter()
                .find(|f| f.queue_flags.contains(QueueFlags::GRAPHICS))
            {
                if f.queue_count > 1 {
                    f.queue_count -= 1;
                }
            }
            return;
        }
        if !self.compute_present {
            return;
        }
        if vendor == NVIDIA && self.nvidia_copy == Some(CopyQueue::Encode) {
            // A transfer picker can claim the encode queue without using
            // video. Leaving just SPARSE beside VIDEO also attracts vkd3d.
            // Earlier families suffice to decide this for any query prefix.
            let mut other_sparse = false;
            for f in families {
                if CopyQueue::Encode.supports(f.queue_flags) {
                    if f.queue_count > 1 {
                        f.queue_count -= 1;
                    } else if other_sparse || !f.queue_flags.contains(QueueFlags::SPARSE_BINDING) {
                        f.queue_flags &= !(QueueFlags::TRANSFER | QueueFlags::SPARSE_BINDING);
                    }
                    break;
                }
                other_sparse |= f.queue_flags.contains(QueueFlags::SPARSE_BINDING);
            }
            return;
        }
        if vendor == NVIDIA && self.nvidia_copy == Some(CopyQueue::Transfer) {
            // Some games request every advertised transfer queue.
            if let Some(f) = families
                .into_iter()
                .find(|f| f.queue_count > 1 && CopyQueue::Transfer.supports(f.queue_flags))
            {
                f.queue_count -= 1;
            }
            return;
        }
        if !(mesa(vendor) || vendor == NVIDIA && self.mesa_transfer.is_some()) {
            return;
        }
        let mut graphics = false;
        let mut compute_done = false;
        for (index, family) in families.into_iter().enumerate() {
            let transfer = CopyQueue::Transfer.supports(family.queue_flags);
            if transfer && (self.hidden_transfer || self.mesa_transfer == Some(index as u32)) {
                if family.queue_count > 1 && !self.hidden_transfer {
                    family.queue_count -= 1;
                } else {
                    // Keep family indices and a legal nonzero count. Leaving
                    // SPARSE_BINDING alone would attract sparse queue pickers.
                    family.queue_flags = QueueFlags::empty();
                }
            }
            if compute_done || vendor == NVIDIA {
                continue;
            }
            if family.queue_flags.contains(QueueFlags::GRAPHICS) {
                compute_done = graphics || family.queue_count != 1;
                graphics = true;
            } else if output_family(family) {
                if graphics && family.queue_count > 1 {
                    family.queue_count -= 1;
                }
                compute_done = true;
            }
        }
    }

    fn wants_output(self, vendor: u32) -> bool {
        if vendor == NVIDIA && self.nvidia_graphics {
            return false;
        }
        let requested = if self.gamescope {
            self.worker_requested && self.compute_present
        } else {
            self.compute_present || self.dma_buf
        };
        requested && (vendor == NVIDIA || (mesa(vendor) && self.compute_present))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Queue {
    pub family: u32,
    pub index: u32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Plan {
    pub work_family: Option<u32>,
    pub graphics: Option<Queue>,
    pub worker: Option<Queue>,
    /// Optional private copy queue for compute presentation.
    pub copy: Option<Queue>,
    pub dma_buf: bool,
}

fn family_requests<'a, 'b>(
    requests: &'a [Request<'b>],
    family: u32,
) -> impl Iterator<Item = &'a Request<'b>> {
    requests
        .iter()
        .filter(move |q| q.queue_family_index == family)
}

fn spare(requests: &[Request<'_>], family: u32, capacity: u32) -> bool {
    let used: u64 = family_requests(requests, family)
        .map(|q| u64::from(q.queue_count))
        .sum();
    used < u64::from(capacity)
}

impl Plan {
    /// Use unmodified lower family counts. The caller passes zero for an
    /// unavailable vendor and an empty list for missing extension support.
    pub fn select(
        settings: Settings,
        presentation: bool,
        requests: &[Request<'_>],
        families: &[Family],
        vendor: u32,
        extensions: &[vk::ExtensionProperties],
    ) -> Self {
        if !presentation {
            return Self::default();
        }
        let Some(work) = requests.iter().find(|q| {
            q.flags.is_empty()
                && q.queue_count > 0
                && families
                    .get(q.queue_family_index as usize)
                    .is_some_and(|f| f.queue_flags.contains(QueueFlags::GRAPHICS))
        }) else {
            return Self::default();
        };
        let family = work.queue_family_index;
        let mut plan = Plan {
            work_family: Some(family),
            ..Self::default()
        };
        if !settings.provisioned {
            return plan;
        }
        let graphics = &families[family as usize];
        if spare(requests, family, graphics.queue_count) && !work.p_queue_priorities.is_null() {
            plan.graphics = Some(Queue {
                family,
                index: work.queue_count,
            });
        }
        if !settings.wants_output(vendor) {
            return plan;
        }
        for (i, properties) in families.iter().enumerate() {
            let family = i as u32;
            if !output_family(properties)
                || !spare(requests, family, properties.queue_count)
                || family_requests(requests, family).any(|q| !q.flags.is_empty())
            {
                continue;
            }
            let index = match family_requests(requests, family).next() {
                Some(q) if q.queue_count > 0 && !q.p_queue_priorities.is_null() => q.queue_count,
                Some(_) => break,
                None if mesa(vendor) => 0,
                None => properties.queue_count.min(2) - 1,
            };
            plan.worker = Some(Queue { family, index });
            if settings.compute_present
                && settings.worker_requested
                && settings.mesa_transfer.is_some()
            {
                plan.copy = CopyQueue::Transfer
                    .reserve(requests, families)
                    .filter(|q| Some(q.family) == settings.mesa_transfer);
            } else if vendor == NVIDIA && settings.compute_present && settings.worker_requested {
                plan.copy = settings
                    .nvidia_copy
                    .and_then(|kind| kind.reserve(requests, families));
            }
            plan.dma_buf = settings.dma_buf
                && !settings.gamescope
                && DMA.iter().all(|name| {
                    extensions
                        .iter()
                        .any(|e| e.extension_name_as_c_str() == Ok(*name))
                });
            break;
        }
        plan
    }

    // Keep a dedicated compute queue when available. Otherwise use the
    // next free graphics index or share the private presentation queue.
    pub(crate) fn attached(mut self, requests: &[Request<'_>], families: &[Family]) -> Self {
        if self.worker.is_some() {
            return self;
        }
        self.dma_buf = false;
        self.worker = self.graphics.and_then(|graphics| {
            let family = graphics.family;
            let capacity = families.get(family as usize)?.queue_count.checked_sub(1)?;
            spare(requests, family, capacity).then_some(Queue {
                family,
                index: graphics.index + 1,
            })
        });
        self
    }

    /// Borrow the changed arrays for the lower call only. Original request
    /// storage stays valid for application queue discovery and retries.
    ///
    /// # Safety
    /// The plan must have been selected from these valid Vulkan requests.
    /// All priority arrays must span their stated counts. The callback must
    /// consume queue descriptors and associated pointers synchronously.
    pub unsafe fn with_requests(
        self,
        application: &[Request<'_>],
        lower: impl FnOnce(&[Request<'_>]) -> vk::Result,
    ) -> vk::Result {
        if self.graphics.is_none() && self.worker.is_none() {
            return lower(application);
        }
        let mut requests = Vec::new();
        if requests.try_reserve_exact(application.len() + 2).is_err() {
            return vk::Result::ERROR_OUT_OF_HOST_MEMORY;
        }
        requests.extend_from_slice(application);
        let mut storage = [Vec::new(), Vec::new(), Vec::new()];
        for (queue, priorities) in [self.graphics, self.worker, self.copy]
            .into_iter()
            .zip(&mut storage)
        {
            let Some(queue) = queue else { continue };
            let Some(count) = queue.index.checked_add(1) else {
                return vk::Result::ERROR_INITIALIZATION_FAILED;
            };
            if priorities.try_reserve_exact(count as usize).is_err() {
                return vk::Result::ERROR_OUT_OF_HOST_MEMORY;
            }
            if let Some(request) = requests
                .iter_mut()
                .find(|q| q.queue_family_index == queue.family && q.flags.is_empty())
            {
                if request.queue_count != queue.index
                    || queue.index == 0
                    || request.p_queue_priorities.is_null()
                {
                    return vk::Result::ERROR_INITIALIZATION_FAILED;
                }
                // SAFETY: the application supplied a nonempty priority array.
                let original = unsafe {
                    slice::from_raw_parts(request.p_queue_priorities, queue.index as usize)
                };
                priorities.extend_from_slice(original);
                priorities.push(original[original.len() - 1]);
                request.queue_count = count;
                request.p_queue_priorities = priorities.as_ptr();
            } else {
                priorities.resize(count as usize, 1.0);
                requests.push(Request {
                    queue_family_index: queue.family,
                    queue_count: count,
                    p_queue_priorities: priorities.as_ptr(),
                    ..Request::default()
                });
            }
        }
        lower(&requests)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Route {
    Caller,
    Private,
    Native,
}

/// Only original application requests can present on behalf of the game.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ApplicationFamily {
    pub family: u32,
    pub flags: vk::DeviceQueueCreateFlags,
}

pub fn route(
    application: &[ApplicationFamily],
    sharing: &[u32],
    work: u32,
    private: bool,
    mut support: impl FnMut(u32) -> Option<bool>,
) -> Route {
    let mut alternate = false;
    for &ApplicationFamily { family, flags } in application {
        if (family == work && flags.is_empty())
            || (!sharing.is_empty() && !sharing.contains(&family))
        {
            continue;
        }
        match support(family) {
            None => return Route::Native,
            Some(false) => continue,
            Some(true) if !flags.is_empty() || sharing.is_empty() => return Route::Native,
            Some(true) => alternate = true,
        }
    }
    if !alternate {
        Route::Caller
    } else if private && sharing.contains(&work) && support(work) == Some(true) {
        Route::Private
    } else {
        Route::Native
    }
}

#[cfg(test)]
mod attached_tests {
    use super::*;
    #[test]
    fn kepler_and_maxwell_ids_do_not_capture_pascal() {
        for id in [
            0x0fc0, 0x1004, 0x1180, 0x11e0, 0x1287, 0x1380, 0x139b, 0x13c0, 0x1401, 0x1617, 0x1667,
            0x179c, 0x17c8,
        ] {
            assert!(Settings::legacy_nvidia(id), "{id:x}");
        }
        for id in [0, 0x15f0, 0x1725, 0x1b80, 0x1c03, 0x1f82, 0x28e0, 0x2c05] {
            assert!(!Settings::legacy_nvidia(id), "{id:x}");
        }
    }

    #[test]
    fn legacy_graphics_wins_over_copy_and_output_overrides() {
        let families = [
            (QueueFlags::GRAPHICS | QueueFlags::COMPUTE, 4),
            (QueueFlags::TRANSFER, 2),
            (QueueFlags::COMPUTE, 8),
            (QueueFlags::TRANSFER | QueueFlags::VIDEO_ENCODE_KHR, 1),
        ]
        .map(|(queue_flags, queue_count)| Family {
            queue_flags,
            queue_count,
            ..Default::default()
        });
        for nvidia_copy in [None, Some(CopyQueue::Transfer), Some(CopyQueue::Encode)] {
            for gamescope in [false, true] {
                let settings = Settings {
                    provisioned: true,
                    worker_requested: true,
                    compute_present: true,
                    dma_buf: true,
                    gamescope,
                    nvidia_graphics: true,
                    nvidia_copy,
                    ..Default::default()
                };
                let mut visible = families;
                settings.advertise(NVIDIA, &mut visible);
                assert_eq!(visible.map(|f| f.queue_count), [3, 2, 8, 1]);
                assert_eq!(
                    visible.map(|f| f.queue_flags),
                    families.map(|f| f.queue_flags)
                );
                let select = |values: &[f32]| {
                    let app = [Request::default().queue_priorities(values)];
                    Plan::select(settings, true, &app, &families, NVIDIA, &[])
                        .attached(&app, &families)
                };
                let worker = select(&[1.0]);
                assert_eq!(worker.worker.unwrap().family, 0);
                let all_visible = select(&[1.0; 3]);
                assert_eq!(
                    all_visible.graphics,
                    Some(Queue {
                        family: 0,
                        index: 3
                    })
                );
                assert_eq!(all_visible.worker, None);
                assert!(!all_visible.dma_buf && all_visible.copy.is_none());
                let all = select(&[1.0; 4]);
                assert!(all.graphics.is_none() && all.worker.is_none() && all.copy.is_none());
            }
        }
        let mut single = [Family {
            queue_count: 1,
            ..families[0]
        }];
        Settings {
            provisioned: true,
            worker_requested: true,
            nvidia_graphics: true,
            ..Default::default()
        }
        .advertise(NVIDIA, &mut single);
        assert_eq!(single[0].queue_count, 1);
    }

    #[test]
    fn copy_override_can_restore_compute_or_override_the_profile() {
        use CopyQueue::{Encode, Transfer};
        for (profile, value, nvidia, mesa) in [
            (CopyMode::Auto, None, Some(Encode), true),
            (CopyMode::Compute, None, None, false),
            (CopyMode::Transfer, None, Some(Transfer), true),
            (CopyMode::Transfer, Some("encode"), Some(Encode), false),
            (CopyMode::Compute, Some("transfer"), Some(Transfer), true),
            (CopyMode::Transfer, Some("compute"), None, false),
            (CopyMode::Graphics, None, None, false),
            (CopyMode::Auto, Some("graphics"), None, false),
            (CopyMode::Compute, Some("unknown"), None, false),
        ] {
            let mode = profile.with_override(value);
            assert_eq!(CopyQueue::nvidia(mode), nvidia);
            assert_eq!(mode.mesa_transfer(), mesa);
        }
    }

    #[test]
    fn radv_singleton_keeps_family_numbers_and_yields_to_an_explicit_request() {
        let sparse = QueueFlags::SPARSE_BINDING;
        let transfer = QueueFlags::TRANSFER;
        let general = QueueFlags::GRAPHICS | QueueFlags::COMPUTE | transfer | sparse;
        let raw = [
            (general | QueueFlags::PROTECTED, 1),
            (QueueFlags::COMPUTE | sparse | transfer, 4),
            (QueueFlags::VIDEO_DECODE_KHR, 1),
            (transfer | sparse, 1),
            (QueueFlags::VIDEO_ENCODE_KHR, 1),
            (sparse, 1),
        ]
        .map(|(queue_flags, queue_count)| Family {
            queue_flags,
            queue_count,
            ..Default::default()
        });
        let settings = Settings {
            provisioned: true,
            worker_requested: true,
            compute_present: true,
            mesa_transfer: Settings::mesa_family(&raw),
            ..Default::default()
        };
        assert_eq!(settings.mesa_transfer, Some(3));
        for n in 0..=raw.len() {
            let mut shown = raw;
            settings.advertise(AMD, &mut shown[..n]);
            assert_eq!(
                shown.map(|q| q.queue_count),
                [1, if n > 1 { 3 } else { 4 }, 1, 1, 1, 1]
            );
            let mut flags = raw.map(|q| q.queue_flags);
            if n > 3 {
                flags[3] = QueueFlags::empty();
            }
            assert_eq!(shown.map(|q| q.queue_flags), flags);
        }
        let app = [
            Request::default().queue_priorities(&[1.0]),
            Request::default()
                .queue_family_index(1)
                .queue_priorities(&[1.0; 3]),
            Request::default()
                .queue_family_index(5)
                .queue_priorities(&[1.0]),
            Request::default()
                .queue_family_index(3)
                .queue_priorities(&[1.0]),
        ];
        let select = |n| Plan::select(settings, true, &app[..n], &raw, AMD, &[]);
        assert_eq!(
            select(3).copy,
            Some(Queue {
                family: 3,
                index: 0
            })
        );
        assert_eq!(select(4).copy, None);
        assert_eq!(
            select(4).worker,
            Some(Queue {
                family: 1,
                index: 3
            })
        );
        for vendor in [INTEL, NVIDIA] {
            let mut shown = raw;
            settings.advertise(vendor, &mut shown);
            assert!(shown[3].queue_flags.is_empty());
            assert_eq!(
                Plan::select(settings, true, &app[..1], &raw, vendor, &[]).copy,
                select(3).copy
            );
            assert_eq!(
                Plan::select(settings, true, &app, &raw, vendor, &[]).copy,
                None
            );
        }
        let mut protected = raw;
        protected[3].queue_flags |= QueueFlags::PROTECTED;
        assert_eq!(Settings::mesa_family(&protected), Some(3));
        protected[0].queue_flags = general;
        assert_eq!(Settings::mesa_family(&protected), None);
        protected[3].queue_flags = transfer | QueueFlags::VIDEO_ENCODE_KHR;
        assert_eq!(Settings::mesa_family(&protected), None);
    }

    #[test]
    fn the_game_never_sees_transfer_queues_that_our_launcher_turned_on() {
        let raw = [
            (QueueFlags::GRAPHICS | QueueFlags::COMPUTE, 1),
            (QueueFlags::COMPUTE, 4),
            (QueueFlags::TRANSFER | QueueFlags::SPARSE_BINDING, 4),
            (QueueFlags::TRANSFER | QueueFlags::VIDEO_ENCODE_KHR, 1),
        ]
        .map(|(queue_flags, queue_count)| Family {
            queue_flags,
            queue_count,
            ..Default::default()
        });
        // Also where the layer cannot use the queue itself.
        for mesa_transfer in [Some(2), None] {
            let settings = Settings {
                provisioned: true,
                worker_requested: true,
                compute_present: true,
                hidden_transfer: true,
                mesa_transfer,
                ..Default::default()
            };
            let mut shown = raw;
            settings.advertise(AMD, &mut shown);
            assert_eq!(shown.map(|f| f.queue_count), [1, 3, 4, 1]);
            let mut flags = raw.map(|f| f.queue_flags);
            flags[2] = QueueFlags::empty();
            assert_eq!(shown.map(|f| f.queue_flags), flags);
            let app = [Request::default().queue_priorities(&[1.0])];
            assert_eq!(
                Plan::select(settings, true, &app, &raw, AMD, &[]).copy,
                mesa_transfer.map(|family| Queue { family, index: 0 })
            );
        }
        // Queues that the user turned on stay visible.
        let mut shown = raw;
        Settings {
            provisioned: true,
            worker_requested: true,
            compute_present: true,
            ..Default::default()
        }
        .advertise(AMD, &mut shown);
        assert_eq!(shown.map(|f| f.queue_flags), raw.map(|f| f.queue_flags));
    }

    #[test]
    fn radv_prefers_a_family_with_room_for_both_application_and_layer() {
        let raw = [
            (QueueFlags::GRAPHICS | QueueFlags::COMPUTE, 1),
            (QueueFlags::TRANSFER, 1),
            (QueueFlags::COMPUTE, 4),
            (QueueFlags::TRANSFER, 3),
        ]
        .map(|(queue_flags, queue_count)| Family {
            queue_flags,
            queue_count,
            ..Default::default()
        });
        let settings = Settings {
            provisioned: true,
            worker_requested: true,
            compute_present: true,
            mesa_transfer: Settings::mesa_family(&raw),
            ..Default::default()
        };
        assert_eq!(settings.mesa_transfer, Some(3));
        let mut shown = raw;
        settings.advertise(AMD, &mut shown);
        assert_eq!(shown.map(|f| f.queue_count), [1, 1, 3, 2]);
        assert_eq!(shown.map(|f| f.queue_flags), raw.map(|f| f.queue_flags));
        let app = [
            Request::default().queue_priorities(&[1.0]),
            Request::default()
                .queue_family_index(1)
                .queue_priorities(&[1.0]),
            Request::default()
                .queue_family_index(3)
                .queue_priorities(&[1.0, 0.25]),
        ];
        let plan = Plan::select(settings, true, &app, &raw, AMD, &[]);
        assert_eq!(
            plan.copy,
            Some(Queue {
                family: 3,
                index: 2
            })
        );
        // SAFETY: all priority arrays and the callback's lower list are live.
        unsafe {
            assert_eq!(
                plan.with_requests(&app, |requests| {
                    assert_eq!(requests[2].queue_count, 3);
                    assert_eq!(*requests[2].p_queue_priorities.add(2), 0.25);
                    vk::Result::SUCCESS
                }),
                vk::Result::SUCCESS
            );
        }
        assert_eq!(app[2].queue_count, 2);
    }

    #[test]
    fn attached_preserves_a_reserved_compute_family_without_external_memory() {
        let app = [Request::default().queue_priorities(&[1.0])];
        let families = [
            QueueFlags::GRAPHICS | QueueFlags::COMPUTE,
            QueueFlags::COMPUTE,
        ]
        .map(|queue_flags| Family {
            queue_flags,
            queue_count: 3,
            timestamp_valid_bits: 64,
            ..Default::default()
        });
        let plan = Plan::select(
            Settings {
                provisioned: true,
                compute_present: true,
                ..Default::default()
            },
            true,
            &app,
            &families,
            NVIDIA,
            &[],
        )
        .attached(&app, &families);
        assert_eq!(
            plan.graphics,
            Some(Queue {
                family: 0,
                index: 1
            })
        );
        assert_eq!(
            plan.worker,
            Some(Queue {
                family: 1,
                index: 1
            })
        );
        assert!(!plan.dma_buf);
    }
    #[test]
    fn a_single_graphics_queue_leaves_a_compute_worker() {
        let app = [Request::default().queue_priorities(&[1.0])];
        let families = [
            (QueueFlags::GRAPHICS | QueueFlags::COMPUTE, 1),
            (QueueFlags::COMPUTE, 4),
        ]
        .map(|(queue_flags, queue_count)| Family {
            queue_flags,
            queue_count,
            timestamp_valid_bits: 64,
            ..Default::default()
        });
        for (vendor, index) in [
            (NVIDIA, Some(1)),
            (AMD, Some(0)),
            (INTEL, Some(0)),
            (0, None),
        ] {
            let settings = Settings {
                provisioned: true,
                worker_requested: true,
                compute_present: true,
                ..Default::default()
            };
            let plan = Plan::select(settings, true, &app, &families, vendor, &[])
                .attached(&app, &families);
            assert_eq!(plan.work_family, Some(0));
            assert_eq!(plan.graphics, None);
            assert_eq!(plan.worker, index.map(|index| Queue { family: 1, index }));
        }
    }
    #[test]
    fn second_private_queue_never_displaces_an_application_queue() {
        let priorities = [0.5, 0.25];
        let app = [Request::default().queue_priorities(&priorities)];
        for count in [3, 4] {
            let families = [Family {
                queue_count: count,
                queue_flags: QueueFlags::GRAPHICS | QueueFlags::COMPUTE,
                ..Default::default()
            }];
            let plan = Plan::select(
                Settings {
                    provisioned: true,
                    ..Default::default()
                },
                true,
                &app,
                &families,
                0,
                &[],
            )
            .attached(&app, &families);
            assert_eq!(plan.graphics.unwrap().index, 2);
            assert_eq!(plan.worker.map(|q| q.index), (count == 4).then_some(3));
            // SAFETY: app and priorities are live throughout the callback.
            unsafe {
                assert_eq!(
                    plan.with_requests(&app, |requests| {
                        assert_eq!(requests.len(), 1);
                        assert_eq!(requests[0].queue_count, count);
                        let values = std::slice::from_raw_parts(
                            requests[0].p_queue_priorities,
                            count as usize,
                        );
                        assert_eq!(values, &[0.5, 0.25, 0.25, 0.25][..count as usize]);
                        vk::Result::SUCCESS
                    }),
                    vk::Result::SUCCESS
                );
            }
            assert_eq!(app[0].queue_count, 2);
        }
    }
}
