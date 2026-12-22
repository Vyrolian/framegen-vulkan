// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
use super::*;

const PE: usize = 0x80;
const OPTIONAL: usize = PE + 24;
const REGION: usize = 0x200;
const ADDRESS: u32 = 0x1000;

fn put(data: &mut [u8], offset: usize, value: u32) {
    data[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

fn half(data: &mut [u8], offset: usize, value: u16) {
    data[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
}

/// One DLL with `ids` that all name the same payload in two languages. The
/// neutral language comes second.
fn library(wide: bool, ids: &[u32], payload: &[u8]) -> Vec<u8> {
    let language = 0x50 + ids.len() * 8;
    let entry = language + 0x20;
    let start = entry + 0x20;
    let size = (start + payload.len()) as u32;
    let mut d = vec![0; REGION + size as usize];
    let optional: u16 = if wide { 0xf0 } else { 0xe0 };
    let section = OPTIONAL + usize::from(optional);
    let (count, directory) = if wide { (108, 128) } else { (92, 112) };
    half(&mut d, 0, 0x5a4d);
    put(&mut d, 60, PE as u32);
    put(&mut d, PE, 0x4550);
    half(&mut d, PE + 6, 1);
    half(&mut d, PE + 20, optional);
    half(&mut d, OPTIONAL, if wide { 0x20b } else { 0x10b });
    put(&mut d, OPTIONAL + count, 16);
    put(&mut d, OPTIONAL + directory, ADDRESS);
    put(&mut d, OPTIONAL + directory + 4, size);
    for (field, value) in [(8, size), (12, ADDRESS), (16, size), (20, REGION as u32)] {
        put(&mut d, section + field, value);
    }
    let r = &mut d[REGION..];
    // Root: a named kind, an icon directory, then RT_RCDATA.
    half(r, 12, 1);
    half(r, 14, 2);
    for (i, (id, target)) in [(FLAG, 0), (3, FLAG), (RCDATA, FLAG | 0x40)]
        .into_iter()
        .enumerate()
    {
        put(r, 16 + i * 8, id);
        put(r, 20 + i * 8, target);
    }
    half(r, 0x40 + 14, ids.len() as u16);
    for (i, &id) in ids.iter().enumerate() {
        put(r, 0x50 + i * 8, id);
        put(r, 0x54 + i * 8, FLAG | language as u32);
    }
    half(r, language + 14, 2);
    for (i, (id, target)) in [(1033, entry), (0, entry + 16)].into_iter().enumerate() {
        put(r, language + 16 + i * 8, id);
        put(r, language + 20 + i * 8, target as u32);
    }
    // The other language's entry is not inside the section.
    put(r, entry, 1);
    put(r, entry + 16, ADDRESS + start as u32);
    put(r, entry + 20, payload.len() as u32);
    r[start..].copy_from_slice(payload);
    d
}

#[test]
fn both_formats_yield_the_neutral_language_payload() {
    for wide in [false, true] {
        let archive = parse(&library(wide, &[141, FLAG | 5], b"payload")).unwrap();
        assert_eq!(archive.ids().collect::<Vec<_>>(), [141]);
        assert_eq!(archive.get(141).unwrap(), b"payload");
        assert!(archive.get(5).is_err());
        assert_eq!(
            (archive.file_hash.len(), archive.layout_hash.len()),
            (64, 64)
        );
    }
}

#[test]
fn shared_payloads_stay_within_one_pass_over_the_section() {
    let few: Vec<u32> = (1..=2).collect();
    let many: Vec<u32> = (1..=64).collect();
    assert!(parse(&library(true, &few, &[1; 16])).is_ok());
    assert!(parse(&library(true, &many, &[1; 4096])).is_err());
    assert!(parse(&library(true, &[7, 7], b"twice")).is_err());
    assert!(parse(&library(true, &[], b"")).is_err());
}

#[test]
fn damaged_files_never_read_outside_their_range() {
    let good = library(true, &[141], b"payload");
    for length in 0..good.len() {
        assert!(parse(&good[..length]).is_err(), "{length} bytes");
    }
    // Any single corrupted word may fail or change the result, but it must
    // not panic. Payload bytes are the only ones without meaning.
    for offset in (0..good.len() - 4).step_by(2) {
        for value in [0, 1, 0x7fff_ffff, 0x8000_0000, u32::MAX] {
            let mut bad = good.clone();
            put(&mut bad, offset, value);
            let _ = parse(&bad);
        }
    }
}

#[test]
fn a_replaced_file_is_read_again() {
    let path = std::env::temp_dir().join(format!("fgvk-dll-{}", std::process::id()));
    fs::write(&path, library(true, &[1], b"first")).unwrap();
    let first = load(&path).unwrap();
    assert!(Arc::ptr_eq(&first, &load(&path).unwrap()));
    fs::write(&path, library(true, &[2], b"another")).unwrap();
    let second = load(&path).unwrap();
    assert_eq!(second.get(2).unwrap(), b"another");
    assert_eq!(first.get(1).unwrap(), b"first");
    fs::remove_file(&path).unwrap();
    assert!(load(&path).is_err());
    assert!(load(&std::env::temp_dir()).is_err());
}
