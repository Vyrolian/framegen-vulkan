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

fn check(settings: &Settings, fast: bool) {
    let graph = sleet::build(settings, fast).unwrap();
    crate::graph::tests::check(&graph);
    programs(&graph).unwrap();
    assert_eq!(graph.finish.len(), settings.destinations);
}

const NATIVE: Support = Support {
    lanes: Lanes::Native,
    matrices: true,
};
const REQUIRED: Support = Support {
    lanes: Lanes::Required,
    matrices: false,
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
                        check(&settings, fast);
                    }
                }
            }
        }
    }
}

/// Such pictures already are what the model works on.
#[test]
fn only_other_sizes_and_encodings_go_through_the_canvas() {
    let drawn = |width, height, encoding| {
        let graph = sleet::build(&settings(width, height, encoding, 1), true).unwrap();
        let mut names = graph.passes.iter().map(|pass| pass.program);
        names.any(|name| name.starts_with("canvas"))
    };
    assert!(!drawn(2560, 1440, Encoding::Sdr8));
    assert!(drawn(1920, 1080, Encoding::Sdr8));
    assert!(drawn(2560, 1440, Encoding::SdrHighPrecision));
    assert!(drawn(2560, 1440, Encoding::Hdr10Pq));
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
