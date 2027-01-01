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
        packed_output: false,
        destinations: 3 * outputs,
        outputs,
    }
}

fn check(settings: &Settings, fast: bool, wide: bool) {
    let graph = sleet::build(settings, fast, wide).unwrap();
    crate::graph::tests::check(&graph);
    programs(&graph).unwrap();
    assert_eq!(graph.finish.len(), settings.destinations);
    if settings.outputs == 1 {
        let scales: Vec<_> = graph
            .pair
            .iter()
            .enumerate()
            .filter(|(_, batch)| graph.passes[batch[0][0]].program == "coarse_scale")
            .map(|(i, _)| i + 1)
            .collect();
        assert_eq!(SEARCH_SPLITS, [scales[0], *scales.last().unwrap()]);
        assert!(SEARCH_SPLITS[1] < graph.pair.len());
    }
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
fn packed_outputs_share_one_float_background_and_never_read_the_destination() {
    for fast in [false, true] {
        for outputs in 1..=4 {
            let settings = Settings {
                packed_output: true,
                ..settings(1247, 701, Encoding::Hdr10Pq, outputs)
            };
            check(&settings, fast, true);
            let mut graph = sleet::build(&settings, fast, true).unwrap();
            let format = vk::Format::A2B10G10R10_UNORM_PACK32;
            packed_hdr10(&mut graph, settings.encoding, format).unwrap();
            crate::graph::tests::check(&graph);
            let end = 2 + settings.destinations;
            assert!(graph.images[..end].iter().all(|i| i.format == format));
            let mut background = None;
            for pass in &graph.passes {
                assert!(pass.sampled.iter().all(|i| !(2..end).contains(i)));
                if pass.storage.iter().any(|i| (2..end).contains(i)) {
                    assert!(pass.program.ends_with("_packed"));
                    let image = if pass.program == "hud_restore_packed" {
                        pass.sampled[6]
                    } else {
                        pass.storage[1]
                    };
                    assert_eq!(graph.images[image].format, HIGH);
                    assert_eq!(*background.get_or_insert(image), image);
                }
            }
            assert!(background.is_some());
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
            value
                .filter(|_| name == "FGVK_SLEET_FAST")
                .map(str::to_owned)
        })
    };
    assert!(select(None).fast && select(Some("1")).fast);
    assert!(!select(Some("0")).fast);
}

#[test]
fn split_generation_requires_an_explicit_request_and_one_output() {
    for value in [None, Some("0"), Some("1"), Some("yes")] {
        let model = Model::select(NATIVE, |name| {
            value
                .filter(|_| name == "FGVK_SLEET_SPLIT")
                .map(str::to_owned)
        });
        assert!(model.fast);
        assert_eq!(model.split, value == Some("1"));
        for outputs in 1..=4 {
            assert_eq!(
                model.describe(true, outputs).contains("split=1"),
                value == Some("1") && outputs == 1
            );
        }
    }
}

#[test]
fn a_device_without_matrices_uses_full_precision() {
    let model = |support| Model {
        fast: true,
        split: false,
        support,
    };
    assert!(model(NATIVE).half(true) && !model(NATIVE).half(false));
    assert!(!model(REQUIRED).half(true));
    assert!(model(REQUIRED).describe(true, 1).contains("fp32"));
}
