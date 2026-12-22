// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Split a stage with four independent outputs into two smaller pipelines.
//! RADV allocates registers for each half far better than for the whole.
use super::{instructions, validate, Contract, HEADER, SAMPLED, STORAGE};
use std::collections::HashMap;

/// Far less than SPIR-V: no calls, control flow, pointer arithmetic, stores,
/// atomics, barriers, extension instructions or storage image reads.
fn supported(opcode: u32) -> bool {
    matches!(
        opcode,
        3 | 5 // Source, Name
            | 14..=17 // Module declarations
            | 19 | 21..=27 | 32 | 33 // Types
            | 43 | 44 // Constants
            | 54 | 56 | 59 | 61 | 71 // Function, Variable, Load, Decorate
            | 79..=81 // Shuffle, construct, extract
            | 86 | 88 | 99 | 103 // SampledImage, Sample, Write, QuerySizeLod
            | 112 | 115 // ConvertUToF, FConvert
            | 129 | 131 | 133 | 136 | 145 // Pure arithmetic
            | 248 | 253 // Label, Return
    )
}

/// None keeps the whole stage as one pipeline.
pub fn split(code: &[u32]) -> Option<[Vec<u32>; 2]> {
    const CONTRACT: Contract = Contract::new(4, 4, 0, 1);
    if !validate(code, CONTRACT).ok()?.exact {
        return None;
    }
    let all = instructions(code).ok()?;
    let mut bindings = HashMap::new();
    let mut images = HashMap::new();
    let mut variables = HashMap::new();
    let mut loaded = HashMap::new();
    // Loaded storage image handles and the output each one names.
    let mut outputs = HashMap::new();
    let mut writes = [0u32; 4];
    // Function, FunctionEnd, Label, Return, EntryPoint, ExecutionMode.
    let mut once = [0u32; 6];
    for &(_, opcode, w) in &all {
        if !supported(opcode) {
            return None;
        }
        match opcode {
            // Logical addressing and the GLSL450 memory model only.
            14 if w[1..] != [0, 1] => return None,
            15 => once[4] += 1,
            // One fixed 8×8×1 workgroup size, no other modes.
            16 => {
                if w.len() != 6 || w[2..] != [17, 8, 8, 1] {
                    return None;
                }
                once[5] += 1;
            }
            // Ordinary 2D sampled and storage images.
            25 => {
                if w.len() != 9
                    || w[3] != 1
                    || !matches!(w[4], 0 | 2)
                    || w[5..7] != [0, 0]
                    || !matches!(w[7], 1 | 2)
                {
                    return None;
                }
                images.insert(w[1], w[7]);
            }
            // No writable memory other than the storage images.
            32 if w.len() != 4 || w[2] > 1 => return None,
            54 => once[0] += 1,
            56 => once[1] += 1,
            59 => {
                if w.len() != 4 || w[3] > 1 {
                    return None;
                }
                variables.insert(w[2], w[1]);
            }
            // RelaxedPrecision, BuiltIn, Binding, DescriptorSet and
            // NoContraction carry no memory or invocation semantics. The
            // geometry built-ins are the same in both dispatches.
            71 => match (*w.get(2)?, w.len()) {
                (0 | 34 | 42, _) => {}
                (11, 4) if (24..=28).contains(&w[3]) => {}
                (33, 4) => drop(bindings.insert(w[1], w[3])),
                _ => return None,
            },
            61 => {
                if w.len() != 4 || !variables.contains_key(&w[3]) {
                    return None;
                }
                loaded.insert(w[2], w[1]);
                if images.get(&w[1]) == Some(&2) {
                    let slot = bindings.get(&w[3])?.checked_sub(STORAGE)?;
                    outputs.insert(w[2], (slot < 4).then_some(slot as usize)?);
                }
            }
            // Sampling and size queries must never touch an output.
            86 | 103 => {
                if w.len() != 5 || images.get(loaded.get(&w[3])?) != Some(&1) {
                    return None;
                }
            }
            // Explicit image operands of None equal leaving them out.
            99 => {
                if w.len() != 4 && (w.len() != 5 || w[4] != 0) {
                    return None;
                }
                writes[*outputs.get(&w[1])?] += 1;
            }
            248 => once[2] += 1,
            253 => once[3] += 1,
            _ => {}
        }
    }
    if once != [1; 6] || writes != [1; 4] {
        return None;
    }
    debug_assert_eq!(SAMPLED + 16, STORAGE);
    Some([0, 1].map(|half| {
        let mut result = code[..HEADER].to_vec();
        for &(_, opcode, w) in &all {
            // Loading a storage handle already counts as a static use of its
            // descriptor, so the other half loses its loads and names too.
            let handle = match opcode {
                99 | 5 | 71 => w.get(1),
                61 => w.get(2),
                _ => None,
            };
            let output = handle.and_then(|id| outputs.get(id));
            if output.is_none_or(|slot| slot / 2 == half) {
                result.extend(w);
            }
        }
        result
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spirv::tests::{find, push};

    /// The real descriptor interface, with no model constants or weights.
    /// Every output stores a zero vector.
    fn fixture() -> Vec<u32> {
        let mut w = vec![0x0723_0203, 0x0001_0000, 0, 128, 0];
        push(&mut w, 17, &[1]);
        push(&mut w, 14, &[0, 1]);
        push(&mut w, 15, &[5, 100, 0x6e69_616d, 0, 81]);
        push(&mut w, 16, &[100, 17, 8, 8, 1]);
        push(&mut w, 5, &[110, 0x6f]);
        for i in 0..4 {
            push(&mut w, 71, &[40 + i, 33, 32 + i]);
            push(&mut w, 71, &[40 + i, 34, 0]);
            push(&mut w, 71, &[70 + i, 33, 48 + i]);
            push(&mut w, 71, &[70 + i, 34, 0]);
        }
        push(&mut w, 71, &[80, 33, 16]);
        push(&mut w, 71, &[80, 34, 0]);
        push(&mut w, 71, &[81, 11, 28]);
        push(&mut w, 19, &[1]);
        push(&mut w, 33, &[2, 1]);
        push(&mut w, 22, &[3, 32]);
        push(&mut w, 21, &[4, 32, 0]);
        push(&mut w, 23, &[5, 4, 2]);
        push(&mut w, 23, &[6, 3, 4]);
        push(&mut w, 25, &[7, 3, 1, 0, 0, 0, 1, 0]);
        push(&mut w, 25, &[8, 3, 1, 0, 0, 0, 2, 4]);
        push(&mut w, 26, &[9]);
        push(&mut w, 32, &[11, 0, 7]);
        push(&mut w, 32, &[12, 0, 8]);
        push(&mut w, 32, &[13, 0, 9]);
        push(&mut w, 23, &[14, 4, 3]);
        push(&mut w, 32, &[15, 1, 14]);
        push(&mut w, 43, &[4, 16, 0]);
        push(&mut w, 44, &[5, 17, 16, 16]);
        push(&mut w, 43, &[3, 18, 0]);
        push(&mut w, 44, &[6, 19, 18, 18, 18, 18]);
        for i in 0..4 {
            push(&mut w, 59, &[11, 40 + i, 0]);
            push(&mut w, 59, &[12, 70 + i, 0]);
        }
        push(&mut w, 59, &[13, 80, 0]);
        push(&mut w, 59, &[15, 81, 1]);
        push(&mut w, 54, &[1, 100, 0, 2]);
        push(&mut w, 248, &[101]);
        push(&mut w, 129, &[6, 120, 19, 19]);
        for i in 0..4 {
            push(&mut w, 61, &[8, 110 + i, 70 + i]);
            push(&mut w, 99, &[110 + i, 17, 120, 0]);
        }
        push(&mut w, 253, &[]);
        push(&mut w, 56, &[]);
        w
    }

    #[test]
    fn halves_keep_everything_but_the_other_outputs() {
        let code = fixture();
        let halves = split(&code).unwrap();
        for (half, actual) in halves.iter().enumerate() {
            let mut expected = code[..HEADER].to_vec();
            for (_, opcode, w) in instructions(&code).unwrap() {
                let other = |id: u32| (id - 110) as usize / 2 != half;
                if !match opcode {
                    99 | 5 => other(w[1]),
                    61 => other(w[2]),
                    _ => false,
                } {
                    expected.extend(w);
                }
            }
            assert_eq!(*actual, expected);
        }
        let mut unknown_depth = code;
        for n in 0..2 {
            let at = find(&unknown_depth, 25, n);
            unknown_depth[at + 4] = 2;
        }
        assert!(split(&unknown_depth).is_some());
    }

    #[test]
    fn anything_unproven_stays_whole() {
        let edited = |edit: &dyn Fn(&mut Vec<u32>)| {
            let mut code = fixture();
            edit(&mut code);
            assert!(split(&code).is_none());
        };
        for opcode in [12, 57, 62, 65, 83, 98, 224, 227, 245, 249, 333, 65535] {
            edited(&|w| {
                let at = find(w, 253, 0);
                w.insert(at, 1 << 16 | opcode);
            });
        }
        for opcode in [86, 103] {
            // Sampling or querying an output.
            edited(&|w| {
                let mut read = Vec::new();
                push(&mut read, opcode, &[7, 121, 110, 16]);
                let at = find(w, 253, 0);
                w.splice(at..at, read);
            });
        }
        // (instruction, occurrence, operand, value)
        for (opcode, n, operand, value) in [
            (99, 1, 1, 110),   // one output written twice, one never
            (99, 0, 1, 127),   // unknown output handle
            (99, 0, 4, 2048),  // volatile write
            (59, 0, 3, 4),     // workgroup memory
            (32, 0, 2, 12),    // storage buffer pointer
            (14, 0, 2, 3),     // Vulkan memory model
            (16, 0, 3, 16),    // workgroup size
            (25, 1, 5, 1),     // arrayed image
            (71, 18, 3, 4100), // subgroup built-in
        ] {
            edited(&|w| {
                let at = find(w, opcode, n);
                w[at + operand] = value;
            });
        }
        edited(&|w| {
            let at = find(w, 99, 0);
            w.drain(at..at + 5);
        });
    }
}
