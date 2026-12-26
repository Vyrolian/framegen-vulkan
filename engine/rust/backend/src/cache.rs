// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! A pipeline cache file that every game shares. Drivers keep their own, but
//! often one for each game, so each would compile the same shaders again.
use ash::vk;
use std::{
    fs,
    path::{Path, PathBuf},
    process,
};

/// A larger file has collected shaders from many old versions. Start again.
const LARGEST: u64 = 64 << 20;

pub struct Cache {
    device: ash::Device,
    pub handle: vk::PipelineCache,
    path: PathBuf,
}

fn read(path: &Path) -> Vec<u8> {
    let small = fs::metadata(path).is_ok_and(|m| m.len() <= LARGEST);
    let data = small.then(|| fs::read(path).ok());
    data.flatten().unwrap_or_default()
}

/// Another game may read or replace the file at any time. Give each a
/// complete one.
fn replace(path: &Path, data: &[u8]) -> std::io::Result<()> {
    use std::{
        io::Write,
        os::unix::fs::OpenOptionsExt,
        sync::atomic::{AtomicU64, Ordering},
    };
    static NEXT: AtomicU64 = AtomicU64::new(0);
    for attempt in 0..=32 {
        let mut name = path.as_os_str().to_owned();
        name.push(format!(
            ".{}.{}.tmp",
            process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let temporary = PathBuf::from(name);
        match fs::File::options()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temporary)
        {
            Ok(mut file) => {
                file.write_all(data)?;
                return fs::rename(temporary, path);
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists && attempt < 32 => {
                continue
            }
            Err(error) => return Err(error),
        }
    }
    unreachable!()
}

impl Cache {
    /// None means building without a cache, which is only slower.
    ///
    /// # Safety
    /// The device must stay live until the cache drops.
    pub unsafe fn open(device: &ash::Device, path: &Path) -> Option<Self> {
        let create = |data: &[u8]| {
            let info = vk::PipelineCacheCreateInfo::default().initial_data(data);
            // SAFETY: the caller's device. The driver checks the data.
            unsafe { device.create_pipeline_cache(&info, None) }
        };
        // NVIDIA rejects a damaged file, others ignore it.
        let handle = create(&read(path)).or_else(|_| create(&[])).ok()?;
        Some(Self {
            device: device.clone(),
            handle,
            path: path.to_owned(),
        })
    }

    /// Store what was built since the file was written.
    pub fn save(&self) {
        // SAFETY: self owns the cache, and no build uses it any more.
        let Ok(data) = (unsafe { self.device.get_pipeline_cache_data(self.handle) }) else {
            return;
        };
        // The driver only ever adds, so an equal size means nothing is new.
        let known = fs::metadata(&self.path).is_ok_and(|m| m.len() == data.len() as u64);
        if !known {
            // Without the file the next game builds the shaders again.
            let _ = replace(&self.path, &data);
        }
    }
}

impl Drop for Cache {
    fn drop(&mut self) {
        // SAFETY: self owns the cache. Pipelines do not need it afterwards.
        unsafe { self.device.destroy_pipeline_cache(self.handle, None) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_are_replaced_whole_and_oversized_ones_ignored() {
        let folder = std::env::temp_dir().join(format!(
            "fgvk-cache-{}",
            std::time::UNIX_EPOCH.elapsed().unwrap().as_nanos()
        ));
        fs::create_dir_all(&folder).unwrap();
        let path = folder.join("cache.bin");
        assert!(read(&path).is_empty());
        for data in [&b"first"[..], b"second one"] {
            replace(&path, data).unwrap();
            assert_eq!(read(&path), data);
        }
        assert_eq!(fs::read_dir(&folder).unwrap().count(), 1);
        fs::File::create(&path)
            .unwrap()
            .set_len(LARGEST + 1)
            .unwrap();
        assert!(read(&path).is_empty());
        assert!(replace(&folder.join("missing/cache.bin"), b"x").is_err());
    }
}
