// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Checks on DirectX shader containers, before a translator sees them.
use crate::{spirv::Contract, Error, Result};
use std::collections::BTreeSet;

const DXBC: u32 = u32::from_le_bytes(*b"DXBC");
const SHDR: u32 = u32::from_le_bytes(*b"SHDR");
const SHEX: u32 = u32::from_le_bytes(*b"SHEX");
const RDEF: u32 = u32::from_le_bytes(*b"RDEF");
/// Compute shader model 5.0. Other versions lay their bindings out differently.
const CS_5_0: u32 = 0x4353_0500;

fn word(data: &[u8], offset: usize) -> Result<u32> {
    offset
        .checked_add(4)
        .and_then(|end| data.get(offset..end))
        .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
        .ok_or_else(|| Error::new("truncated DXBC container"))
}

/// The chunks of a container with shader bytecode. Unknown chunks and
/// trailing vendor data are accepted.
fn chunks(data: &[u8]) -> Result<Vec<(u32, &[u8])>> {
    if word(data, 0)? != DXBC {
        return Err(Error::new("not a DXBC container"));
    }
    let size = word(data, 24)? as usize;
    let count = word(data, 28)? as usize;
    let data = data
        .get(..size)
        .filter(|d| count != 0 && count <= d.len().saturating_sub(32) / 4)
        .ok_or_else(|| Error::new("invalid DXBC container size"))?;
    let mut ranges = Vec::new();
    let mut chunks = Vec::new();
    for index in 0..count {
        let start = word(data, 32 + index * 4)? as usize;
        let kind = word(data, start)?;
        let length = word(data, start.saturating_add(4))? as usize;
        let body = data
            .get(start + 8..)
            .and_then(|d| d.get(..length))
            .filter(|_| start >= 32 + count * 4)
            .ok_or_else(|| Error::new("invalid DXBC chunk"))?;
        ranges.push((start, start + 8 + length));
        chunks.push((kind, body));
    }
    ranges.sort_unstable();
    if ranges.windows(2).any(|w| w[1].0 < w[0].1) {
        return Err(Error::new("overlapping DXBC chunks"));
    }
    if !chunks.iter().any(|&(kind, _)| kind == SHDR || kind == SHEX) {
        return Err(Error::new("DXBC container has no shader bytecode"));
    }
    Ok(chunks)
}

/// Prove a stage's role by its exact interface. Resource numbers alone are
/// not enough, because an update can move the whole table.
pub fn validate(data: &[u8], required: Contract) -> Result<()> {
    let wrong = || Error::new("DXBC reflection does not match the expected bindings");
    let chunks = chunks(data)?;
    let mut reflections = chunks.iter().filter(|&&(kind, _)| kind == RDEF);
    let (Some(&(_, reflection)), None) = (reflections.next(), reflections.next()) else {
        return Err(Error::new("DXBC container needs exactly one reflection"));
    };
    if word(reflection, 16)? != CS_5_0 {
        return Err(Error::new("unsupported DXBC reflection version"));
    }
    let count = word(reflection, 8)? as usize;
    let table = word(reflection, 12)? as usize;
    let table = reflection
        .get(table..)
        .filter(|t| table >= 28 && count <= t.len() / 32)
        .ok_or_else(|| Error::new("truncated DXBC reflection"))?;

    // D3D_SHADER_INPUT_TYPE: constant buffer, texture, sampler, typed UAV.
    // Images must be single two-dimensional textures.
    const TEXTURE_2D: u32 = 4;
    let expected: BTreeSet<_> = [
        (0, required.uniforms, 0),
        (2, required.sampled, TEXTURE_2D),
        (3, required.samplers, 0),
        (4, required.storage, TEXTURE_2D),
    ]
    .into_iter()
    .flat_map(|(kind, slots, dimension)| (0..slots).map(move |i| (kind, i, dimension)))
    .collect();
    let mut actual = BTreeSet::new();
    for binding in table.as_chunks::<32>().0.iter().take(count) {
        let slot = (word(binding, 4)?, word(binding, 20)?, word(binding, 12)?);
        if word(binding, 24)? != 1 || !actual.insert(slot) {
            return Err(wrong());
        }
    }
    (actual == expected).then_some(()).ok_or_else(wrong)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Metadata only. No shader instructions of any kind.
    pub fn fixture(contract: Contract) -> Vec<u8> {
        let bindings: Vec<_> = [
            (0, contract.uniforms, 0),
            (2, contract.sampled, 4),
            (3, contract.samplers, 0),
            (4, contract.storage, 4),
        ]
        .into_iter()
        .flat_map(|(kind, slots, dimension)| (0..slots).map(move |i| (kind, i, dimension)))
        .collect();
        let reflection = 28 + bindings.len() * 32;
        let shader = 48 + reflection;
        let mut data = vec![0u8; shader + 8];
        let total = data.len() as u32;
        let mut put = |offset: usize, value: u32| {
            data[offset..offset + 4].copy_from_slice(&value.to_le_bytes())
        };
        for (offset, value) in [
            (0, DXBC),
            (24, total),
            (28, 2),
            (32, 40),
            (36, shader as u32),
            (40, RDEF),
            (44, reflection as u32),
            (56, bindings.len() as u32),
            (60, 28),
            (64, CS_5_0),
            (shader, SHEX),
        ] {
            put(offset, value);
        }
        for (i, (kind, slot, dimension)) in bindings.into_iter().enumerate() {
            let at = 76 + i * 32;
            put(at + 4, kind);
            put(at + 12, dimension);
            put(at + 20, slot);
            put(at + 24, 1);
        }
        data
    }

    const STAGE: Contract = Contract::new(2, 2, 1, 1);

    #[test]
    fn exact_reflection_is_required() {
        let good = fixture(STAGE);
        validate(&good, STAGE).unwrap();
        for other in [
            Contract::new(1, 2, 1, 1),
            Contract::new(2, 1, 1, 1),
            Contract::new(2, 2, 0, 1),
            Contract::new(2, 2, 1, 2),
        ] {
            assert!(validate(&good, other).is_err());
        }
        // Trailing vendor bytes are fine.
        let mut padded = good.clone();
        padded.extend([0xff; 8]);
        validate(&padded, STAGE).unwrap();
    }

    #[test]
    fn damaged_containers_are_rejected() {
        let good = fixture(STAGE);
        for length in 0..good.len() {
            assert!(validate(&good[..length], STAGE).is_err());
        }
        for (offset, value) in [
            (0, 0),            // magic
            (24, u32::MAX),    // container size
            (28, 0),           // no chunks
            (28, u32::MAX),    // too many chunks
            (32, 4),           // chunk inside the header
            (32, u32::MAX),    // chunk out of range
            (36, 40),          // the same chunk twice, no bytecode
            (44, u32::MAX),    // reflection length
            (56, u32::MAX),    // binding count
            (60, u32::MAX),    // binding table
            (64, 0x4353_0501), // shader model
            (76 + 24, 2),      // array binding
            (76 + 32 + 12, 5), // not a 2D texture
            (76 + 32 + 20, 1), // the same register twice
        ] {
            let mut bad = good.clone();
            bad[offset..offset + 4].copy_from_slice(&u32::to_le_bytes(value));
            assert!(validate(&bad, STAGE).is_err(), "offset {offset}");
        }
    }
}
