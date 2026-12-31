// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! Only watches the presents that reach this layer. The device, its swapchains and
//! every call stay as they were asked for.
use super::super::surface::{monotonic, Frame, Trace};
use super::{reflex::Markers, Status};
use ash::vk;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};

/// Not in the bindings yet. `VkSetPresentConfigNV`, on every present or on none.
const PRESENT_CONFIG: vk::StructureType = vk::StructureType::from_raw(1_000_613_000);
const PRESENT_ID_2: vk::StructureType = vk::StructureType::from_raw(1_000_479_001);

/// The launcher asks for it.
pub(in crate::layer) fn wanted() -> bool {
    static WANTED: OnceLock<bool> = OnceLock::new();
    super::super::LAUNCHER.get().is_some()
        && *WANTED.get_or_init(|| std::env::var_os("FGVK_WATCH").is_some_and(|v| v == "1"))
}

/// What a present says about its image.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Image {
    /// The number of the application's frame, on a real image only.
    id: u64,
    generated: bool,
}

impl Image {
    /// The application's number is passed on with the real image. A swapchain
    /// without generated images has no mark either.
    ///
    /// # Safety
    /// The chain is valid for one swapchain.
    unsafe fn read(chain: *const std::ffi::c_void) -> Self {
        let (mut id, mut marked) = (0, false);
        let mut next = chain.cast::<vk::BaseInStructure<'_>>();
        // SAFETY: every node starts with the common header, and its tag fixes
        // the type. Both versions of the number share one layout.
        unsafe {
            while let Some(node) = next.as_ref() {
                if node.s_type == vk::StructureType::PRESENT_ID_KHR || node.s_type == PRESENT_ID_2 {
                    let ids = &*next.cast::<vk::PresentIdKHR<'_>>();
                    id = ids.p_present_ids.as_ref().copied().unwrap_or(0);
                }
                marked |= node.s_type == PRESENT_CONFIG;
                next = node.p_next;
            }
        }
        Self {
            id,
            generated: marked && id == 0,
        }
    }
}

struct Output {
    trace: Trace,
    ordinal: u64,
    /// Generated images since the last real one. They belong to the next.
    generated: usize,
    unidentified: Option<Frame>,
}

struct Watched {
    handle: vk::SwapchainKHR,
    mode: vk::PresentModeKHR,
    markers: Mutex<Markers>,
    output: Mutex<Output>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Default)]
pub(super) struct Swapchains(Mutex<Vec<Arc<Watched>>>);

impl Swapchains {
    fn find(&self, handle: vk::SwapchainKHR) -> Option<Arc<Watched>> {
        lock(&self.0).iter().find(|w| w.handle == handle).cloned()
    }

    pub(super) fn open(
        &self,
        handle: vk::SwapchainKHR,
        mode: vk::PresentModeKHR,
        trace: Option<Trace>,
    ) {
        let Some(trace) = trace else { return };
        lock(&self.0).push(Arc::new(Watched {
            handle,
            mode,
            markers: Mutex::default(),
            output: Mutex::new(Output {
                trace,
                ordinal: 0,
                generated: 0,
                unidentified: None,
            }),
        }));
    }

    pub(super) fn close(&self, handle: vk::SwapchainKHR) {
        lock(&self.0).retain(|w| w.handle != handle);
    }

    pub(super) fn marker(&self, handle: vk::SwapchainKHR, marker: vk::LatencyMarkerNV, id: u64) {
        if let Some(watched) = self.find(handle) {
            lock(&watched.markers).note(marker, id);
        }
    }

    /// # Safety
    /// The caller's present info is null or valid.
    pub(super) unsafe fn present(
        &self,
        info: *const vk::PresentInfoKHR<'_>,
        call: impl FnOnce() -> Status,
    ) -> Status {
        // SAFETY: a valid info names as many swapchains as it counts.
        let found = unsafe {
            info.as_ref()
                .filter(|i| i.swapchain_count == 1 && !i.p_swapchains.is_null())
                .and_then(|i| Some((self.find(*i.p_swapchains)?, Image::read(i.p_next))))
        };
        let Some((watched, image)) = found else {
            return call();
        };
        let reflex = lock(&watched.markers).frame();
        let mut output = lock(&watched.output);
        output.present(&watched, image, reflex, call)
    }
}

impl Output {
    fn present(
        &mut self,
        watched: &Watched,
        image: Image,
        reflex: u64,
        call: impl FnOnce() -> Status,
    ) -> Status {
        self.ordinal += 1;
        let id = if reflex != 0 { reflex } else { image.id };
        if self.generated == 0 {
            let entered = monotonic();
            let frame = Frame {
                entered,
                reflex: id,
                swapchain: watched.handle,
                multiplier: 0,
                mode: watched.mode,
                ..Frame::default()
            };
            self.unidentified = (id == 0).then_some(frame);
            self.trace.source_at(entered, frame);
        } else if id != 0 {
            if let Some(mut frame) = self.unidentified.take() {
                frame.reflex = id;
                self.trace.identify(frame);
            }
        }
        self.generated = if image.generated {
            self.generated + 1
        } else {
            0
        };
        self.trace.present(self.ordinal, self.generated, call)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ptr;

    #[test]
    fn only_the_real_image_has_a_number() {
        let numbers = [118];
        for number in [vk::StructureType::PRESENT_ID_KHR, PRESENT_ID_2] {
            let mut id = vk::PresentIdKHR::default().present_ids(&numbers);
            id.s_type = number;
            let id = ptr::from_ref(&id).cast();
            let mut mark = vk::BaseInStructure {
                s_type: PRESENT_CONFIG,
                ..Default::default()
            };
            let read = |chain: *const std::ffi::c_void| {
                // SAFETY: the chain consists of the live nodes above.
                let image = unsafe { Image::read(chain) };
                (image.id, image.generated)
            };
            assert_eq!(read(ptr::from_ref(&mark).cast()), (0, true));
            mark.p_next = id;
            assert_eq!(read(ptr::from_ref(&mark).cast()), (118, false));
            assert_eq!(read(id.cast()), (118, false));
            assert_eq!(read(ptr::null()), (0, false));
        }
    }
}
