// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Structural checks on SPIR-V, and the two edits the model's shaders need.
use crate::{Error, Result};
use std::collections::{BTreeMap, HashMap};

pub mod split;

/// Descriptors one shader stage binds, in the model's fixed register order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Contract {
    pub sampled: u32,
    pub storage: u32,
    pub uniforms: u32,
    pub samplers: u32,
    /// Read-only storage buffers.
    pub buffers: u32,
}

/// First binding of each kind of descriptor in set zero.
pub const UNIFORMS: u32 = 0;
pub const SAMPLERS: u32 = 16;
pub const SAMPLED: u32 = 32;
pub const STORAGE: u32 = 48;
pub const BUFFERS: u32 = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Uniform,
    Sampler,
    Sampled,
    Storage,
    Buffer,
    Other,
}

impl Contract {
    pub const fn new(sampled: u32, storage: u32, uniforms: u32, samplers: u32) -> Self {
        Self {
            sampled,
            storage,
            uniforms,
            samplers,
            buffers: 0,
        }
    }

    pub const fn with_buffers(self, buffers: u32) -> Self {
        Self { buffers, ..self }
    }

    fn bindings(self) -> Bindings {
        [
            (UNIFORMS, self.uniforms, Kind::Uniform),
            (SAMPLERS, self.samplers, Kind::Sampler),
            (SAMPLED, self.sampled, Kind::Sampled),
            (STORAGE, self.storage, Kind::Storage),
            (BUFFERS, self.buffers, Kind::Buffer),
        ]
        .into_iter()
        .flat_map(|(base, count, kind)| (0..count).map(move |i| ((0, base + i), kind)))
        .collect()
    }
}

pub fn words(bytes: &[u8]) -> Result<Vec<u32>> {
    let (words, []) = bytes.as_chunks::<4>() else {
        return Err(Error::new("SPIR-V size is not a whole number of words"));
    };
    Ok(words.iter().map(|w| u32::from_le_bytes(*w)).collect())
}

const MAGIC: u32 = 0x0723_0203;
const HEADER: usize = 5;

/// Every instruction as its offset, opcode and words, bounds already checked.
fn instructions(code: &[u32]) -> Result<Vec<(usize, u32, &[u32])>> {
    if code.len() < HEADER || code[0] != MAGIC || code[3] == 0 || code[4] != 0 {
        return Err(Error::new("invalid SPIR-V header"));
    }
    let mut result = Vec::new();
    let mut offset = HEADER;
    while offset < code.len() {
        let count = (code[offset] >> 16) as usize;
        let words = code
            .get(offset..offset + count)
            .filter(|w| !w.is_empty())
            .ok_or_else(|| Error::new("malformed SPIR-V instruction"))?;
        result.push((offset, code[offset] & 0xffff, words));
        offset += count;
    }
    Ok(result)
}

fn text(words: &[u32]) -> Option<Vec<u8>> {
    let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    let end = bytes.iter().position(|&b| b == 0)?;
    Some(bytes[..end].to_vec())
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Info {
    pub float16: bool,
    /// The shader binds nothing beyond its contract.
    pub exact: bool,
}

/// Check the structure, a compute `main` and every descriptor the renderer
/// binds. Other declarations stay subject to Vulkan's own validation.
pub fn validate(code: &[u32], required: Contract) -> Result<Info> {
    let (mut info, actual) = interface(code)?;
    let expected = required.bindings();
    for (slot, kind) in &expected {
        if actual.get(slot) != Some(kind) {
            return Err(Error::new(format!(
                "descriptor binding {} is missing or has another type",
                slot.1
            )));
        }
    }
    info.exact = actual == expected;
    Ok(info)
}

/// Like `validate` for a shader of our own. It may leave descriptors unused,
/// but must not declare one that the renderer does not bind.
pub fn validate_own(code: &[u32], bound: Contract) -> Result<()> {
    let (_, actual) = interface(code)?;
    let bound = bound.bindings();
    match actual
        .iter()
        .find(|(slot, kind)| bound.get(slot) != Some(kind))
    {
        None => Ok(()),
        Some((slot, _)) => Err(Error::new(format!(
            "descriptor binding {} is not bound or has another type",
            slot.1
        ))),
    }
}

type Bindings = BTreeMap<(u32, u32), Kind>;

fn interface(code: &[u32]) -> Result<(Info, Bindings)> {
    #[derive(Clone, Copy)]
    enum Type {
        Image { sampled: u32 },
        Sampler,
        Pointer { to: u32 },
    }
    let mut types = HashMap::new();
    let mut variables = HashMap::new();
    let mut sets = HashMap::new();
    let mut slots = HashMap::new();
    let mut info = Info::default();
    let (mut shader, mut main) = (false, false);
    for (_, opcode, w) in instructions(code)? {
        match (opcode, w.len()) {
            (17, 2..) => shader |= w[1] == 1,
            (15, 4..) if w[1] == 5 => {
                let name = text(&w[3..]).ok_or_else(|| Error::new("unterminated SPIR-V name"))?;
                main |= name == b"main";
            }
            (22, 3) => info.float16 |= w[2] == 16,
            (25, 9..) => drop(types.insert(w[1], Type::Image { sampled: w[7] })),
            (26, 2..) => drop(types.insert(w[1], Type::Sampler)),
            (32, 4..) => drop(types.insert(w[1], Type::Pointer { to: w[3] })),
            (59, 4..) => drop(variables.insert(w[2], (w[1], w[3]))),
            (71, 4..) if w[2] == 33 => drop(slots.insert(w[1], w[3])),
            (71, 4..) if w[2] == 34 => drop(sets.insert(w[1], w[3])),
            _ => {}
        }
    }
    if !shader || !main {
        return Err(Error::new("not a SPIR-V compute shader with main"));
    }
    let mut actual = BTreeMap::new();
    for (id, (pointer, storage)) in variables {
        let (Some(&set), Some(&slot)) = (sets.get(&id), slots.get(&id)) else {
            continue;
        };
        let target = match types.get(&pointer) {
            Some(Type::Pointer { to }) => types.get(to),
            _ => None,
        };
        let kind = match (storage, types.get(&pointer), target) {
            (2, Some(Type::Pointer { .. }), _) => Kind::Uniform,
            (12, Some(Type::Pointer { .. }), _) => Kind::Buffer,
            (0, _, Some(Type::Sampler)) => Kind::Sampler,
            (0, _, Some(Type::Image { sampled: 1 })) => Kind::Sampled,
            (0, _, Some(Type::Image { sampled: 2 })) => Kind::Storage,
            _ => Kind::Other,
        };
        if actual.insert((set, slot), kind).is_some() {
            return Err(Error::new("SPIR-V declares a descriptor binding twice"));
        }
    }
    Ok((info, actual))
}

/// Storage image formats, by their SPIR-V number.
pub const RGBA16F: u32 = 2;
pub const RGBA8: u32 = 4;
pub const R8: u32 = 15;

/// Give every storage image an explicit format. This drops the optional
/// device feature for writing without one.
pub fn set_storage_format(code: &mut [u32], format: u32) -> Result<()> {
    const SHADER: u32 = 1;
    const EXTENDED: u32 = 49;
    const WITHOUT_FORMAT: u32 = 56;
    let capability = if format == R8 { EXTENDED } else { SHADER };
    let mut declared = capability == SHADER;
    let mut edits = Vec::new();
    for (offset, opcode, w) in instructions(code)? {
        match (opcode, w.len()) {
            (17, 2..) if w[1] == WITHOUT_FORMAT => {
                edits.push((offset + 1, capability));
                declared = true;
            }
            (17, 2..) => declared |= w[1] == capability,
            (25, 9..) if w[7] == 2 => edits.push((offset + 8, format)),
            _ => {}
        }
    }
    if !declared || !edits.iter().any(|&(_, value)| value == format) {
        return Err(Error::new("shader cannot declare its storage image format"));
    }
    for (offset, value) in edits {
        code[offset] = value;
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests;
