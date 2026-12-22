// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
use super::{Config, Error};
use std::{
    fs,
    path::{Path, PathBuf},
    time::SystemTime,
};

pub fn config_path(get: impl Fn(&str) -> Option<String>) -> PathBuf {
    let path = |key: &str| get(key).filter(|s| !s.is_empty()).map(PathBuf::from);
    if let Some(explicit) = path("FGVK_CONFIG") {
        return explicit;
    }
    let root = path("XDG_CONFIG_HOME")
        .or_else(|| path("HOME").map(|home| home.join(".config")))
        .unwrap_or_else(|| PathBuf::from("/etc"));
    root.join("framegen-vulkan/conf.toml")
}

struct FileState {
    path: PathBuf,
    stamp: SystemTime,
    failure: Option<(SystemTime, u64)>,
    next_check: u64,
}

pub struct Watch {
    config: Config,
    file: Option<FileState>,
}

fn stamp(path: &Path) -> Result<SystemTime, Error> {
    fs::metadata(path)
        .and_then(|meta| meta.modified())
        .map_err(Error::Read)
}

fn read(path: &Path) -> Result<Config, Error> {
    Config::parse(&fs::read_to_string(path).map_err(Error::Read)?)
}

impl Watch {
    pub fn open(get: impl Fn(&str) -> Option<String>) -> Result<Self, Error> {
        if let Some(config) = Config::environment(&get)? {
            return Ok(Self { config, file: None });
        }
        let path = config_path(get);
        let stamp = stamp(&path)?;
        let config = read(&path)?;
        Ok(Self {
            config,
            file: Some(FileState {
                path,
                stamp,
                failure: None,
                next_check: 0,
            }),
        })
    }

    pub fn snapshot(&self) -> &Config {
        &self.config
    }

    pub fn poll(&mut self, now_ns: u64, force: bool) -> Result<bool, Error> {
        let Some(file) = &mut self.file else {
            return Ok(false);
        };
        if !force && now_ns < file.next_check {
            return Ok(false);
        }
        file.next_check = now_ns.saturating_add(250_000_000);
        let changed = stamp(&file.path)?;
        if changed == file.stamp
            || matches!(file.failure, Some((failed, retry)) if failed == changed && now_ns < retry)
        {
            return Ok(false);
        }
        match read(&file.path) {
            Ok(config) => {
                self.config = config;
                file.stamp = changed;
                file.failure = None;
                Ok(true)
            }
            Err(error) => {
                file.failure = Some((changed, now_ns.saturating_add(50_000_000)));
                Err(error)
            }
        }
    }
}
