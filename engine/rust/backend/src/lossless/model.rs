// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Which DLL resource holds each stage of the model, and its SPIR-V.
use super::{dll::Archive, dxbc, translate::Translator};
use crate::{
    spirv::{self, Contract},
    Error, Result,
};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock, PoisonError},
};

/// Logical stage numbers. They follow the DirectX resource order.
pub const MIPMAPS: u32 = 255;
pub const GENERATE: u32 = 256;
pub const ALPHA: [u32; 4] = [267, 268, 269, 270];
pub const BETA: [u32; 5] = [275, 276, 277, 278, 279];
pub const GAMMA: [u32; 5] = [257, 259, 260, 261, 262];
pub const DELTA: [u32; 10] = [257, 263, 264, 265, 266, 258, 271, 272, 273, 274];

/// Stages with separate copies for each quality mode.
const SHARED: usize = 2;
type Stage = (u32, Contract);
const fn stage(id: u32, sampled: u32, storage: u32, uniforms: u32, samplers: u32) -> Stage {
    (id, Contract::new(sampled, storage, uniforms, samplers))
}
const QUALITY: [Stage; 25] = [
    stage(MIPMAPS, 1, 7, 1, 1),
    stage(GENERATE, 5, 1, 1, 2),
    stage(267, 1, 2, 0, 1),
    stage(268, 2, 2, 0, 1),
    stage(269, 2, 4, 0, 1),
    stage(270, 4, 4, 0, 1),
    stage(275, 12, 2, 0, 1),
    stage(276, 2, 2, 0, 1),
    stage(277, 2, 2, 0, 1),
    stage(278, 2, 2, 0, 1),
    stage(279, 2, 6, 1, 1),
    stage(257, 9, 3, 1, 2),
    stage(259, 3, 4, 0, 1),
    stage(260, 4, 4, 0, 1),
    stage(261, 4, 4, 0, 1),
    stage(262, 6, 1, 1, 2),
    stage(263, 3, 4, 0, 1),
    stage(264, 4, 4, 0, 1),
    stage(265, 4, 4, 0, 1),
    stage(266, 6, 1, 1, 2),
    stage(258, 10, 2, 1, 2),
    stage(271, 2, 2, 0, 1),
    stage(272, 2, 2, 0, 1),
    stage(273, 2, 2, 0, 1),
    stage(274, 3, 1, 1, 2),
];
const PERFORMANCE: [Stage; 23] = [
    stage(267, 1, 1, 0, 1),
    stage(268, 1, 1, 0, 1),
    stage(269, 1, 2, 0, 1),
    stage(270, 2, 2, 0, 1),
    stage(275, 6, 2, 0, 1),
    stage(276, 2, 2, 0, 1),
    stage(277, 2, 2, 0, 1),
    stage(278, 2, 2, 0, 1),
    stage(279, 2, 6, 1, 1),
    stage(257, 5, 3, 1, 2),
    stage(259, 3, 2, 0, 1),
    stage(260, 2, 2, 0, 1),
    stage(261, 2, 2, 0, 1),
    stage(262, 4, 1, 1, 2),
    stage(263, 3, 2, 0, 1),
    stage(264, 2, 2, 0, 1),
    stage(265, 2, 2, 0, 1),
    stage(266, 4, 1, 1, 2),
    stage(258, 6, 1, 1, 2),
    stage(271, 1, 1, 0, 1),
    stage(272, 1, 1, 0, 1),
    stage(273, 1, 1, 0, 1),
    stage(274, 2, 1, 1, 2),
];

fn stages(performance: bool) -> &'static [Stage] {
    if performance {
        &PERFORMANCE
    } else {
        &QUALITY
    }
}

/// The first two stages exist once and serve both quality modes.
fn owner(id: u32, performance: bool) -> bool {
    performance && !QUALITY[..SHARED].iter().any(|s| s.0 == id)
}

pub fn contract(id: u32, performance: bool) -> Contract {
    stages(owner(id, performance))
        .iter()
        .find(|s| s.0 == id)
        .expect("a stage of the model")
        .1
}

/// The image format each stage's outputs use.
fn storage_format(id: u32) -> u32 {
    match id {
        MIPMAPS | 279 => spirv::R8,
        262 | 266 | 274 => spirv::RGBA16F,
        _ => spirv::RGBA8,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Lane {
    /// SPIR-V in the DLL itself, in one precision.
    Native {
        fp16: bool,
    },
    DirectX,
}

fn resource(id: u32, performance: bool, lane: Lane) -> u32 {
    let mode = if performance { 23 } else { 0 };
    let lane = match lane {
        Lane::DirectX => 0,
        Lane::Native { fp16: true } => 49,
        Lane::Native { fp16: false } => 98,
    };
    id + mode + lane
}

/// One coherent table. An update can move all resources by the same offset,
/// but stages from different tables are never mixed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Table {
    lane: Lane,
    offset: i64,
}

impl Table {
    fn get<'a>(&self, archive: &'a Archive, id: u32, performance: bool) -> Result<&'a [u8]> {
        let id = i64::from(resource(id, performance, self.lane)) + self.offset;
        archive.get(u32::try_from(id).map_err(|_| Error::new("relocated ID out of range"))?)
    }

    /// Both quality modes are checked together, whichever one runs. Returns
    /// whether any stage declares FP16.
    fn validate(&self, archive: &Archive) -> Result<bool> {
        let mut float16 = false;
        for performance in [false, true] {
            for &(id, contract) in stages(performance) {
                let named = |error: Error| {
                    let id = i64::from(resource(id, performance, self.lane)) + self.offset;
                    Error::new(format!("LSFG resource {id}: {error}"))
                };
                let data = self.get(archive, id, performance)?;
                if self.lane == Lane::DirectX {
                    dxbc::validate(data, contract).map_err(named)?;
                    continue;
                }
                let info = spirv::words(data)
                    .and_then(|code| spirv::validate(&code, contract))
                    .map_err(named)?;
                if self.offset != 0 && !info.exact {
                    return Err(named(Error::new("extra bindings in a relocated table")));
                }
                float16 |= info.float16;
            }
        }
        Ok(float16)
    }
}

/// Look for exactly one complete table at another position.
fn discover(archive: &Archive, anchor: u32, accept: impl Fn(i64) -> Result<()>) -> Result<i64> {
    if archive.ids().len() > 4096 {
        return Err(Error::new("too many resources to look for a moved table"));
    }
    let mut found = archive
        .ids()
        .map(|id| i64::from(id) - i64::from(anchor))
        .filter(|&offset| offset != 0 && accept(offset).is_ok());
    match (found.next(), found.next()) {
        (Some(offset), None) => Ok(offset),
        (None, _) => Err(Error::new("no supported relocated table")),
        _ => Err(Error::new("ambiguous relocated tables")),
    }
}

fn locate(archive: &Archive, lane: Lane) -> Result<Table> {
    let table = |offset| Table { lane, offset };
    let error = match table(0).validate(archive) {
        Ok(float16) if lane == (Lane::Native { fp16: !float16 }) => {
            Error::new("LSFG stages have the other precision")
        }
        Ok(_) => return Ok(table(0)),
        Err(error) => error,
    };
    let moved = if lane == Lane::DirectX {
        discover(archive, MIPMAPS, |offset| {
            table(offset).validate(archive).map(drop)
        })
    } else {
        // Both precisions must keep their relative positions.
        let anchor = resource(MIPMAPS, false, Lane::Native { fp16: true });
        discover(archive, anchor, |offset| {
            for fp16 in [true, false] {
                let lane = Lane::Native { fp16 };
                if (Table { lane, offset }).validate(archive)? != fp16 {
                    return Err(Error::new("unproven precision order"));
                }
            }
            Ok(())
        })
    };
    moved
        .map(table)
        .map_err(|moved| Error::new(format!("{error}; {moved}")))
}

/// Setup results that live as long as the parsed DLL. Failed translations
/// are not kept.
#[derive(Default)]
pub(crate) struct Cache {
    tables: [OnceLock<Result<Table>>; 2],
    translated: Mutex<HashMap<u32, Arc<[u32]>>>,
}

pub struct Model {
    archive: Arc<Archive>,
    dll: PathBuf,
    table: Table,
    translator: OnceLock<Translator>,
}

impl Model {
    /// The DLL's Vulkan stages come first, in FP16 if requested and present.
    /// The DirectX stages need a translator and serve older DLLs.
    pub fn open(dll: &Path, fp16: bool) -> Result<Self> {
        Self::select(super::dll::load(dll)?, dll, fp16)
    }

    fn select(archive: Arc<Archive>, dll: &Path, fp16: bool) -> Result<Self> {
        let full = || {
            locate(&archive, Lane::Native { fp16: false }).or_else(|native| {
                locate(&archive, Lane::DirectX)
                    .map_err(|directx| Error::new(format!("{native}; DirectX: {directx}")))
            })
        };
        let find = || {
            if fp16 {
                locate(&archive, Lane::Native { fp16 }).or_else(|_| full())
            } else {
                full()
            }
        };
        let table = archive.cache.tables[usize::from(fp16)]
            .get_or_init(find)
            .clone()?;
        Ok(Self {
            archive,
            dll: dll.to_owned(),
            table,
            translator: OnceLock::new(),
        })
    }

    pub fn native_fp16(&self) -> bool {
        self.table.lane == Lane::Native { fp16: true }
    }

    /// Whether the DLL has its own Vulkan stages, as on the `lsfg-vk` branch.
    pub fn vulkan(&self) -> bool {
        self.table.lane != Lane::DirectX
    }

    /// The SPIR-V of one stage, translated at most once per DLL.
    pub fn code(&self, id: u32, performance: bool) -> Result<Arc<[u32]>> {
        let performance = owner(id, performance);
        let data = self.table.get(&self.archive, id, performance)?;
        if self.table.lane != Lane::DirectX {
            return Ok(spirv::words(data)?.into());
        }
        let key = resource(id, performance, Lane::DirectX);
        let mut cache = self
            .archive
            .cache
            .translated
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(code) = cache.get(&key) {
            return Ok(code.clone());
        }
        if self.translator.get().is_none() {
            let _ = self.translator.set(Translator::load(&self.dll)?);
        }
        let translator = self.translator.get().expect("just loaded");
        let code: Arc<[u32]> = translator
            .run(
                data,
                contract(id, performance),
                storage_format(id),
                &format!("LSFG DirectX resource {key}"),
            )?
            .into();
        cache.insert(key, code.clone());
        Ok(code)
    }

    pub fn describe(&self) -> String {
        format!(
            "dll_sha256={}; resource_layout_sha256={}; resource_count={}; precision={}; shaders={}; table_offset={}",
            self.archive.file_hash,
            self.archive.layout_hash,
            self.archive.ids().len(),
            if self.native_fp16() { "fp16" } else { "fp32" },
            if self.table.lane == Lane::DirectX { "directx" } else { "spirv" },
            self.table.offset,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type Resources = Vec<(u32, Vec<u8>)>;

    fn table(lane: Lane, offset: i64) -> Resources {
        [false, true]
            .into_iter()
            .flat_map(|performance| stages(performance).iter().map(move |s| (performance, s)))
            .map(|(performance, &(id, contract))| {
                let id = i64::from(resource(id, performance, lane)) + offset;
                let data = match lane {
                    Lane::DirectX => dxbc::tests::fixture(contract),
                    Lane::Native { fp16 } => spirv::tests::fixture(contract, fp16)
                        .into_iter()
                        .flat_map(u32::to_le_bytes)
                        .collect(),
                };
                (id as u32, data)
            })
            .collect()
    }

    fn native(offset: i64) -> Resources {
        [true, false]
            .into_iter()
            .flat_map(|fp16| table(Lane::Native { fp16 }, offset))
            .collect()
    }

    fn select(resources: Resources, fp16: bool) -> Result<Table> {
        let archive = Arc::new(Archive::synthetic(resources));
        Model::select(archive, Path::new("/none"), fp16).map(|m| m.table)
    }

    #[test]
    fn stages_never_share_a_resource() {
        for lane in [
            Lane::DirectX,
            Lane::Native { fp16: false },
            Lane::Native { fp16: true },
        ] {
            let ids: std::collections::BTreeSet<_> = table(lane, 0).iter().map(|r| r.0).collect();
            assert_eq!(ids.len(), 48);
        }
        assert_eq!(contract(MIPMAPS, true), contract(MIPMAPS, false));
        assert_ne!(contract(267, true), contract(267, false));
    }

    #[test]
    fn a_whole_table_may_move_but_must_be_unique() {
        for offset in [0, 1000] {
            for fp16 in [false, true] {
                let lane = Lane::Native { fp16 };
                assert_eq!(select(native(offset), fp16), Ok(Table { lane, offset }));
            }
        }
        for offset in [-200, 0, 1000] {
            let lane = Lane::DirectX;
            assert_eq!(
                select(table(lane, offset), false),
                Ok(Table { lane, offset })
            );
        }
        for lane in [Lane::DirectX, Lane::Native { fp16: false }] {
            let two = if lane == Lane::DirectX {
                [table(lane, 1000), table(lane, 2000)].concat()
            } else {
                [native(1000), native(2000)].concat()
            };
            assert!(select(two, false).is_err());
        }
    }

    #[test]
    fn missing_or_wrong_stages_reject_the_table() {
        let directx = table(Lane::DirectX, 0);
        for id in [255, 267, 279, 290, 302] {
            let mut partial = directx.clone();
            partial.retain(|r| r.0 != id);
            assert_eq!(partial.len(), 47);
            assert!(select(partial, false).is_err());
        }
        let mut wrong = directx.clone();
        let performance = wrong.iter().find(|r| r.0 == 290).unwrap().1.clone();
        wrong.iter_mut().find(|r| r.0 == 267).unwrap().1 = performance;
        assert!(select(wrong, false).is_err());
        // Without FP16 stages an FP16 request runs in FP32, on Vulkan stages
        // before DirectX ones.
        let lane = Lane::DirectX;
        assert_eq!(select(directx.clone(), true), Ok(Table { lane, offset: 0 }));
        let lane = Lane::Native { fp16: false };
        let both = [table(lane, 0), directx].concat();
        for fp16 in [false, true] {
            assert_eq!(select(both.clone(), fp16), Ok(Table { lane, offset: 0 }));
        }
        // Stages of the other precision in the usual place do not count.
        let mixed = [true, false]
            .into_iter()
            .flat_map(|fp16| table(Lane::Native { fp16 }, if fp16 { 49 } else { -49 }))
            .collect();
        assert!(select(mixed, false).is_err());
        // A moved table must prove which precision comes first.
        let swapped = [true, false]
            .into_iter()
            .flat_map(|fp16| table(Lane::Native { fp16 }, if fp16 { 1049 } else { 951 }))
            .collect();
        assert!(select(swapped, false).is_err());
    }
}
