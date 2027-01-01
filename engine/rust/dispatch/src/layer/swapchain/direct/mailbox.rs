// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2027 Vyrolian
//! Translate only the driver's IMMEDIATE requests. Keep the original list
//! for validation and preserve mode changes in both directions.
use ash::vk::{self, PresentModeKHR as Mode, StructureType as Tag};

pub(in crate::layer::swapchain) struct Modes {
    pub(super) declared: Vec<Mode>,
    pub(super) prefer_mailbox: bool,
}

pub(super) fn translate(mode: Mode) -> Mode {
    if mode == Mode::IMMEDIATE {
        Mode::MAILBOX
    } else {
        mode
    }
}

/// Scratch storage for the driver call. The game can include its format list
/// and latency node in either order alongside the dynamic modes.
#[derive(Default)]
pub(in crate::layer::swapchain) struct Lower<'a> {
    list: vk::SwapchainPresentModesCreateInfoEXT<'a>,
    formats: vk::ImageFormatListCreateInfo<'a>,
    latency: vk::SwapchainLatencyCreateInfoNV<'a>,
}

impl Modes {
    /// # Safety
    /// The original chain was checked by declared_modes and stays live
    /// until the driver returns. Only private copies of nodes are linked.
    pub(in crate::layer::swapchain) unsafe fn lower<'a>(
        &'a self,
        mut app: vk::SwapchainCreateInfoKHR<'a>,
        scratch: &'a mut Lower<'a>,
        replacement: &'a mut Vec<Mode>,
        wsi: bool,
    ) -> (vk::SwapchainCreateInfoKHR<'a>, &'a [Mode]) {
        if !self.prefer_mailbox || !wsi {
            return (app, &self.declared);
        }
        app.present_mode = translate(app.present_mode);
        if self.declared.is_empty() || self.declared.contains(&Mode::MAILBOX) {
            return (app, &self.declared);
        }
        // Some applications only declare FIFO and IMMEDIATE. Replace the
        // latter in the lower list too, before adding any layer-owned nodes.
        replacement.extend(self.declared.iter().copied().map(translate));
        scratch.list = vk::SwapchainPresentModesCreateInfoEXT::default().present_modes(replacement);
        let mut next = app.p_next.cast::<vk::BaseInStructure<'_>>();
        app.p_next = std::ptr::null();
        // SAFETY: prepare accepted at most one node of each of these types.
        // Copies retain only the original arrays, live until lower creation.
        unsafe {
            while let Some(header) = next.as_ref() {
                let node = next;
                next = header.p_next;
                match header.s_type {
                    Tag::SWAPCHAIN_PRESENT_MODES_CREATE_INFO_EXT => {}
                    Tag::IMAGE_FORMAT_LIST_CREATE_INFO => {
                        scratch.formats = *node.cast();
                        scratch.formats.p_next = app.p_next;
                        app.p_next = std::ptr::from_ref(&scratch.formats).cast();
                    }
                    Tag::SWAPCHAIN_LATENCY_CREATE_INFO_NV => {
                        scratch.latency = *node.cast();
                        scratch.latency.p_next = app.p_next;
                        app.p_next = std::ptr::from_ref(&scratch.latency).cast();
                    }
                    _ => unreachable!("checked swapchain creation chain"),
                }
            }
        }
        (app.push_next(&mut scratch.list), replacement)
    }
}

#[cfg(test)]
mod tests {
    use super::super::{output::id::declared_modes, support::view_formats};
    use super::*;

    #[test]
    fn lower_only_rewrites_immediate_and_preserves_metadata() {
        let declared = [Mode::FIFO, Mode::IMMEDIATE];
        let formats = [vk::Format::R8G8B8A8_UNORM];
        let mut list = vk::SwapchainPresentModesCreateInfoEXT::default().present_modes(&declared);
        let mut views = vk::ImageFormatListCreateInfo::default().view_formats(&formats);
        let mut latency = vk::SwapchainLatencyCreateInfoNV::default().latency_mode_enable(true);
        let app = vk::SwapchainCreateInfoKHR::default()
            .present_mode(Mode::IMMEDIATE)
            .push_next(&mut latency)
            .push_next(&mut list)
            .push_next(&mut views);
        for (prefer_mailbox, wsi) in [(true, true), (true, false), (false, true)] {
            let modes = Modes {
                declared: declared.to_vec(),
                prefer_mailbox,
            };
            let mut scratch = Lower::default();
            let mut replacement = Vec::new();
            // SAFETY: all nodes and arrays live through the checks.
            unsafe {
                let (lower, used) = modes.lower(app, &mut scratch, &mut replacement, wsi);
                let expected = if prefer_mailbox && wsi {
                    Mode::MAILBOX
                } else {
                    Mode::IMMEDIATE
                };
                assert_eq!(lower.present_mode, expected);
                assert_eq!(used, [Mode::FIFO, expected]);
                assert_eq!(declared_modes(&lower).unwrap(), used);
                assert_eq!(view_formats(&lower), formats);
                assert_eq!(app.present_mode, Mode::IMMEDIATE);
                assert_eq!(declared_modes(&app).unwrap(), declared);
            }
        }
    }

    #[test]
    fn static_and_dynamic_modes_preserve_vsync() {
        for mode in [
            Mode::IMMEDIATE,
            Mode::MAILBOX,
            Mode::FIFO,
            Mode::FIFO_RELAXED,
        ] {
            for declared in [
                vec![],
                vec![
                    Mode::IMMEDIATE,
                    Mode::MAILBOX,
                    Mode::FIFO,
                    Mode::FIFO_RELAXED,
                ],
            ] {
                let modes = Modes {
                    declared,
                    prefer_mailbox: true,
                };
                let mut list = vk::SwapchainPresentModesCreateInfoEXT::default()
                    .present_modes(&modes.declared);
                let mut app = vk::SwapchainCreateInfoKHR::default().present_mode(mode);
                if !modes.declared.is_empty() {
                    app = app.push_next(&mut list);
                }
                let mut scratch = Lower::default();
                let mut replacement = Vec::new();
                // SAFETY: list and its mode array stay live through the checks.
                let (lower, used) =
                    unsafe { modes.lower(app, &mut scratch, &mut replacement, true) };
                assert_eq!(used, modes.declared);
                assert_eq!(
                    lower.present_mode,
                    if mode == Mode::IMMEDIATE {
                        Mode::MAILBOX
                    } else {
                        mode
                    }
                );
                assert_eq!(lower.p_next, app.p_next);
            }
        }
    }
}
