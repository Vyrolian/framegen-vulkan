// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Device queue reservation and family routing. Never borrow a game queue
//! for private work or infer surface support from a family's capabilities.
use ash::vk::{
    self, DeviceQueueCreateInfo as Request, QueueFamilyProperties as Family, QueueFlags,
};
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
    pub nvidia_copy: Option<CopyQueue>,
}

/// A separate queue for image copies. Presentation stays on compute.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CopyQueue {
    Encode,
    Transfer,
}

impl CopyQueue {
    pub(crate) fn select(transfer: bool, value: Option<&str>) -> Option<Self> {
        match value {
            Some("compute") => None,
            Some("transfer") => Some(Self::Transfer),
            Some("encode") => Some(Self::Encode),
            _ if transfer => Some(Self::Transfer),
            _ => Some(Self::Encode),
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
    /// Pass exactly the prefix returned by the lower query. For Properties2
    /// project each element onto its queue_family_properties field.
    pub fn advertise<'a>(self, vendor: u32, families: impl IntoIterator<Item = &'a mut Family>) {
        if !self.provisioned || !self.worker_requested || !self.compute_present {
            return;
        }
        if vendor == NVIDIA && self.nvidia_copy == Some(CopyQueue::Transfer) {
            // Some games request every advertised transfer queue. Never hide
            // the last queue or reduce any count for the default path.
            if let Some(f) = families
                .into_iter()
                .find(|f| f.queue_count > 1 && CopyQueue::Transfer.supports(f.queue_flags))
            {
                f.queue_count -= 1;
            }
            return;
        }
        if !mesa(vendor) {
            return;
        }
        let mut graphics = false;
        for family in families {
            if family.queue_flags.contains(QueueFlags::GRAPHICS) {
                if graphics || family.queue_count != 1 {
                    return;
                }
                graphics = true;
            } else if output_family(family) {
                if graphics && family.queue_count > 1 {
                    family.queue_count -= 1;
                }
                return;
            }
        }
    }

    fn wants_output(self, vendor: u32) -> bool {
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
            if vendor == NVIDIA && settings.compute_present && settings.worker_requested {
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
    fn copy_override_can_restore_compute_or_override_the_profile() {
        use CopyQueue::{Encode, Transfer};
        assert_eq!(CopyQueue::select(false, None), Some(Encode));
        assert_eq!(CopyQueue::select(true, None), Some(Transfer));
        assert_eq!(CopyQueue::select(true, Some("encode")), Some(Encode));
        assert_eq!(CopyQueue::select(false, Some("transfer")), Some(Transfer));
        assert_eq!(CopyQueue::select(true, Some("compute")), None);
        assert_eq!(CopyQueue::select(true, Some("unknown")), Some(Transfer));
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
