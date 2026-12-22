// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
use std::{path::Path, process::Command};

pub fn reference(name: &str) -> String {
    let exe = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    let revision = include_str!("../../../../vulkan-headers-revision.txt").trim();
    let include = std::env::var_os("FGVK_VULKAN_HEADERS_INCLUDE_DIR")
        .unwrap_or_else(|| format!("../../build/vulkan-headers/{revision}/include").into());
    let status = Command::new(std::env::var_os("CXX").unwrap_or_else(|| "c++".into()))
        .args([
            "-std=c++20",
            "-I../../fgvk-render/src",
            "-I../../fgvk-common/include",
            "-I",
        ])
        .arg(include)
        .arg(format!("tests/{name}.cpp"))
        .arg("-o")
        .arg(&exe)
        .status()
        .unwrap();
    assert!(
        status.success(),
        "set FGVK_VULKAN_HEADERS_INCLUDE_DIR to the Vulkan headers include directory"
    );
    let output = Command::new(exe).output().unwrap();
    assert!(output.status.success());
    String::from_utf8(output.stdout).unwrap()
}
