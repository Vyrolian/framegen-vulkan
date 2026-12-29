// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
use super::{Config, Entry};
use std::{
    fs,
    io::{BufRead, BufReader},
    path::Path,
    sync::OnceLock,
};

#[derive(Default, Debug)]
pub struct Identity {
    pub executable: String,
    pub wine: Option<String>,
    pub process: String,
    pub requested: Option<String>,
    pub fallback: Option<String>,
    pub use_default: bool,
}

impl Identity {
    pub fn read(dir: &Path) -> Self {
        let executable = fs::read_link(dir.join("exe"))
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        let wine = if executable.contains("wine") || executable.contains("proton") {
            fs::File::open(dir.join("maps")).ok().and_then(|file| {
                BufReader::new(file)
                    .lines()
                    .map_while(Result::ok)
                    .find_map(|line| {
                        if !line
                            .as_bytes()
                            .last_chunk::<4>()?
                            .eq_ignore_ascii_case(b".exe")
                        {
                            return None;
                        }
                        let start = line.find('/').or_else(|| line.rfind(' '))?;
                        Some(line[start..].to_owned())
                    })
            })
        } else {
            None
        };
        let mut process = fs::read_to_string(dir.join("comm")).unwrap_or_default();
        if process.ends_with('\n') {
            process.pop();
        }
        Self {
            executable,
            wine,
            process,
            ..Self::default()
        }
    }

    pub fn with_overrides(mut self, get: impl Fn(&str) -> Option<String>) -> Self {
        self.requested = get("FGVK_PROFILE").filter(|s| !s.is_empty());
        self.fallback = get("FGVK_PROFILE_FALLBACK").filter(|s| !s.is_empty());
        self.use_default = get("FGVK_USE_DEFAULT_PROFILE").as_deref() == Some("1");
        self
    }

    pub fn excluded(&self) -> bool {
        static EXCLUDED: OnceLock<Vec<String>> = OnceLock::new();
        let excluded = EXCLUDED.get_or_init(|| {
            let registry: Vec<serde_json::Value> =
                serde_json::from_str(include_str!("../launcher_exclusions.json"))
                    .expect("checked launcher registry");
            registry
                .iter()
                .flat_map(|item| {
                    item["executables"]
                        .as_array()
                        .expect("launcher executable list")
                })
                .map(|name| name.as_str().expect("launcher executable").to_owned())
                .collect()
        });
        let path = self
            .wine
            .as_deref()
            .filter(|w| !w.is_empty())
            .unwrap_or(&self.executable);
        let name = path.rsplit(['/', '\\']).next().unwrap_or_default();
        excluded
            .iter()
            .any(|entry| entry.eq_ignore_ascii_case(name))
    }
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Match {
    Override,
    Executable,
    Wine,
    Process,
    Fallback,
}

#[derive(Debug)]
pub struct Selection<'a> {
    pub how: Match,
    pub entry: &'a Entry,
}

impl Config {
    pub fn select(&self, id: &Identity) -> Option<Selection<'_>> {
        if id.excluded() {
            return None;
        }
        let named = |name: &str| self.entries.iter().find(|e| e.name == name);
        // `Game.exe` also ends `XComGame.exe`, so whole names go first.
        let suffix = |path: &str| {
            let whole = |s: &str| {
                let rest = path.strip_suffix(s);
                rest.is_some_and(|r| r.is_empty() || r.ends_with(['/', '\\']))
            };
            let find = |matches: &dyn Fn(&str) -> bool| {
                let mut entries = self.entries.iter();
                entries.find(|e| e.active_in.iter().any(|s| matches(s)))
            };
            find(&whole).or_else(|| find(&|s| path.ends_with(s)))
        };
        let choose = |how, entry| Selection { how, entry };
        if self.environment {
            return self.entries.first().map(|e| choose(Match::Override, e));
        }
        if let Some(e) = id.requested.as_deref().and_then(named) {
            return Some(choose(Match::Override, e));
        }
        if let Some(e) = suffix(&id.executable) {
            return Some(choose(Match::Executable, e));
        }
        if let Some(e) = id.wine.as_deref().and_then(suffix) {
            return Some(choose(Match::Wine, e));
        }
        if !id.process.is_empty() {
            if let Some(e) = self
                .entries
                .iter()
                .find(|e| e.active_in.contains(&id.process))
            {
                return Some(choose(Match::Process, e));
            }
        }
        let fallback = id.fallback.as_deref().and_then(named).or_else(|| {
            self.default
                .as_deref()
                .filter(|name| id.use_default && !name.is_empty())
                .and_then(named)
        });
        fallback.map(|e| choose(Match::Fallback, e))
    }
}
