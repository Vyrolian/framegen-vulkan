// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Bounded reader for the numeric RT_RCDATA resources of a user's own DLL.
//! Nothing is written to disk and no other section of the file is kept.
use super::{hash::sha256, model};
use crate::{Error, Result};
use std::{
    collections::{hash_map::Entry, BTreeMap, HashMap},
    fs::{self, File},
    io::Read,
    ops::Range,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
};

const LARGEST_FILE: u64 = 1 << 30;
const RCDATA: u32 = 10;
/// Marks a named entry in the first word, a subdirectory in the second.
const FLAG: u32 = 1 << 31;

#[derive(Default)]
pub struct Archive {
    region: Vec<u8>,
    resources: BTreeMap<u32, Range<usize>>,
    pub file_hash: String,
    pub layout_hash: String,
    pub(crate) cache: model::Cache,
}

impl Archive {
    pub fn get(&self, id: u32) -> Result<&[u8]> {
        let range = self
            .resources
            .get(&id)
            .ok_or_else(|| Error::new(format!("model DLL does not contain resource {id}")))?;
        Ok(&self.region[range.clone()])
    }

    pub fn ids(&self) -> impl ExactSizeIterator<Item = u32> + '_ {
        self.resources.keys().copied()
    }

    fn layout(&self) -> String {
        let mut manifest = Vec::new();
        for (id, range) in &self.resources {
            manifest.extend(id.to_le_bytes());
            manifest.extend((range.len() as u64).to_le_bytes());
            manifest.extend(sha256(&self.region[range.clone()]).into_bytes());
        }
        sha256(&manifest)
    }

    #[cfg(test)]
    pub(crate) fn synthetic(resources: impl IntoIterator<Item = (u32, Vec<u8>)>) -> Self {
        let mut archive = Self::default();
        for (id, bytes) in resources {
            let start = archive.region.len();
            archive.region.extend(bytes);
            archive.resources.insert(id, start..archive.region.len());
        }
        archive
    }
}

fn outside(what: &str) -> Error {
    Error::new(format!("{what} points outside its containing range"))
}

/// Every offset below comes from the file. All reads go through these checks.
#[derive(Clone, Copy)]
struct Bytes<'a>(&'a [u8]);

impl<'a> Bytes<'a> {
    fn slice(self, offset: usize, length: usize, what: &str) -> Result<&'a [u8]> {
        let end = offset.checked_add(length).ok_or_else(|| outside(what))?;
        self.0.get(offset..end).ok_or_else(|| outside(what))
    }

    fn u16(self, offset: usize, what: &str) -> Result<u16> {
        let b = self.slice(offset, 2, what)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }

    fn u32(self, offset: usize, what: &str) -> Result<u32> {
        let b = self.slice(offset, 4, what)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    /// The ID and target words of one resource directory.
    fn entries(self, offset: usize, what: &str) -> Result<Vec<(u32, u32)>> {
        let named = self.u16(offset.saturating_add(12), what)?;
        let numbered = self.u16(offset.saturating_add(14), what)?;
        let count = usize::from(named) + usize::from(numbered);
        let table = Bytes(self.slice(offset.saturating_add(16), count * 8, what)?);
        (0..count)
            .map(|i| Ok((table.u32(i * 8, what)?, table.u32(i * 8 + 4, what)?)))
            .collect()
    }
}

/// The resource section's bytes and the virtual address they start at.
fn locate(file: Bytes<'_>) -> Result<(&[u8], u32)> {
    if file.u16(0, "DOS header")? != 0x5a4d {
        return Err(Error::new("the DLL has no DOS header"));
    }
    let pe = i32::from_le_bytes(file.u32(60, "DOS PE offset")?.to_le_bytes());
    let pe = usize::try_from(pe).map_err(|_| Error::new("DOS PE offset is negative"))?;
    if file.u32(pe, "PE header")? != 0x4550 {
        return Err(Error::new("the DLL has no PE signature"));
    }
    // A checked PE header leaves room for these small additions.
    let sections = usize::from(file.u16(pe + 6, "PE section count")?);
    let length = usize::from(file.u16(pe + 20, "PE optional header size")?);
    let optional = Bytes(file.slice(pe + 24, length, "PE optional header")?);
    let (count, directory) = match optional.u16(0, "PE optional header")? {
        0x10b => (92, 112),
        0x20b => (108, 128),
        _ => return Err(Error::new("PE optional header is neither PE32 nor PE32+")),
    };
    if optional.u32(count, "PE data-directory count")? < 3 {
        return Err(Error::new("the DLL declares no resource directory"));
    }
    let address = optional.u32(directory, "PE resource directory")?;
    let size = optional.u32(directory + 4, "PE resource directory")?;
    if address == 0 || size == 0 {
        return Err(Error::new("PE resource directory is empty"));
    }
    let table = Bytes(file.slice(pe + 24 + length, sections * 40, "PE section table")?);
    for section in (0..sections).map(|i| i * 40) {
        let field = |offset| table.u32(section + offset, "PE section");
        let (virtual_size, start) = (field(8)?, field(12)?);
        let (raw_size, raw) = (field(16)?, field(20)?);
        let Some(relative) = address.checked_sub(start) else {
            continue;
        };
        if relative >= virtual_size.max(raw_size) {
            continue;
        }
        if raw_size.checked_sub(relative).is_none_or(|n| size > n) {
            return Err(Error::new("resource directory exceeds its raw PE section"));
        }
        let offset = (raw as usize).saturating_add(relative as usize);
        let region = file.slice(offset, size as usize, "PE resource directory")?;
        return Ok((region, address));
    }
    Err(Error::new("the DLL has no resource section"))
}

fn parse(file: &[u8]) -> Result<Archive> {
    let (region, address) = locate(Bytes(file))?;
    let data = Bytes(region);
    let directory = |target: u32, what: &str| {
        (target & FLAG != 0)
            .then_some((target & !FLAG) as usize)
            .ok_or_else(|| Error::new(format!("{what} is not a directory")))
    };
    let mut kinds = data
        .entries(0, "resource root directory")?
        .into_iter()
        .filter(|&(id, _)| id == RCDATA);
    let (Some((_, root)), None) = (kinds.next(), kinds.next()) else {
        return Err(Error::new("the DLL needs exactly one RT_RCDATA directory"));
    };
    let mut resources = BTreeMap::new();
    // IDs may share payload bytes. Hashing them must stay within one pass
    // over the section, however many entries a small file lists.
    let mut budget = region.len();
    for (id, target) in data.entries(directory(root, "RT_RCDATA")?, "RT_RCDATA directory")? {
        if id & FLAG != 0 {
            continue;
        }
        let what = "resource language directory";
        let languages = data.entries(directory(target, "RT_RCDATA resource")?, what)?;
        let leaves = || languages.iter().filter(|(_, target)| target & FLAG == 0);
        let (_, leaf) = leaves()
            .find(|&&(language, _)| language == 0)
            .or_else(|| leaves().next())
            .ok_or_else(|| Error::new("resource language directory has no data entry"))?;
        let what = "resource data entry";
        let entry = Bytes(data.slice(*leaf as usize, 16, what)?);
        let start = entry
            .u32(0, what)?
            .checked_sub(address)
            .ok_or_else(|| outside(what))? as usize;
        let length = entry.u32(4, what)? as usize;
        data.slice(start, length, what)?;
        budget = budget
            .checked_sub(length)
            .ok_or_else(|| Error::new("resource payloads exceed the resource section"))?;
        if resources.insert(id, start..start + length).is_some() {
            return Err(Error::new("the DLL repeats a numeric resource ID"));
        }
    }
    if resources.is_empty() {
        return Err(Error::new("the DLL has no numeric resources"));
    }
    let mut archive = Archive {
        region: region.to_vec(),
        resources,
        ..Archive::default()
    };
    archive.file_hash = sha256(file);
    archive.layout_hash = archive.layout();
    Ok(archive)
}

/// A changed file is read again. The path alone never proves its content.
#[derive(Clone, PartialEq, Eq)]
struct Identity([i64; 7]);

fn identity(metadata: &fs::Metadata) -> Result<Identity> {
    if !metadata.is_file() || !(1..=LARGEST_FILE).contains(&metadata.len()) {
        return Err(Error::new("the DLL is not a regular file of a usable size"));
    }
    Ok(Identity([
        metadata.dev() as i64,
        metadata.ino() as i64,
        metadata.len() as i64,
        metadata.mtime(),
        metadata.mtime_nsec(),
        metadata.ctime(),
        metadata.ctime_nsec(),
    ]))
}

fn unreadable(error: std::io::Error) -> Error {
    Error::new(format!("cannot read the DLL: {error}"))
}

fn read(path: &Path) -> Result<(Identity, Vec<u8>)> {
    let mut file = File::open(path).map_err(unreadable)?;
    let before = identity(&file.metadata().map_err(unreadable)?)?;
    let mut data = Vec::new();
    file.by_ref()
        .take(LARGEST_FILE + 1)
        .read_to_end(&mut data)
        .map_err(unreadable)?;
    let after = identity(&file.metadata().map_err(unreadable)?)?;
    if before != after || data.len() as i64 != before.0[2] {
        return Err(Error::new("the DLL changed while it was being read"));
    }
    Ok((before, data))
}

type Archives = HashMap<PathBuf, (Identity, Arc<Archive>)>;

/// Parsed once per process while the file stays the same.
pub fn load(path: &Path) -> Result<Arc<Archive>> {
    static CACHE: Mutex<Option<Archives>> = Mutex::new(None);
    let key = fs::canonicalize(path).map_err(unreadable)?;
    let current = identity(&fs::metadata(&key).map_err(unreadable)?)?;
    let mut cache = CACHE.lock().unwrap_or_else(PoisonError::into_inner);
    let entry = cache.get_or_insert_default().entry(key);
    if let Entry::Occupied(found) = &entry {
        if found.get().0 == current {
            return Ok(found.get().1.clone());
        }
    }
    let (identity, data) = read(entry.key())?;
    let archive = Arc::new(parse(&data)?);
    entry.insert_entry((identity, archive.clone()));
    Ok(archive)
}

#[cfg(test)]
mod tests;
