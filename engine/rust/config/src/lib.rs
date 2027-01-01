// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Read-only renderer snapshots. No UI, Vulkan or backend dependencies.
#![forbid(unsafe_code)]

mod advanced;
mod identify;
mod watch;

pub use identify::{Identity, Match, Selection};
pub use watch::{config_path, Watch};

use fgvk_policy::profile::{CopyMode, Device, Multiplier, Output, Profile, Resources, Startup};
use fgvk_policy::tuning;
use std::{collections::HashMap, fmt, io, sync::Arc};
use toml_edit::{DocumentMut, Item, TableLike};

#[derive(Debug)]
pub enum Error {
    Read(io::Error),
    Parse(toml_edit::TomlError),
    Invalid(&'static str),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read(e) => e.fmt(f),
            Self::Parse(e) => e.fmt(f),
            Self::Invalid(field) => write!(f, "invalid renderer setting {field}"),
        }
    }
}

impl std::error::Error for Error {}

#[derive(Debug, Clone)]
pub struct Entry {
    pub name: String,
    pub active_in: Vec<String>,
    /// Missing on profiles that inherit the legacy launcher switch.
    pub live_readings: Option<bool>,
    gpu: Option<String>,
    gpus: Arc<HashMap<String, Renderer>>,
    dll: Option<String>,
    // The owned strings above are borrowed only while projecting a snapshot.
    values: Profile<'static>,
}

impl Entry {
    pub fn profile(&self) -> Profile<'_> {
        self.profile_for_gpu(self.gpu.as_deref())
    }

    /// The profile's GPU restriction and the device's settings are independent.
    pub fn profile_for_gpu(&self, name: Option<&str>) -> Profile<'_> {
        let mut profile = self.values;
        profile.device.gpu = self.gpu.as_deref();
        if let Some(renderer) = name.and_then(|name| self.gpus.get(name)) {
            profile.startup = renderer.startup(
                profile.startup.provisioned,
                profile.startup.image_compatibility,
                profile.startup.allow_fp16,
            );
        }
        profile
    }

    /// Preflight runs before Vulkan knows the game's GPU. For Auto we need
    /// the union of possible requests, including an unconfigured device.
    pub fn any_startup(&self, matches: impl Fn(Startup) -> bool) -> bool {
        matches(self.profile().startup)
            || (self.gpu.is_none()
                && self
                    .gpus
                    .keys()
                    .any(|name| matches(self.profile_for_gpu(Some(name)).startup)))
    }

    /// The Lossless.dll, whether or not the profile uses it.
    pub fn dll(&self) -> Option<&str> {
        self.dll.as_deref()
    }
}

#[derive(Debug)]
pub struct Config {
    entries: Vec<Entry>,
    default: Option<String>,
    environment: bool,
}

fn multiplier(value: i64) -> Result<Multiplier, Error> {
    match value {
        2 => Ok(Multiplier::Two),
        3 => Ok(Multiplier::Three),
        4 => Ok(Multiplier::Four),
        5 => Ok(Multiplier::Five),
        _ => Err(Error::Invalid("multiplier")),
    }
}

fn validate(values: Profile<'static>, pacing: &str) -> Result<Profile<'static>, Error> {
    if values.base_fps_cap > 1000 {
        return Err(Error::Invalid("base_fps_cap"));
    }
    if !matches!(values.resources.target, 0 | 30..=1000) {
        return Err(Error::Invalid("target_output_fps"));
    }
    if !(0.25..=1.).contains(&values.resources.scale) {
        return Err(Error::Invalid("flow_scale"));
    }
    if pacing != "none" {
        return Err(Error::Invalid("pacing"));
    }
    Ok(values)
}

#[derive(Debug, Clone, Copy)]
struct Renderer {
    output: Output,
    compatibility: bool,
    buffer_copy: Option<bool>,
    isolate_output: bool,
    isolated_overlap: bool,
    prefer_mailbox: bool,
    anti_lag_target: bool,
    tuning: tuning::Tuning,
    copy_queue: CopyMode,
}

impl Renderer {
    fn read(shared: &dyn TableLike) -> Self {
        Self {
            output: match shared
                .get("output_route")
                .and_then(Item::as_str)
                .unwrap_or("auto")
            {
                "compute" => Output::Compute,
                "dmabuf" => Output::Dmabuf,
                "graphics" => Output::Graphics,
                // One unknown word must not cost every game its profile. The
                // settings window shows it as automatic as well.
                _ => Output::Auto,
            },
            compatibility: shared
                .get("compatibility")
                .and_then(Item::as_bool)
                .unwrap_or(false),
            isolate_output: shared
                .get("isolate_output")
                .and_then(Item::as_bool)
                .unwrap_or(true),
            prefer_mailbox: shared
                .get("prefer_mailbox")
                .and_then(Item::as_bool)
                .unwrap_or(false),
            isolated_overlap: shared
                .get("isolated_overlap")
                .and_then(Item::as_bool)
                .unwrap_or(true),
            anti_lag_target: shared
                .get("anti_lag_target")
                .and_then(Item::as_bool)
                .unwrap_or(true),
            buffer_copy: shared.get("buffer_copy").and_then(Item::as_bool),
            tuning: advanced::tuning(shared),
            copy_queue: match shared.get("copy_queue").and_then(Item::as_str) {
                Some("encode") => CopyMode::Encode,
                Some("compute") => CopyMode::Compute,
                Some("transfer") => CopyMode::Transfer,
                Some("graphics") => CopyMode::Graphics,
                None if shared.get("nvidia_transfer_queue").and_then(Item::as_bool)
                    == Some(true) =>
                {
                    CopyMode::Transfer
                }
                _ => CopyMode::Auto,
            },
        }
    }

    fn startup(self, provisioned: bool, image_compatibility: bool, allow_fp16: bool) -> Startup {
        Startup {
            provisioned,
            image_compatibility,
            allow_fp16,
            output: self.output,
            compatibility: self.compatibility,
            buffer_copy: self.buffer_copy,
            isolate_output: self.isolate_output,
            isolated_overlap: self.isolated_overlap,
            prefer_mailbox: self.prefer_mailbox,
            anti_lag_target: self.anti_lag_target,
            tuning: self.tuning,
            copy_queue: self.copy_queue,
        }
    }
}

fn parse_entry(
    table: &dyn TableLike,
    global: Option<&dyn TableLike>,
    shared: Renderer,
    gpus: &Arc<HashMap<String, Renderer>>,
) -> Result<Entry, Error> {
    let string = |key: &str| table.get(key).and_then(Item::as_str);
    let flag = |key: &str, fallback| table.get(key).and_then(Item::as_bool).unwrap_or(fallback);
    let legacy = |key: &str, fallback| {
        flag(
            key,
            global
                .and_then(|t| t.get(key))
                .and_then(Item::as_bool)
                .unwrap_or(fallback),
        )
    };
    let integer = |key: &'static str, default| match table.get(key) {
        Some(item) => item.as_integer().ok_or(Error::Invalid(key)),
        None => Ok(default),
    };
    let active_in = match table.get("active_in").and_then(Item::as_array) {
        Some(items) => items
            .iter()
            .filter_map(|s| s.as_str())
            .filter(|s| !s.is_empty())
            .map(String::from)
            .collect(),
        _ => string("active_in")
            .filter(|s| !s.is_empty())
            .map(String::from)
            .into_iter()
            .collect(),
    };
    let dll = string("dll").or_else(|| global?.get("dll")?.as_str());
    let scale = match table.get("flow_scale") {
        None => 0.8,
        Some(v) => v
            .as_float()
            .or_else(|| v.as_integer().map(|n| n as f64))
            .ok_or(Error::Invalid("flow_scale"))? as f32,
    };
    let fixed = multiplier(integer("multiplier", 2)?)?;
    let target = u32::try_from(integer("target_output_fps", 0)?)
        .map_err(|_| Error::Invalid("target_output_fps"))?;
    let values = Profile {
        startup: shared.startup(
            flag("frame_generation_provisioned", true),
            flag("swapchain_image_count_compatibility", false),
            legacy("allow_fp16", false),
        ),
        device: Device { gpu: None },
        resources: Resources {
            optical_flow: legacy("optical_flow", true),
            dll: 0,
            // A target finds its own multiplier.
            multiplier: if target > 0 { Multiplier::Five } else { fixed },
            scale,
            lighter: flag("performance_mode", false),
            target,
        },
        enabled: flag("frame_generation_enabled", true),
        base_fps_cap: u32::try_from(integer("base_fps_cap", 0)?)
            .map_err(|_| Error::Invalid("base_fps_cap"))?,
    };
    Ok(Entry {
        name: string("name").unwrap_or("unnamed").to_owned(),
        active_in,
        live_readings: table.get("live_readings").and_then(Item::as_bool),
        gpus: Arc::clone(gpus),
        gpu: string("gpu").filter(|s| !s.is_empty()).map(String::from),
        dll: dll.filter(|s| !s.is_empty()).map(String::from),
        values: validate(values, string("pacing").unwrap_or("none"))?,
    })
}

impl Config {
    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    pub fn parse(text: &str) -> Result<Self, Error> {
        let document = text.parse::<DocumentMut>().map_err(Error::Parse)?;
        if document.get("version").and_then(Item::as_integer) != Some(2) {
            return Err(Error::Invalid("version"));
        }
        let global = document
            .get("global")
            .map(|item| item.as_table_like().ok_or(Error::Invalid("global")))
            .transpose()?;
        let default = global
            .and_then(|g| g.get("default_profile")?.as_str())
            .map(String::from);
        let mut entries = Vec::new();
        let empty = toml_edit::Table::new();
        let shared = Renderer::read(advanced::source(&document).unwrap_or(&empty));
        let gpus = Arc::new(
            advanced::gpus(&document)
                .map(|(name, table)| (name.to_owned(), Renderer::read(table)))
                .collect(),
        );
        if let Some(profiles) = document.get("profile") {
            if let Some(tables) = profiles.as_array_of_tables() {
                for table in tables {
                    entries.push(parse_entry(table, global, shared, &gpus)?);
                }
            } else if let Some(array) = profiles.as_array() {
                for value in array {
                    let table = value.as_inline_table().ok_or(Error::Invalid("profile"))?;
                    entries.push(parse_entry(table, global, shared, &gpus)?);
                }
            } else {
                return Err(Error::Invalid("profile"));
            }
        }
        Ok(Self {
            entries,
            default,
            environment: false,
        })
    }

    /// FGVK_ENV is selected by presence, even when its value is empty.
    pub fn environment(get: impl Fn(&str) -> Option<String>) -> Result<Option<Self>, Error> {
        if get("FGVK_ENV").is_none() {
            return Ok(None);
        }
        let dll = get("FGVK_DLL_PATH").filter(|s| !s.is_empty());
        let switch = |key: &str, default| get(key).map_or(default, |s| s != "0");
        let one = |key: &str| get(key).as_deref() == Some("1");
        let values = Profile {
            startup: Startup {
                provisioned: switch("FGVK_FRAME_GENERATION_PROVISIONED", true),
                image_compatibility: switch("FGVK_SWAPCHAIN_IMAGE_COUNT_COMPATIBILITY", false),
                allow_fp16: get("FGVK_NO_FP16").is_some_and(|s| !s.is_empty() && s != "1"),
                output: Output::Auto,
                compatibility: switch("FGVK_COMPATIBILITY", false),
                buffer_copy: None,
                isolate_output: true,
                isolated_overlap: true,
                prefer_mailbox: false,
                anti_lag_target: true,
                tuning: Default::default(),
                copy_queue: CopyMode::Auto.with_override(get("FGVK_COPY_QUEUE").as_deref()),
            },
            device: Device { gpu: None },
            resources: Resources {
                optical_flow: dll.is_none(),
                dll: 0,
                multiplier: multiplier(
                    get("FGVK_MULTIPLIER")
                        .as_deref()
                        .unwrap_or("2")
                        .parse()
                        .map_err(|_| Error::Invalid("FGVK_MULTIPLIER"))?,
                )?,
                scale: get("FGVK_FLOW_SCALE")
                    .as_deref()
                    .unwrap_or("0.8")
                    .parse()
                    .map_err(|_| Error::Invalid("FGVK_FLOW_SCALE"))?,
                lighter: one("FGVK_PERFORMANCE_MODE"),
                target: 0,
            },
            enabled: switch("FGVK_FRAME_GENERATION_ENABLED", true),
            base_fps_cap: get("FGVK_BASE_FPS_CAP")
                .as_deref()
                .unwrap_or("0")
                .parse()
                .map_err(|_| Error::Invalid("FGVK_BASE_FPS_CAP"))?,
        };
        let entry = Entry {
            name: "(environment)".into(),
            active_in: vec![],
            live_readings: None,
            gpu: get("FGVK_GPU"),
            gpus: Default::default(),
            dll,
            values: validate(values, get("FGVK_PACING").as_deref().unwrap_or("none"))?,
        };
        Ok(Some(Self {
            entries: vec![entry],
            default: None,
            environment: true,
        }))
    }
}
