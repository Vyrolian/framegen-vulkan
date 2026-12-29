// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
use super::*;

const ENCODINGS: [Encoding; 4] = [
    Encoding::Sdr8,
    Encoding::SdrHighPrecision,
    Encoding::ScRgbLinear,
    Encoding::Hdr10Pq,
];

fn settings(width: u32, height: u32, encoding: Encoding, outputs: usize) -> Settings {
    Settings {
        extent: extent(width, height),
        encoding,
        half: false,
        destinations: 3 * outputs,
        outputs,
    }
}

fn check(settings: &Settings, fast: bool, wide: bool) {
    let graph = sleet::build(settings, fast, wide).unwrap();
    crate::graph::tests::check(&graph);
    programs(&graph).unwrap();
    assert_eq!(graph.finish.len(), settings.destinations);
    // The full model keeps other values where the check leaves its own.
    for name in ["check_vertices", "vertex_detail"] {
        let used = graph.passes.iter().any(|pass| pass.program == name);
        assert_eq!(used, fast && wide, "{name}");
    }
}

const NATIVE: Support = Support {
    lanes: Lanes::Native,
    matrices: true,
    wide: true,
};
const REQUIRED: Support = Support {
    lanes: Lanes::Required,
    matrices: false,
    wide: false,
};

#[test]
fn every_graph_is_ordered_and_matches_its_shaders() {
    for half in [false, true] {
        for fast in [false, true] {
            for outputs in 1..=4 {
                for encoding in ENCODINGS {
                    for (width, height) in [(2560, 1440), (3840, 2160), (641, 359), (1, 1)] {
                        let settings = Settings {
                            half,
                            ..settings(width, height, encoding, outputs)
                        };
                        for wide in [false, true] {
                            check(&settings, fast, wide);
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn packed_hdr10_changes_only_the_two_read_only_sources() {
    use vk::Format;
    for fast in [false, true] {
        let settings = settings(3840, 2160, Encoding::Hdr10Pq, 4);
        let mut graph = sleet::build(&settings, fast, true).unwrap();
        let original = graph.images.clone();
        for format in [
            Format::A2B10G10R10_UNORM_PACK32,
            Format::A2R10G10B10_UNORM_PACK32,
        ] {
            packed_hdr10(&mut graph, settings.encoding, format).unwrap();
            assert!(graph.images[..2].iter().all(|i| i.format == format));
            assert_eq!(graph.images[2..], original[2..]);
            assert!(graph
                .passes
                .iter()
                .flat_map(|p| &p.storage)
                .all(|&i| i >= 2));
            crate::graph::tests::check(&graph);
            for other in [
                Encoding::Sdr8,
                Encoding::SdrHighPrecision,
                Encoding::ScRgbLinear,
            ] {
                assert!(packed_hdr10(&mut graph, other, format).is_err());
            }
        }
        assert!(packed_hdr10(&mut graph, settings.encoding, Format::R8G8B8A8_UNORM).is_err());
    }
}

#[test]
fn the_full_model_is_a_diagnostic_choice() {
    let select = |value: Option<&'static str>| {
        Model::select(NATIVE, |name| {
            assert_eq!(name, "FGVK_SLEET_FAST");
            value.map(str::to_owned)
        })
    };
    assert!(select(None).fast && select(Some("1")).fast);
    assert!(!select(Some("0")).fast);
}

#[test]
fn a_device_without_matrices_uses_full_precision() {
    let model = |support| Model {
        fast: true,
        support,
    };
    assert!(model(NATIVE).half(true) && !model(NATIVE).half(false));
    assert!(!model(REQUIRED).half(true));
    assert!(model(REQUIRED).describe(true, 1).contains("fp32"));
}
