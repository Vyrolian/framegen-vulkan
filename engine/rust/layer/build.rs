// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! Names the build. build-release.sh adds the commit.
use std::{env, fs};

fn main() {
    let file = "../../VERSION";
    println!("cargo::rerun-if-changed={file}");
    let version = fs::read_to_string(file).expect("engine/VERSION");
    let version = version.trim();
    println!("cargo::rustc-env=FGVK_VERSION={version}");
    for (key, default) in [
        ("FGVK_LAYER_NAME", "VK_LAYER_FGVK_render"),
        ("FGVK_BUILD_FINGERPRINT", version),
    ] {
        println!("cargo::rerun-if-env-changed={key}");
        let value = env::var(key).unwrap_or_else(|_| default.to_owned());
        println!("cargo::rustc-env={key}={value}");
    }
}
