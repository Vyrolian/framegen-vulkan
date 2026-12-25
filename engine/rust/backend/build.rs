// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Embeds the optical flow shaders and weights, as written by
//! generate-optical-flow-spirv.py. FGVK_FLOW_SHADERS selects another folder.
use std::{env, fmt::Write, fs, path::Path};

/// Every `[name]` with the hexadecimal 32-bit words that follow it.
fn entries(text: &str) -> Vec<(&str, Vec<u8>)> {
    let mut found: Vec<(&str, Vec<u8>)> = Vec::new();
    for line in text.lines().filter(|line| !line.starts_with('#')) {
        if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            found.push((name, Vec::new()));
            continue;
        }
        let bytes = &mut found.last_mut().expect("a name before the words").1;
        for word in line.split_whitespace() {
            let value = u32::from_str_radix(word, 16).expect("a 32-bit word");
            bytes.extend(value.to_le_bytes());
        }
    }
    found
}

fn main() {
    println!("cargo::rerun-if-env-changed=FGVK_FLOW_SHADERS");
    println!("cargo::rerun-if-changed=build.rs");
    let own = || {
        let here = env::var("CARGO_MANIFEST_DIR").expect("set by cargo");
        format!("{here}/shaders")
    };
    let folder = env::var("FGVK_FLOW_SHADERS").unwrap_or_else(|_| own());
    let out = env::var("OUT_DIR").expect("set by cargo");
    let path = Path::new(&folder).join("sleet/spirv.txt");
    println!("cargo::rerun-if-changed={}", path.display());
    let text =
        fs::read_to_string(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
    let mut index = String::from("static SLEET: &[(&str, &[u8])] = &[\n");
    for (name, bytes) in entries(&text) {
        let file = format!("{name}.bin");
        fs::write(Path::new(&out).join(&file), bytes).expect("write a shader");
        let include = format!("include_bytes!(concat!(env!(\"OUT_DIR\"), \"/{file}\"))");
        writeln!(index, "    ({name:?}, {include}),").unwrap();
    }
    index.push_str("];\n");
    fs::write(Path::new(&out).join("flow.rs"), index).expect("write the index");
}
