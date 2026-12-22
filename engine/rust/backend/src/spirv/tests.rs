// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
use super::*;

pub fn push(code: &mut Vec<u32>, opcode: u32, operands: &[u32]) {
    code.push((operands.len() as u32 + 1) << 16 | opcode);
    code.extend(operands);
}

/// Offset of the nth instruction with this opcode.
pub fn find(code: &[u32], opcode: u32, n: usize) -> usize {
    instructions(code)
        .unwrap()
        .into_iter()
        .filter(|i| i.1 == opcode)
        .nth(n)
        .unwrap()
        .0
}

/// An empty shader with the given interface.
pub fn fixture(contract: Contract, float16: bool) -> Vec<u32> {
    let mut w = vec![MAGIC, 0x0001_0000, 0, 256, 0];
    push(&mut w, 17, &[1]);
    push(&mut w, 15, &[5, 1, 0x6e69_616d, 0]);
    push(&mut w, 22, &[2, 32]);
    if float16 {
        push(&mut w, 22, &[7, 16]);
    }
    push(&mut w, 26, &[3]);
    push(&mut w, 25, &[4, 2, 2, 0, 0, 0, 1, 0]);
    push(&mut w, 25, &[5, 2, 2, 0, 0, 0, 2, 4]);
    push(&mut w, 30, &[6, 2]);
    push(&mut w, 32, &[10, 0, 3]);
    push(&mut w, 32, &[11, 0, 4]);
    push(&mut w, 32, &[12, 0, 5]);
    push(&mut w, 32, &[13, 2, 6]);
    for (id, ((_, slot), kind)) in (20..).zip(contract.bindings()) {
        let (pointer, storage) = match kind {
            Kind::Uniform => (13, 2),
            Kind::Sampler => (10, 0),
            Kind::Sampled => (11, 0),
            _ => (12, 0),
        };
        push(&mut w, 59, &[pointer, id, storage]);
        push(&mut w, 71, &[id, 34, 0]);
        push(&mut w, 71, &[id, 33, slot]);
    }
    w
}

const STAGE: Contract = Contract::new(2, 3, 1, 1);

#[test]
fn interface_checks_accept_extras_and_reject_gaps() {
    let code = fixture(STAGE, false);
    let info = validate(&code, STAGE).unwrap();
    assert_eq!((info.float16, info.exact), (false, true));
    let info = validate(&code, Contract::new(1, 3, 1, 1)).unwrap();
    assert!(!info.exact);
    assert!(validate(&fixture(STAGE, true), STAGE).unwrap().float16);
    for missing in [
        Contract::new(3, 3, 1, 1),
        Contract::new(2, 4, 1, 1),
        Contract::new(2, 3, 2, 1),
        Contract::new(2, 3, 1, 2),
    ] {
        assert!(validate(&code, missing).is_err());
    }
}

#[test]
fn damaged_modules_are_rejected() {
    let good = fixture(STAGE, false);
    for length in 0..find(&good, 71, 13) {
        assert!(validate(&good[..length], STAGE).is_err());
    }
    let entry = find(&good, 15, 0);
    let image = find(&good, 25, 1);
    let slot = find(&good, 71, 1);
    for (at, value) in [
        (0, 0),
        (3, 0),
        (4, 1),
        (entry, 0),
        (entry, u32::MAX),
        (entry + 1, 4),           // a fragment shader
        (entry + 3, 0x6e69_6170), // another entry point
        (image + 7, 1),           // a sampled image where a storage one belongs
        (slot + 3, 16),           // two descriptors on one binding
    ] {
        let mut bad = good.clone();
        bad[at] = value;
        assert!(validate(&bad, STAGE).is_err(), "word {at}");
    }
    assert!(words(&[0; 7]).is_err());
}

#[test]
fn storage_formats_replace_the_formatless_capability() {
    let mut w = vec![MAGIC, 0x0001_0000, 0, 16, 0];
    push(&mut w, 17, &[1]);
    push(&mut w, 17, &[56]);
    push(&mut w, 25, &[4, 2, 1, 0, 0, 0, 1, 0]);
    push(&mut w, 25, &[5, 2, 1, 0, 0, 0, 2, 0]);
    let capability = find(&w, 17, 1) + 1;
    let (sampled, storage) = (find(&w, 25, 0) + 8, find(&w, 25, 1) + 8);
    for (format, expected) in [(RGBA8, 1), (RGBA16F, 1), (R8, 49)] {
        let mut code = w.clone();
        set_storage_format(&mut code, format).unwrap();
        assert_eq!(
            (code[capability], code[sampled], code[storage]),
            (expected, 0, format)
        );
    }
    // The generation stage is patched once more for its HDR copy.
    let mut code = w.clone();
    set_storage_format(&mut code, RGBA8).unwrap();
    set_storage_format(&mut code, RGBA16F).unwrap();
    assert_eq!(code[storage], RGBA16F);
    // R8 needs a capability this module never declared.
    let mut code = w.clone();
    code[capability] = 1;
    assert!(set_storage_format(&mut code, R8).is_err());
    let mut none = w;
    none[storage - 1] = 1;
    assert!(set_storage_format(&mut none, RGBA8).is_err());
}
