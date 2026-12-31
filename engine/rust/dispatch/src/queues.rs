// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! How the game and the layer share the queues of one card, and which family
//! presents. Never borrow a game queue for private work or infer surface
//! support from a family's capabilities.
use crate::{extensions::has, physical::Physical};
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

/// What the profile, the launcher and the environment ask for.
#[derive(Default, Clone, Copy, Debug)]
pub struct Wish {
    /// Both compute output and DMA-BUF are unavailable by request.
    pub graphics_only: bool,
    /// Where to copy frames. None if the layer leaves this card to the game.
    pub copies: Option<CopyMode>,
    /// Frames may go to the window system without Vulkan.
    pub dma_buf: bool,
    /// Our launcher made RADV offer its transfer queues. The game would not
    /// see them without it, and does not get to see them with it.
    pub hidden_transfer: bool,
}

/// A separate queue for image copies. Presentation stays on compute.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CopyQueue {
    Encode,
    Transfer,
}

/// Mesa may use only the family checked for safe masking. NVIDIA can
/// try another family of the same kind if the game takes the first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Copies {
    Nvidia(CopyQueue),
    Mesa(u32),
}

impl CopyQueue {
    fn nvidia(mode: CopyMode) -> Option<Self> {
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
}

fn graphics_family(family: &Family) -> bool {
    family.queue_flags.contains(QueueFlags::GRAPHICS)
}

fn output_family(family: &Family) -> bool {
    family.queue_flags.contains(QueueFlags::COMPUTE) && !graphics_family(family)
}

/// The vendors whose Mesa drivers present from the compute queue. Intel is
/// treated like AMD.
fn mesa(vendor: u32) -> bool {
    matches!(vendor, AMD | INTEL)
}

/// NVIDIA PCI display families for Kepler and Maxwell, including mobile
/// variants. GP100 (Pascal) occupies intervening IDs at 15xx and 172x.
fn legacy_nvidia(device: u32) -> bool {
    matches!(device,
        0x0fc0..=0x103f | 0x1180..=0x11ff | 0x1280..=0x12bf | 0x130b
        | 0x1340..=0x143f | 0x1600..=0x167f | 0x1740..=0x17ff)
}

/// One description for both sides: the queue family queries return `shown`,
/// and device creation takes the queues of `plan`.
pub struct Reservation<'a> {
    pub(crate) card: &'a Physical,
    shown: Vec<Family>,
    /// Hardware or explicit output overrides require the graphics family.
    pub graphics_only: bool,
    copies: Option<Copies>,
    /// Those copies need display images without compression.
    pub uncompressed: bool,
    dma_buf: bool,
}

impl<'a> Reservation<'a> {
    pub fn new(card: &'a Physical, wish: Wish) -> Self {
        let families = &card.families;
        let mut this = Self {
            card,
            shown: families.clone(),
            graphics_only: wish.graphics_only,
            copies: None,
            uncompressed: false,
            dma_buf: wish.dma_buf && DMA.iter().all(|name| has(&card.extensions, name)),
        };
        if let Some(copies) = wish.copies {
            this.reserve(copies);
        }
        if wish.hidden_transfer && card.driver == vk::DriverId::MESA_RADV {
            for (shown, family) in this.shown.iter_mut().zip(families) {
                if CopyQueue::Transfer.supports(family.queue_flags) {
                    // Whether the layer uses the queue or not.
                    (shown.queue_count, shown.queue_flags) =
                        (family.queue_count, QueueFlags::empty());
                }
            }
        }
        this
    }

    fn reserve(&mut self, copies: CopyMode) {
        let card = self.card;
        let families = &card.families;
        let nvidia = card.vendor == NVIDIA && card.api_version >= vk::API_VERSION_1_2;
        // Decide before any wish, including a forced DMA-BUF path.
        if nvidia && legacy_nvidia(card.device) {
            self.graphics_only = true;
            if let Some(graphics) = families.iter().position(graphics_family) {
                self.hold_back(graphics);
            }
        } else if self.graphics_only {
            // Neither worker route is allowed.
        } else if nvidia && card.driver == vk::DriverId::NVIDIA_PROPRIETARY {
            if let Some(kind) = CopyQueue::nvidia(copies) {
                self.reserve_nvidia(kind);
            }
        } else if let Some(compute) = families.iter().position(output_family) {
            // With a single graphics queue the worker has nowhere else to go.
            let before = families[..compute].iter().filter(|f| graphics_family(f));
            if mesa(card.vendor) && before.map(|f| f.queue_count).sum::<u32>() == 1 {
                self.hold_back(compute);
            }
            if let Some(uncompressed) = card.mesa_copy().filter(|_| copies.mesa_transfer()) {
                self.reserve_mesa(uncompressed);
            }
        }
    }

    /// Games can request every queue that they see, so show them one fewer.
    /// Returns false for a single one. Vulkan has no families without queues.
    fn hold_back(&mut self, family: usize) -> bool {
        let count = &mut self.shown[family].queue_count;
        let more = *count > 1;
        *count -= u32::from(more);
        more
    }

    /// Encode uses the first free family. For transfers, prefer a family
    /// with room for the game and the layer.
    fn preferred(&self, kind: CopyQueue, requests: &[Request<'_>]) -> Option<Queue> {
        let families = &self.card.families;
        families
            .iter()
            .enumerate()
            .filter(|(_, f)| kind.supports(f.queue_flags))
            .filter_map(|(i, _)| self.unrequested(requests, i as u32))
            .min_by_key(|q| {
                kind == CopyQueue::Transfer && families[q.family as usize].queue_count == 1
            })
    }

    fn reserve_nvidia(&mut self, kind: CopyQueue) {
        let Some(queue) = self.preferred(kind, &[]) else {
            return;
        };
        self.copies = Some(Copies::Nvidia(kind));
        let index = queue.family as usize;
        if self.hold_back(index) || kind == CopyQueue::Transfer {
            return;
        }
        // Keep video visible. A transfer or sparse picker should skip a lone
        // encode queue unless it is the first family that offers sparse binding.
        let sparse = QueueFlags::SPARSE_BINDING;
        let flags = &mut self.shown[index].queue_flags;
        let earlier = &self.card.families[..index];
        if !flags.contains(sparse) || earlier.iter().any(|f| f.queue_flags.contains(sparse)) {
            *flags &= !(QueueFlags::TRANSFER | sparse);
        }
    }

    fn reserve_mesa(&mut self, uncompressed: bool) {
        let Some(queue) = self.preferred(CopyQueue::Transfer, &[]) else {
            return;
        };
        let index = queue.family as usize;
        if !self.hold_back(index) {
            if !self.covered(self.shown[index].queue_flags) {
                return;
            }
            self.shown[index].queue_flags = QueueFlags::empty();
        }
        self.copies = Some(Copies::Mesa(queue.family));
        self.uncompressed = uncompressed;
    }

    /// Whether the game can still find these capabilities. Never hide the
    /// device's only sparse or protected queue, or an unknown operation.
    fn covered(&self, hidden: QueueFlags) -> bool {
        let extra = hidden & !QueueFlags::TRANSFER;
        let known = QueueFlags::SPARSE_BINDING | QueueFlags::PROTECTED;
        let mut families = self.card.families.iter();
        known.contains(extra)
            && families.any(|f| f.queue_flags.contains(QueueFlags::GRAPHICS | extra))
    }

    /// Fill in a query, which can ask for any number of the first families.
    /// For Properties2 pass the queue_family_properties of each element.
    pub fn show<'b>(&self, families: impl IntoIterator<Item = &'b mut Family>) {
        for (family, shown) in families.into_iter().zip(&self.shown) {
            *family = *shown;
        }
    }

    /// The layer's queues beside these requests. The game may know and request
    /// more than it was shown, so this works with the real counts.
    pub fn plan(&self, requests: &[Request<'_>]) -> Plan {
        self.select(requests, true)
    }

    /// A probe without a renderer checks for a separate compute family.
    /// A second graphics queue would make that check pass without one.
    pub fn probe(&self, requests: &[Request<'_>]) -> Plan {
        self.select(requests, false)
    }

    fn select(&self, requests: &[Request<'_>], attached: bool) -> Plan {
        let families = &self.card.families;
        let Some(work) = requests.iter().find(|q| {
            q.flags.is_empty()
                && q.queue_count > 0
                && families
                    .get(q.queue_family_index as usize)
                    .is_some_and(graphics_family)
        }) else {
            return Plan::default();
        };
        let family = work.queue_family_index;
        let free = families[family as usize]
            .queue_count
            .saturating_sub(used(requests, family));
        let next = |n: u32| {
            (free > n && !work.p_queue_priorities.is_null()).then(|| Queue {
                family,
                index: work.queue_count + n,
            })
        };
        let known = mesa(self.card.vendor) || self.card.vendor == NVIDIA;
        // Skip full and flagged families. A malformed request in the first
        // available family stops the search for a compute worker.
        let worker = (0..families.len() as u32)
            .filter(|&i| known && !self.graphics_only && output_family(&families[i as usize]))
            .find(|&i| self.available(requests, i))
            .and_then(|i| self.next(requests, i));
        Plan {
            work_family: Some(family),
            graphics: next(0),
            // Without a compute queue the next graphics queue will do.
            worker: if attached { worker.or(next(1)) } else { worker },
            copy: worker.and_then(|_| match self.copies? {
                Copies::Nvidia(kind) => self.preferred(kind, requests),
                Copies::Mesa(i) => self.unrequested(requests, i),
            }),
            dma_buf: self.dma_buf && worker.is_some(),
        }
    }

    /// The next queue of a family without graphics, if the game leaves one.
    fn unrequested(&self, requests: &[Request<'_>], family: u32) -> Option<Queue> {
        if !self.available(requests, family) {
            return None;
        }
        self.next(requests, family)
    }

    fn available(&self, requests: &[Request<'_>], family: u32) -> bool {
        used(requests, family) < self.card.families[family as usize].queue_count
            && !requests
                .iter()
                .any(|q| q.queue_family_index == family && !q.flags.is_empty())
    }

    fn next(&self, requests: &[Request<'_>], family: u32) -> Option<Queue> {
        let properties = &self.card.families[family as usize];
        let index = match requests.iter().find(|q| q.queue_family_index == family) {
            Some(q) if q.queue_count == 0 || q.p_queue_priorities.is_null() => return None,
            Some(q) => q.queue_count,
            // The first compute queue of NVIDIA stays free.
            None if self.card.vendor == NVIDIA && output_family(properties) => {
                properties.queue_count.min(2) - 1
            }
            None => 0,
        };
        Some(Queue { family, index })
    }

    /// Whether this is a queue for transfers only.
    pub(crate) fn transfers(&self, queue: Queue) -> bool {
        CopyQueue::Transfer.supports(self.card.families[queue.family as usize].queue_flags)
    }
}

fn used(requests: &[Request<'_>], family: u32) -> u32 {
    requests
        .iter()
        .filter(|q| q.queue_family_index == family)
        .fold(0, |sum, q| sum.saturating_add(q.queue_count))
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

impl Plan {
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
mod tests {
    use super::*;
    use ash::vk::DriverId;

    fn families<const N: usize>(all: [(QueueFlags, u32); N]) -> [Family; N] {
        all.map(|(queue_flags, queue_count)| Family {
            queue_flags,
            queue_count,
            timestamp_valid_bits: 64,
            ..Default::default()
        })
    }

    fn card(vendor: u32, driver: DriverId, families: &[Family]) -> Physical {
        Physical {
            vendor,
            driver,
            // RADV copies into compressed images on such a card.
            driver_version: vk::make_api_version(0, 26, 0, 0),
            api_version: vk::API_VERSION_1_3,
            families: families.to_vec(),
            ..Default::default()
        }
    }

    fn radv(families: &[Family]) -> Physical {
        card(AMD, DriverId::MESA_RADV, families)
    }

    fn copies(mode: CopyMode) -> Wish {
        Wish {
            copies: Some(mode),
            ..Default::default()
        }
    }

    fn shown<const N: usize>(card: &Physical, wish: Wish) -> [Family; N] {
        let mut shown = [Family::default(); N];
        Reservation::new(card, wish).show(&mut shown);
        shown
    }

    #[test]
    fn kepler_and_maxwell_ids_do_not_capture_pascal() {
        for id in [
            0x0fc0, 0x1004, 0x1180, 0x11e0, 0x1287, 0x1380, 0x139b, 0x13c0, 0x1401, 0x1617, 0x1667,
            0x179c, 0x17c8,
        ] {
            assert!(legacy_nvidia(id), "{id:x}");
        }
        for id in [0, 0x15f0, 0x1725, 0x1b80, 0x1c03, 0x1f82, 0x28e0, 0x2c05] {
            assert!(!legacy_nvidia(id), "{id:x}");
        }
    }

    #[test]
    fn legacy_graphics_wins_over_copy_and_output_overrides() {
        let raw = families([
            (QueueFlags::GRAPHICS | QueueFlags::COMPUTE, 4),
            (QueueFlags::TRANSFER, 2),
            (QueueFlags::COMPUTE, 8),
            (QueueFlags::TRANSFER | QueueFlags::VIDEO_ENCODE_KHR, 1),
        ]);
        for driver in [DriverId::NVIDIA_PROPRIETARY, DriverId::MESA_NVK] {
            let maxwell = Physical {
                device: 0x1380,
                extensions: DMA
                    .map(|n| {
                        vk::ExtensionProperties::default()
                            .extension_name(n)
                            .unwrap()
                    })
                    .to_vec(),
                ..card(NVIDIA, driver, &raw)
            };
            for mode in [
                CopyMode::Auto,
                CopyMode::Compute,
                CopyMode::Transfer,
                CopyMode::Encode,
            ] {
                let wish = Wish {
                    dma_buf: true,
                    ..copies(mode)
                };
                let visible: [_; 4] = shown(&maxwell, wish);
                assert_eq!(visible.map(|f| f.queue_count), [3, 2, 8, 1]);
                assert_eq!(visible.map(|f| f.queue_flags), raw.map(|f| f.queue_flags));
                let queues = Reservation::new(&maxwell, wish);
                assert!(queues.graphics_only);
                let plan =
                    |values: &[f32]| queues.plan(&[Request::default().queue_priorities(values)]);
                assert_eq!(plan(&[1.0]).worker.unwrap().family, 0);
                let all_visible = plan(&[1.0; 3]);
                assert_eq!(
                    all_visible.graphics,
                    Some(Queue {
                        family: 0,
                        index: 3
                    })
                );
                assert_eq!(all_visible.worker, None);
                assert!(!all_visible.dma_buf && all_visible.copy.is_none());
                let all = plan(&[1.0; 4]);
                assert!(all.graphics.is_none() && all.worker.is_none() && all.copy.is_none());
            }
            let single = Physical {
                families: vec![Family {
                    queue_count: 1,
                    ..raw[0]
                }],
                ..maxwell
            };
            assert_eq!(
                shown::<1>(&single, copies(CopyMode::Auto))[0].queue_count,
                1
            );
        }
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
        let raw = families([
            (general | QueueFlags::PROTECTED, 1),
            (QueueFlags::COMPUTE | sparse | transfer, 4),
            (QueueFlags::VIDEO_DECODE_KHR, 1),
            (transfer | sparse, 1),
            (QueueFlags::VIDEO_ENCODE_KHR, 1),
            (sparse, 1),
        ]);
        let wish = copies(CopyMode::Auto);
        let amd = radv(&raw);
        let queues = Reservation::new(&amd, wish);
        assert_eq!(queues.copies, Some(Copies::Mesa(3)));
        for n in 0..=raw.len() {
            let mut shown = raw;
            queues.show(&mut shown[..n]);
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
        let copy = Some(Queue {
            family: 3,
            index: 0,
        });
        assert_eq!(queues.plan(&app[..3]).copy, copy);
        assert_eq!(queues.plan(&app).copy, None);
        assert_eq!(
            queues.plan(&app).worker,
            Some(Queue {
                family: 1,
                index: 3
            })
        );
        for (vendor, driver) in [
            (INTEL, DriverId::INTEL_OPEN_SOURCE_MESA),
            (NVIDIA, DriverId::MESA_NVK),
        ] {
            let card = card(vendor, driver, &raw);
            assert!(shown::<6>(&card, wish)[3].queue_flags.is_empty());
            let queues = Reservation::new(&card, wish);
            assert_eq!(queues.plan(&app[..1]).copy, copy);
            assert_eq!(queues.plan(&app).copy, None);
        }
        let chosen = |raw: &[Family]| Reservation::new(&radv(raw), wish).copies;
        let mut protected = raw;
        protected[3].queue_flags |= QueueFlags::PROTECTED;
        assert_eq!(chosen(&protected), Some(Copies::Mesa(3)));
        protected[0].queue_flags = general;
        assert_eq!(chosen(&protected), None);
        assert_eq!(
            shown::<6>(&radv(&protected), wish)[3].queue_flags,
            protected[3].queue_flags
        );
        protected[3].queue_flags = transfer | QueueFlags::VIDEO_ENCODE_KHR;
        assert_eq!(chosen(&protected), None);
    }

    #[test]
    fn the_game_never_sees_transfer_queues_that_our_launcher_turned_on() {
        let raw = families([
            (QueueFlags::GRAPHICS | QueueFlags::COMPUTE, 1),
            (QueueFlags::COMPUTE, 4),
            (QueueFlags::TRANSFER | QueueFlags::SPARSE_BINDING, 4),
            (QueueFlags::TRANSFER | QueueFlags::VIDEO_ENCODE_KHR, 1),
        ]);
        let wish = Wish {
            hidden_transfer: true,
            ..copies(CopyMode::Auto)
        };
        // Also where the layer cannot use the queue itself.
        for (major, copy) in [(26, Some(2)), (25, None)] {
            let card = Physical {
                driver_version: vk::make_api_version(0, major, 0, 0),
                ..radv(&raw)
            };
            let visible: [_; 4] = shown(&card, wish);
            assert_eq!(visible.map(|f| f.queue_count), [1, 3, 4, 1]);
            let mut flags = raw.map(|f| f.queue_flags);
            flags[2] = QueueFlags::empty();
            assert_eq!(visible.map(|f| f.queue_flags), flags);
            let app = [Request::default().queue_priorities(&[1.0])];
            assert_eq!(
                Reservation::new(&card, wish).plan(&app).copy,
                copy.map(|family| Queue { family, index: 0 })
            );
        }
        // Queues that the user turned on stay visible.
        let visible: [_; 4] = shown(&radv(&raw), copies(CopyMode::Compute));
        assert_eq!(visible.map(|f| f.queue_flags), raw.map(|f| f.queue_flags));
    }

    #[test]
    fn a_card_that_the_profile_leaves_out_keeps_its_queues() {
        let raw = families([
            (QueueFlags::GRAPHICS | QueueFlags::COMPUTE, 1),
            (QueueFlags::COMPUTE, 4),
            (QueueFlags::TRANSFER, 1),
        ]);
        let card = radv(&raw);
        let wish = Wish {
            dma_buf: true,
            ..Wish::default()
        };
        let disabled = Wish {
            graphics_only: true,
            ..copies(CopyMode::Compute)
        };
        let visible: [_; 3] = shown(&card, disabled);
        assert_eq!(visible.map(|f| f.queue_count), [1, 4, 1]);
        let app = [Request::default()
            .queue_family_index(0)
            .queue_priorities(&[1.0])];
        assert!(Reservation::new(&card, disabled)
            .plan(&app)
            .worker
            .is_none());
        let visible: [_; 3] = shown(&card, wish);
        assert_eq!(visible.map(|f| f.queue_count), [1, 4, 1]);
        assert_eq!(visible.map(|f| f.queue_flags), raw.map(|f| f.queue_flags));
        // Only what our launcher turned on stays hidden.
        let hidden = Wish {
            hidden_transfer: true,
            ..wish
        };
        let visible: [_; 3] = shown(&card, hidden);
        assert_eq!(visible.map(|f| f.queue_count), [1, 4, 1]);
        assert!(visible[2].queue_flags.is_empty() && !visible[1].queue_flags.is_empty());
    }

    #[test]
    fn radv_prefers_a_family_with_room_for_both_application_and_layer() {
        let raw = families([
            (QueueFlags::GRAPHICS | QueueFlags::COMPUTE, 1),
            (QueueFlags::TRANSFER, 1),
            (QueueFlags::COMPUTE, 4),
            (QueueFlags::TRANSFER, 3),
        ]);
        let (card, wish) = (radv(&raw), copies(CopyMode::Transfer));
        let queues = Reservation::new(&card, wish);
        assert_eq!(queues.copies, Some(Copies::Mesa(3)));
        let visible: [_; 4] = shown(&card, wish);
        assert_eq!(visible.map(|f| f.queue_count), [1, 1, 3, 2]);
        assert_eq!(visible.map(|f| f.queue_flags), raw.map(|f| f.queue_flags));
        let app = [
            Request::default().queue_priorities(&[1.0]),
            Request::default()
                .queue_family_index(1)
                .queue_priorities(&[1.0]),
            Request::default()
                .queue_family_index(3)
                .queue_priorities(&[1.0, 0.25]),
        ];
        let plan = queues.plan(&app);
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
        // Unlike NVIDIA, Mesa never switches to a second family whose
        // capabilities were not checked when we advertised the queues.
        let full = Request::default()
            .queue_family_index(3)
            .queue_priorities(&[1.0; 3]);
        assert_eq!(queues.plan(&[app[0], full]).copy, None);
    }

    #[test]
    fn a_game_that_takes_all_it_sees_leaves_what_was_held_back() {
        let sparse = QueueFlags::SPARSE_BINDING;
        let transfer = QueueFlags::TRANSFER | sparse;
        let compute = QueueFlags::COMPUTE | transfer;
        let rtx = families([
            (QueueFlags::GRAPHICS | compute, 16),
            (transfer, 2),
            (compute, 8),
            (transfer | QueueFlags::VIDEO_DECODE_KHR, 1),
            (transfer | QueueFlags::VIDEO_ENCODE_KHR, 1),
            (transfer | QueueFlags::OPTICAL_FLOW_NV, 1),
        ]);
        let radeon = families([
            (QueueFlags::GRAPHICS | compute, 1),
            (compute, 4),
            (transfer, 1),
        ]);
        let nvidia = card(NVIDIA, DriverId::NVIDIA_PROPRIETARY, &rtx);
        let queue = |family, index| Some(Queue { family, index });
        // The compute queues of NVIDIA are not held back. A game that takes
        // all eight gets its output from the graphics family.
        for (card, mode, all, worker, copy) in [
            (&nvidia, CopyMode::Auto, false, queue(2, 1), queue(4, 0)),
            (&nvidia, CopyMode::Transfer, false, queue(2, 1), queue(1, 1)),
            (&nvidia, CopyMode::Auto, true, None, None),
            (
                &radv(&radeon),
                CopyMode::Auto,
                true,
                queue(1, 3),
                queue(2, 0),
            ),
            (&radv(&radeon), CopyMode::Compute, true, queue(1, 3), None),
        ] {
            let queues = Reservation::new(card, copies(mode));
            let app: Vec<_> = queues
                .shown
                .iter()
                .enumerate()
                .filter(|(_, f)| f.queue_flags.intersects(compute | QueueFlags::GRAPHICS))
                .filter(|(_, f)| all || !output_family(f))
                .map(|(i, f)| {
                    Request::default()
                        .queue_family_index(i as u32)
                        .queue_priorities(&[1.0; 16][..f.queue_count as usize])
                })
                .collect();
            let plan = queues.plan(&app);
            assert_eq!((plan.worker, plan.copy), (worker, copy));
        }
    }

    #[test]
    fn a_reserved_compute_family_needs_no_external_memory() {
        let app = [Request::default().queue_priorities(&[1.0])];
        let card = card(
            NVIDIA,
            DriverId::NVIDIA_PROPRIETARY,
            &families([
                (QueueFlags::GRAPHICS | QueueFlags::COMPUTE, 3),
                (QueueFlags::COMPUTE, 3),
            ]),
        );
        let wish = Wish {
            dma_buf: true,
            ..copies(CopyMode::Compute)
        };
        let queues = Reservation::new(&card, wish);
        let plan = queues.plan(&app);
        assert_eq!(queues.probe(&app), plan);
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
        let raw = families([
            (QueueFlags::GRAPHICS | QueueFlags::COMPUTE, 1),
            (QueueFlags::COMPUTE, 4),
        ]);
        for (vendor, index) in [
            (NVIDIA, Some(1)),
            (AMD, Some(0)),
            (INTEL, Some(0)),
            (0, None),
        ] {
            let card = card(vendor, DriverId::default(), &raw);
            let plan = Reservation::new(&card, copies(CopyMode::Auto)).plan(&app);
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
            let card = card(
                0,
                DriverId::default(),
                &families([(QueueFlags::GRAPHICS | QueueFlags::COMPUTE, count)]),
            );
            let queues = Reservation::new(&card, copies(CopyMode::Auto));
            let plan = queues.plan(&app);
            assert_eq!(plan.graphics.unwrap().index, 2);
            assert_eq!(
                queues.probe(&app),
                Plan {
                    worker: None,
                    ..plan
                }
            );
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
