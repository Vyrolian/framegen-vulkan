// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Preserve the application's transfer function independently of arithmetic precision.
use super::{Result, UNSUPPORTED};
use crate::backend::Encoding;
use ash::vk::{self, ColorSpaceKHR as Space, Format};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::layer::swapchain::direct) struct Color {
    pub(super) format: Format,
    pub(super) encoding: Encoding,
}

impl Color {
    /// The shader's rgb10_a2 qualifier matches only this channel order.
    pub(in crate::layer::swapchain::direct) fn packed_output(self) -> bool {
        self.encoding == Encoding::Hdr10Pq && self.format == Format::A2B10G10R10_UNORM_PACK32
    }

    /// Only Sleet samples the HDR10 originals without writing them.
    pub(super) fn packed_sources(self, sleet: bool, features: vk::FormatFeatureFlags) -> bool {
        use vk::FormatFeatureFlags as Features;
        sleet
            && self.encoding == Encoding::Hdr10Pq
            && features.contains(
                Features::SAMPLED_IMAGE
                    | Features::SAMPLED_IMAGE_FILTER_LINEAR
                    | Features::BLIT_DST,
            )
    }

    pub(in crate::layer::swapchain::direct) fn classify(
        app: &vk::SwapchainCreateInfoKHR<'_>,
        wine_wayland: bool,
    ) -> Result<Self> {
        let format = app.image_format;
        let eight = matches!(
            format,
            Format::R8G8B8A8_UNORM
                | Format::R8G8B8A8_SRGB
                | Format::B8G8R8A8_UNORM
                | Format::B8G8R8A8_SRGB
        );
        let ten = matches!(
            format,
            Format::A2R10G10B10_UNORM_PACK32 | Format::A2B10G10R10_UNORM_PACK32
        );
        let float = format == Format::R16G16B16A16_SFLOAT;
        let encoding = match app.image_color_space {
            Space::PASS_THROUGH_EXT if wine_wayland => match (ten, float) {
                (true, _) => Encoding::Hdr10Pq,
                (_, true) => Encoding::ScRgbLinear,
                _ => return Err(UNSUPPORTED),
            },
            Space::SRGB_NONLINEAR | Space::PASS_THROUGH_EXT if eight => Encoding::Sdr8,
            Space::SRGB_NONLINEAR if ten || float => Encoding::SdrHighPrecision,
            Space::HDR10_ST2084_EXT if ten => Encoding::Hdr10Pq,
            Space::EXTENDED_SRGB_LINEAR_EXT if float => Encoding::ScRgbLinear,
            _ => return Err(UNSUPPORTED),
        };
        Ok(Self { format, encoding })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn packed_sources_require_filtered_hdr10_and_sleet() {
        use vk::FormatFeatureFlags as Features;
        let all =
            Features::SAMPLED_IMAGE | Features::SAMPLED_IMAGE_FILTER_LINEAR | Features::BLIT_DST;
        for format in [
            Format::A2B10G10R10_UNORM_PACK32,
            Format::A2R10G10B10_UNORM_PACK32,
        ] {
            let app = vk::SwapchainCreateInfoKHR::default()
                .image_format(format)
                .image_color_space(Space::HDR10_ST2084_EXT);
            let hdr = Color::classify(&app, false).unwrap();
            assert!(hdr.packed_sources(true, all));
            assert_eq!(
                hdr.packed_output(),
                format == Format::A2B10G10R10_UNORM_PACK32
            );
            assert!(!hdr.packed_sources(false, all));
            for missing in [
                Features::SAMPLED_IMAGE,
                Features::SAMPLED_IMAGE_FILTER_LINEAR,
                Features::BLIT_DST,
            ] {
                assert!(!hdr.packed_sources(true, all & !missing));
            }
            let sdr =
                Color::classify(&app.image_color_space(Space::SRGB_NONLINEAR), false).unwrap();
            assert!(!sdr.packed_sources(true, all));
            assert!(!sdr.packed_output());
        }
    }

    #[test]
    fn only_wine_wayland_disambiguates_high_precision_pass_through() {
        for (format, encoding) in [
            (Format::A2B10G10R10_UNORM_PACK32, Encoding::Hdr10Pq),
            (Format::A2R10G10B10_UNORM_PACK32, Encoding::Hdr10Pq),
            (Format::R16G16B16A16_SFLOAT, Encoding::ScRgbLinear),
        ] {
            let app = vk::SwapchainCreateInfoKHR::default()
                .image_format(format)
                .image_color_space(Space::PASS_THROUGH_EXT);
            assert_eq!(Color::classify(&app, true).unwrap().encoding, encoding);
            assert_eq!(Color::classify(&app, false), Err(UNSUPPORTED));
        }
        let app = vk::SwapchainCreateInfoKHR::default()
            .image_format(Format::R8G8B8A8_UNORM)
            .image_color_space(Space::PASS_THROUGH_EXT);
        assert_eq!(
            Color::classify(&app, false).unwrap().encoding,
            Encoding::Sdr8
        );
        assert_eq!(Color::classify(&app, true), Err(UNSUPPORTED));
    }
    #[test]
    fn color_space_and_storage_are_independent() {
        let classify = |format, space| {
            Color::classify(
                &vk::SwapchainCreateInfoKHR::default()
                    .image_format(format)
                    .image_color_space(space),
                false,
            )
            .map(|c| c.encoding)
        };
        for format in [
            Format::A2R10G10B10_UNORM_PACK32,
            Format::A2B10G10R10_UNORM_PACK32,
        ] {
            assert_eq!(
                classify(format, Space::SRGB_NONLINEAR),
                Ok(Encoding::SdrHighPrecision)
            );
            assert_eq!(
                classify(format, Space::HDR10_ST2084_EXT),
                Ok(Encoding::Hdr10Pq)
            );
            assert_eq!(classify(format, Space::PASS_THROUGH_EXT), Err(UNSUPPORTED));
            assert_eq!(classify(format, Space::HDR10_HLG_EXT), Err(UNSUPPORTED));
        }
        let float = Format::R16G16B16A16_SFLOAT;
        assert_eq!(
            classify(float, Space::EXTENDED_SRGB_LINEAR_EXT),
            Ok(Encoding::ScRgbLinear)
        );
        assert_eq!(
            classify(float, Space::SRGB_NONLINEAR),
            Ok(Encoding::SdrHighPrecision)
        );
        assert_eq!(classify(float, Space::HDR10_ST2084_EXT), Err(UNSUPPORTED));
        assert_eq!(
            classify(Format::B8G8R8A8_SRGB, Space::SRGB_NONLINEAR),
            Ok(Encoding::Sdr8)
        );
        assert_eq!(
            classify(Format::R8G8B8A8_UNORM, Space::HDR10_ST2084_EXT),
            Err(UNSUPPORTED)
        );
    }
}
