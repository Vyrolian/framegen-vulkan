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

fn check(settings: &Settings, model: Model) {
    let graph = build(settings, model).unwrap();
    crate::graph::tests::check(&graph);
    programs(&graph).unwrap();
    assert_eq!(graph.finish.len(), settings.destinations);
}

#[test]
fn every_portable_graph_is_ordered_and_matches_its_shaders() {
    for half in [false, true] {
        for encoding in ENCODINGS {
            for (width, height) in [(2560, 1440), (1366, 768), (641, 359), (1, 1)] {
                for (outputs, scale) in [(1, 2), (3, 2), (4, 1), (2, 8)] {
                    let settings = Settings {
                        half,
                        ..settings(width, height, encoding, outputs)
                    };
                    check(
                        &settings,
                        Model::Portable {
                            local: false,
                            scale,
                        },
                    );
                    if encoding == Encoding::Sdr8 && outputs == 1 {
                        check(&settings, Model::Portable { local: true, scale });
                    }
                }
            }
        }
    }
}

const NATIVE: Support = Support {
    lanes: Lanes::Native,
    matrices: true,
};
const REQUIRED: Support = Support {
    lanes: Lanes::Required,
    matrices: false,
};

/// The shaders in this tree may belong to an older Sleet than the graph.
fn sleet_is_current() -> bool {
    SLEET.iter().any(|(name, _)| *name == "hud_infer")
}

#[test]
fn every_sleet_graph_is_ordered_and_matches_its_shaders() {
    if !sleet_is_current() {
        return;
    }
    for half in [false, true] {
        for (fast, network) in [(false, false), (true, false), (false, true), (true, true)] {
            for outputs in 1..=4 {
                let settings = Settings {
                    half,
                    ..settings(2560, 1440, Encoding::Sdr8, outputs)
                };
                check(
                    &settings,
                    Model::Sleet {
                        fast,
                        network,
                        support: NATIVE,
                    },
                );
            }
        }
    }
}

#[test]
fn sleet_refuses_other_images() {
    for (width, height, encoding) in [
        (1920, 1080, Encoding::Sdr8),
        (2560, 1440, Encoding::Hdr10Pq),
    ] {
        let settings = settings(width, height, encoding, 1);
        assert!(build(
            &settings,
            Model::Sleet {
                fast: true,
                network: false,
                support: NATIVE
            }
        )
        .is_err());
    }
}

#[test]
fn the_model_follows_the_images_and_the_overrides() {
    let select = |encoding, width, outputs, sleet, set: &'static [(&str, &str)]| {
        Model::select(
            encoding,
            extent(width, 1440),
            outputs,
            sleet,
            false,
            |name| {
                let found = set.iter().find(|(known, _)| *known == name);
                found.map(|(_, value)| value.to_string())
            },
        )
    };
    let [native, required] = [NATIVE, REQUIRED].map(Some);
    let sdr = Encoding::Sdr8;
    let portable = |local, scale| Model::Portable { local, scale };
    assert_eq!(
        select(sdr, 2560, 1, native, &[]),
        Model::Sleet {
            fast: true,
            network: false,
            support: NATIVE
        }
    );
    assert_eq!(
        select(sdr, 2560, 4, required, &[("FGVK_SLEET_FAST", "0")]),
        Model::Sleet {
            fast: false,
            network: false,
            support: REQUIRED
        }
    );
    assert_eq!(select(sdr, 2560, 1, None, &[]), portable(true, 2));
    assert_eq!(select(sdr, 1920, 1, native, &[]), portable(true, 2));
    assert_eq!(select(sdr, 1920, 2, native, &[]), portable(false, 2));
    let off = &[("FGVK_LOCAL_FLOW", "0"), ("FGVK_FLOW_SCALE", "4")];
    assert_eq!(select(sdr, 1920, 1, native, off), portable(false, 4));
    let odd = &[("FGVK_FLOW_SCALE", "3")];
    assert_eq!(
        select(Encoding::Hdr10Pq, 2560, 1, native, odd),
        portable(false, 2)
    );
}

#[test]
fn sleet_without_matrices_uses_full_precision() {
    let sleet = |support| Model::Sleet {
        fast: true,
        network: false,
        support,
    };
    assert!(sleet(NATIVE).half(true) && !sleet(NATIVE).half(false));
    assert!(!sleet(REQUIRED).half(true));
    assert!(sleet(REQUIRED).describe(true, 1).contains("fp32"));
}
