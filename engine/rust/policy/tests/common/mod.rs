// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
use std::{path::Path, process::Command};

pub fn reference(name: &str) -> Command {
    let exe = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    let status = Command::new(std::env::var_os("CXX").unwrap_or_else(|| "c++".into()))
        .args([
            "-std=c++20",
            "-I../../fgvk-render/src",
            "-I../../fgvk-common/include",
        ])
        .arg(format!("tests/{name}.cpp"))
        .arg("-o")
        .arg(&exe)
        .status()
        .unwrap();
    assert!(status.success());
    Command::new(exe)
}
