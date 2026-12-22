// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Embeds the optical flow shaders and weights. The C++ headers written by
//! generate-optical-flow-spirv.py are the only copy, so both renderers always
//! run the same code. FGVK_FLOW_SHADERS selects another source tree's folder.
use std::{env, fmt::Write, fs, path::Path};

/// Every `inline constexpr uint32_t NAME[] = { ... };` of a header.
fn arrays(text: &str) -> Vec<(&str, Vec<u8>)> {
    let mut found = Vec::new();
    let mut rest = text;
    while let Some((_, after)) = rest.split_once("inline constexpr uint32_t ") {
        let (name, after) = after.split_once("[] = {").expect("an array");
        let (body, after) = after.split_once("};").expect("the end of an array");
        let words = body.split(',').map(str::trim).filter(|w| !w.is_empty());
        let bytes = words
            .flat_map(|word| {
                let word = word.trim_end_matches(['u', 'U']);
                let value = match word.strip_prefix("0x") {
                    Some(hex) => u32::from_str_radix(hex, 16),
                    None => word.parse(),
                };
                value.expect("a 32-bit word").to_le_bytes()
            })
            .collect();
        found.push((name, bytes));
        rest = after;
    }
    found
}

fn main() {
    println!("cargo::rerun-if-env-changed=FGVK_FLOW_SHADERS");
    println!("cargo::rerun-if-changed=build.rs");
    let own = || {
        let here = env::var("CARGO_MANIFEST_DIR").expect("set by cargo");
        format!("{here}/../../fgvk-backend/src/shaders/optical_flow")
    };
    let folder = env::var("FGVK_FLOW_SHADERS").unwrap_or_else(|_| own());
    let out = env::var("OUT_DIR").expect("set by cargo");
    let mut index = String::new();
    for (table, header) in [("PORTABLE", "spirv.hpp"), ("SLEET", "sleet/spirv.hpp")] {
        let path = Path::new(&folder).join(header);
        println!("cargo::rerun-if-changed={}", path.display());
        let text =
            fs::read_to_string(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
        writeln!(index, "static {table}: &[(&str, &[u8])] = &[").unwrap();
        for (name, bytes) in arrays(&text) {
            let file = format!("{table}-{name}.bin");
            fs::write(Path::new(&out).join(&file), bytes).expect("write a shader");
            let include = format!("include_bytes!(concat!(env!(\"OUT_DIR\"), \"/{file}\"))");
            writeln!(index, "    ({name:?}, {include}),").unwrap();
        }
        index.push_str("];\n");
    }
    fs::write(Path::new(&out).join("flow.rs"), index).expect("write the index");
}
