//! Reads and writes the framegen-vulkan `conf.toml` file.
//!
//! Edits go through `toml_edit::DocumentMut`, so comments, unknown keys and key
//! order survive. Each change re-reads the file, applies one edit to that copy,
//! and replaces the file atomically. A file that does not parse is reported and
//! never written.

use std::collections::{BTreeMap, HashMap};
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, Write};
use std::ops::{Range, RangeInclusive};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use toml_edit::{value, Array, ArrayOfTables, DocumentMut, Item, Table, TableLike, Value};

const APP_DIR: &str = "framegen-vulkan";
const FILE_NAME: &str = "conf.toml";
const FORMAT_VERSION: i64 = 2;
const DEFAULT_PROFILE_NAME: &str = "Main profile";
const UNNAMED_PROFILE: &str = "unnamed";
pub const DEFAULT_PROFILE_DELETE: &str =
    "Cannot delete the default profile. Set another profile as the default first.";
const STALE_PROFILE: &str = "The profile list changed on disk. Nothing was written; try again.";
const MISSING_PROFILES: &str = "The file has no profile tables.";

/// Turning the FPS limit on without a remembered value uses this number.
pub const DEFAULT_FPS_LIMIT: i64 = 60;

pub const MULTIPLIER_RANGE: RangeInclusive<i64> = 2..=5;
pub const FPS_LIMIT_RANGE: RangeInclusive<i64> = 1..=1000;
pub const BASE_FPS_CAP_RANGE: RangeInclusive<i64> = 0..=1000;
pub const TARGET_RANGE: RangeInclusive<i64> = 30..=1000;
/// Turning the target output rate on starts here, unless the profile remembers one.
pub const DEFAULT_TARGET: i64 = 120;
/// The window's own key for the last rate. The renderers ignore keys that they do not know.
const LAST_TARGET: &str = "last_target_output_fps";
pub const FLOW_SCALE_RANGE: RangeInclusive<f64> = 0.25..=1.0;

/// Values shown for keys the file leaves out. They match the Renderer defaults.
const DEFAULT_MULTIPLIER: i64 = 2;
const DEFAULT_FLOW_SCALE: f64 = 0.8;
const DEFAULT_ALLOW_FP16: bool = false;
const DEFAULT_OPTICAL_FLOW: bool = true;
const DEFAULT_PERFORMANCE_MODE: bool = false;

/// Chooses the configuration path from an environment lookup.
///
/// `FGVK_CONFIG` wins, then `$XDG_CONFIG_HOME` (only when absolute, as the XDG
/// specification requires), then `$HOME/.config`.
pub fn resolve_path(lookup: impl Fn(&str) -> Option<OsString>) -> Result<PathBuf, String> {
    if let Some(path) = non_empty(lookup("FGVK_CONFIG")) {
        return Ok(path);
    }
    if let Some(dir) = non_empty(lookup("XDG_CONFIG_HOME")).filter(|dir| dir.is_absolute()) {
        return Ok(dir.join(APP_DIR).join(FILE_NAME));
    }
    match non_empty(lookup("HOME")) {
        Some(home) => Ok(home.join(".config").join(APP_DIR).join(FILE_NAME)),
        None => Err("Set FGVK_CONFIG or HOME to locate conf.toml.".to_owned()),
    }
}

/// Treats an unset or empty environment value as absent.
pub(crate) fn non_empty(value: Option<OsString>) -> Option<PathBuf> {
    value.filter(|value| !value.is_empty()).map(PathBuf::from)
}

/// Prefixes `message` with the 1-based line where `span` starts in `text`, as `line N: message`.
/// A missing span counts as line 1. Used by the readers of small TOML files that report errors.
pub(crate) fn located(text: &str, span: Option<Range<usize>>, message: &str) -> String {
    let offset = span.map_or(0, |span| span.start).min(text.len());
    let line = text.as_bytes()[..offset]
        .iter()
        .filter(|byte| **byte == b'\n')
        .count()
        + 1;
    format!("line {line}: {message}")
}

/// One position of the frame-generation selector.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Off,
    /// Fixed total output multiplier.
    Fixed(i64),
}

impl Mode {
    /// Derives the position from the enable switch and the multiplier. A retired
    /// `adaptive` key in the file is ignored, so `adaptive = true` reads as Fixed.
    pub fn from_settings(enabled: bool, multiplier: i64) -> Self {
        if !enabled {
            Self::Off
        } else {
            Self::Fixed(multiplier)
        }
    }

    /// Writes the keys for this position. `Off` leaves `multiplier` alone.
    fn write(self, table: &mut dyn TableLike) {
        match self {
            Self::Off => set_value(table, "frame_generation_enabled", Value::from(false)),
            Self::Fixed(multiplier) => {
                set_value(table, "frame_generation_enabled", Value::from(true));
                set_value(table, "multiplier", Value::from(multiplier));
            }
        }
    }
}

/// How finished frames reach the window system. One key holds the choice, so two routes can never
/// both be selected.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Output {
    #[default]
    Auto,
    Compute,
    Dmabuf,
    Graphics,
}

impl Output {
    fn from_setting(text: Option<&str>) -> Self {
        match text {
            Some("compute") => Self::Compute,
            Some("dmabuf") => Self::Dmabuf,
            Some("graphics") => Self::Graphics,
            _ => Self::Auto,
        }
    }

    fn setting(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Dmabuf => "dmabuf",
            Self::Compute => "compute",
            Self::Graphics => "graphics",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CopyQueue {
    #[default]
    Auto,
    Encode,
    Transfer,
    Compute,
    Graphics,
}

impl CopyQueue {
    fn setting(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Transfer => "transfer",
            Self::Encode => "encode",
            Self::Compute => "compute",
            Self::Graphics => "graphics",
        }
    }
}

/// Identifies a profile by its position and name. Edits refuse to run when the
/// file changed underneath the window and the profile at that position differs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProfileKey {
    pub index: usize,
    pub name: String,
}

/// Typed snapshot of one `[[profile]]` table.
#[derive(Clone, Debug, PartialEq)]
pub struct Profile {
    pub key: ProfileKey,
    pub active_in: Vec<String>,
    pub gpu: Option<String>,
    /// Old profiles without a choice inherit the launcher's live switch.
    pub live_readings: Option<bool>,
    pub mode: Mode,
    pub flow_scale: f64,
    pub base_fps_cap: i64,
    /// Outputs per second, or zero for the fixed multiplier.
    pub target: i64,
    /// What Target FPS returns to when it is chosen again.
    pub last_target: i64,
    pub performance_mode: bool,
    pub dll: Option<String>,
    pub allow_fp16: bool,
    pub optical_flow: bool,
}

/// Startup settings shared by every game, even before a profile is selected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Advanced {
    pub output: Output,
    /// Copies every frame instead of generating some in the screen image.
    pub compatibility: bool,
    pub copy_queue: CopyQueue,
    pub buffer_copy: Option<bool>,
    pub isolate_output: Option<bool>,
    pub isolated_overlap: bool,
    pub prefer_mailbox: bool,
    pub anti_lag_target: bool,
    pub tuning: crate::tuning::Tuning,
}

impl Default for Advanced {
    fn default() -> Self {
        read_advanced(&Table::new())
    }
}

/// Typed snapshot of the parts of the file the window edits.
#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    pub advanced: Advanced,
    pub gpus: BTreeMap<String, Advanced>,
    pub profiles: Vec<Profile>,
    pub default_profile: Option<String>,
}

impl Settings {
    fn read(doc: &DocumentMut) -> Self {
        Self {
            profiles: read_profiles(doc),
            gpus: crate::advanced::gpus(doc)
                .map(|(name, table)| (name.to_owned(), read_advanced(table)))
                .collect(),
            advanced: crate::advanced::source(doc)
                .map(read_advanced)
                .unwrap_or_default(),
            default_profile: read_default_profile(doc).map(str::to_owned),
        }
    }

    pub fn assigned_to<'a>(&'a self, gpu: &'a str) -> impl Iterator<Item = &'a Profile> {
        self.profiles
            .iter()
            .filter(move |p| p.gpu.as_deref() == Some(gpu))
    }
}

pub enum GpuChange {
    Forget,
    Migrate { to: String, replace: bool },
}

/// What the window should show for the file right now.
#[derive(Clone, Debug)]
pub enum ConfigView {
    /// The file does not exist yet. Carries the path for display.
    Missing(String),
    /// The file cannot be used. Carries the error for display.
    Invalid(String),
    Ready(Settings),
}

/// Remembers the last non-zero FPS limit for each profile during this session.
#[derive(Debug, Default)]
pub struct FpsMemory {
    last: HashMap<String, i64>,
}

impl FpsMemory {
    pub fn record(&mut self, profile: &str, value: i64) {
        if !FPS_LIMIT_RANGE.contains(&value) {
            return;
        }
        if let Some(slot) = self.last.get_mut(profile) {
            *slot = value;
        } else {
            self.last.insert(profile.to_owned(), value);
        }
    }

    /// Value to write when the FPS limit is switched on.
    pub fn enable_value(&self, profile: &str) -> i64 {
        self.last.get(profile).copied().unwrap_or(DEFAULT_FPS_LIMIT)
    }

    pub fn rename(&mut self, from: &str, to: &str) {
        if let Some(value) = self.last.remove(from) {
            self.last.insert(to.to_owned(), value);
        }
    }

    pub fn forget(&mut self, profile: &str) {
        self.last.remove(profile);
    }
}

enum Document {
    Missing,
    Invalid(String),
    Ready(DocumentMut),
}

/// The configuration file and its last-known state on disk.
pub struct Config {
    path: Result<PathBuf, String>,
    document: Document,
    modified: Option<SystemTime>,
}

impl Config {
    /// Opens the file. An unresolved path (`Err`) is reported as an invalid configuration.
    pub fn open(path: Result<PathBuf, String>) -> Self {
        let mut config = Self {
            path,
            document: Document::Missing,
            modified: None,
        };
        config.reload();
        config
    }

    pub fn view(&self) -> ConfigView {
        match &self.document {
            Document::Missing => ConfigView::Missing(self.location()),
            Document::Invalid(message) => ConfigView::Invalid(message.clone()),
            Document::Ready(doc) => ConfigView::Ready(Settings::read(doc)),
        }
    }

    /// Re-reads the file from disk.
    pub fn reload(&mut self) {
        let path = match &self.path {
            Ok(path) => path.clone(),
            Err(reason) => {
                self.document = Document::Invalid(reason.clone());
                return;
            }
        };
        self.modified = modified_time(&path);
        self.document = match fs::read_to_string(&path) {
            Ok(text) => match parse_document(&text) {
                Ok(doc) => Document::Ready(doc),
                Err(message) => Document::Invalid(format!("{}: {message}", path.display())),
            },
            Err(error) if error.kind() == io::ErrorKind::NotFound => Document::Missing,
            Err(error) => Document::Invalid(format!("Cannot read {}: {error}", path.display())),
        };
    }

    /// True when the file's modification time differs from the last read or write.
    pub fn changed_on_disk(&self) -> bool {
        match &self.path {
            Ok(path) => modified_time(path) != self.modified,
            Err(_) => false,
        }
    }

    /// Creates the file with one `Main profile` profile. Never overwrites an existing file.
    pub fn create_default(&mut self) -> Result<(), String> {
        let path = self.path.clone()?;
        if fs::symlink_metadata(&path).is_ok() {
            self.reload();
            return Err(format!(
                "{} already exists. It was not overwritten.",
                path.display()
            ));
        }
        let outcome = create_file(&path);
        self.reload();
        outcome
    }

    pub fn add_profile(
        &mut self,
        name: &str,
        precision_source: Option<&ProfileKey>,
    ) -> Result<ProfileKey, String> {
        let name = clean_name(name)?.to_owned();
        let index = self.edit(|doc| append_profile(doc, &name, precision_source))?;
        Ok(ProfileKey { index, name })
    }

    pub fn rename_profile(&mut self, key: &ProfileKey, name: &str) -> Result<(), String> {
        let name = clean_name(name)?;
        self.edit(|doc| rename_profile_in(doc, key, name))
    }

    pub fn delete_profile(&mut self, key: &ProfileKey) -> Result<(), String> {
        self.edit(|doc| remove_profile_in(doc, key))
    }

    pub fn set_default_profile(&mut self, key: &ProfileKey, enabled: bool) -> Result<(), String> {
        self.edit(|doc| {
            verified_index(doc, key)?;
            if enabled {
                write_default_profile(doc, &key.name);
                Ok(())
            } else {
                Err(
                    "There must always be a default profile. Make another profile the default instead."
                        .to_owned(),
                )
            }
        })
    }

    /// Makes the first profile the default when the file names no existing profile.
    pub fn ensure_default_profile(&mut self) -> Result<(), String> {
        self.edit(|doc| {
            let names: Vec<String> = profiles_ref(doc)
                .map(|list| {
                    list.iter()
                        .map(|table| profile_name(table).to_owned())
                        .collect()
                })
                .unwrap_or_default();
            let current = read_default_profile(doc).map(str::to_owned);
            match names.first() {
                Some(first) if !current.is_some_and(|name| names.contains(&name)) => {
                    write_default_profile(doc, first);
                }
                _ => {}
            }
            Ok(())
        })
    }

    pub fn set_active_in(&mut self, profile: &Profile, entries: &[String]) -> Result<(), String> {
        self.edit(|doc| {
            let table = profile_mut(doc, &profile.key)?;
            if read_active_in(table.get("active_in")) != profile.active_in {
                return Err("The games changed on disk. Reloaded the list. Try again.".to_owned());
            }
            write_active_in(table, entries);
            Ok(())
        })
    }

    /// Stores the flow scale rounded to hundredths, so the file holds `0.85` rather than a float artifact.
    pub fn set_flow_scale(&mut self, key: &ProfileKey, value: f64) -> Result<(), String> {
        let value = (value * 100.0).round() / 100.0;
        if !FLOW_SCALE_RANGE.contains(&value) {
            return Err("Quality must be from 25% to 100%.".to_owned());
        }
        self.edit_profile(key, |table| {
            set_value(table, "flow_scale", Value::from(value))
        })
    }

    /// Zero disables the FPS limit.
    pub fn set_base_fps_cap(&mut self, key: &ProfileKey, value: i64) -> Result<(), String> {
        check_i64("FPS limit", value, &BASE_FPS_CAP_RANGE)?;
        self.edit_profile(key, |table| {
            set_value(table, "base_fps_cap", Value::from(value))
        })
    }

    /// Zero returns to the fixed multiplier.
    pub fn set_target(&mut self, key: &ProfileKey, value: i64) -> Result<(), String> {
        if value != 0 {
            check_i64("Target output rate", value, &TARGET_RANGE)?;
        }
        self.edit_profile(key, |table| {
            set_value(table, "target_output_fps", Value::from(value));
        })
    }

    /// Picks one position of the selector that includes a target rate. Zero is a fixed `mode`.
    /// The renderer reloads after every write, so both keys change together.
    pub fn set_output_mode(
        &mut self,
        key: &ProfileKey,
        mode: Mode,
        target: i64,
    ) -> Result<(), String> {
        if target != 0 {
            check_i64("Target FPS", target, &TARGET_RANGE)?;
        }
        if let Mode::Fixed(multiplier) = mode {
            check_i64("Frame generation multiplier", multiplier, &MULTIPLIER_RANGE)?;
        }
        self.edit_profile(key, |table| {
            mode.write(table);
            let last = int_or(table, "target_output_fps", 0);
            if target == 0 && TARGET_RANGE.contains(&last) {
                set_value(table, LAST_TARGET, Value::from(last));
            }
            set_value(table, "target_output_fps", Value::from(target));
        })
    }

    pub fn set_performance_mode(&mut self, key: &ProfileKey, value: bool) -> Result<(), String> {
        self.edit_profile(key, |table| {
            set_value(table, "performance_mode", Value::from(value));
        })
    }

    pub fn set_dll(&mut self, key: &ProfileKey, dll: &str) -> Result<(), String> {
        self.edit_profile(key, |table| {
            set_value(table, "dll", Value::from(dll.trim()));
        })
    }

    pub fn set_allow_fp16(&mut self, key: &ProfileKey, value: bool) -> Result<(), String> {
        self.edit_profile(key, |table| {
            set_value(table, "allow_fp16", Value::from(value));
        })
    }

    pub fn set_live_readings(&mut self, key: &ProfileKey, enabled: bool) -> Result<(), String> {
        self.edit_profile(key, |table| {
            set_value(table, "live_readings", Value::from(enabled));
        })
    }

    pub fn set_optical_flow(&mut self, key: &ProfileKey, value: bool) -> Result<(), String> {
        self.edit_profile(key, |table| {
            set_value(table, "optical_flow", Value::from(value));
        })
    }

    pub fn set_gpu(&mut self, key: &ProfileKey, gpu: Option<&str>) -> Result<(), String> {
        self.edit_profile(key, |table| {
            set_value(table, "gpu", Value::from(gpu.unwrap_or_default()))
        })
    }

    /// Commit the settings and all profile assignments in one file replacement.
    pub fn change_gpu(
        &mut self,
        shown: &Settings,
        from: &str,
        change: &GpuChange,
    ) -> Result<(), String> {
        self.edit(|doc| {
            if &Settings::read(doc) != shown {
                return Err("Settings changed on disk. Review the GPU and profiles again.".into());
            }
            let saved = shown.gpus.contains_key(from);
            if from.is_empty() || (!saved && shown.assigned_to(from).next().is_none()) {
                return Err("No settings or profiles for this GPU.".into());
            }
            let target = match change {
                GpuChange::Forget => None,
                GpuChange::Migrate { to, replace } => {
                    if to.is_empty() || to == from {
                        return Err("Select a different GPU.".into());
                    }
                    if saved && shown.gpus.contains_key(to) && !replace {
                        return Err("Confirm replacement of the destination GPU settings.".into());
                    }
                    Some(to.as_str())
                }
            };
            if saved {
                let source = gpu_mut(doc, from)?;
                let values: Vec<_> = crate::advanced::keys()
                    .filter_map(|key| source.remove(key).map(|item| (key, item)))
                    .collect();
                if source.is_empty() {
                    let group = doc
                        .get_mut("gpu_settings")
                        .and_then(Item::as_table_like_mut)
                        .ok_or("Invalid gpu_settings table")?;
                    group.remove(from);
                    if group.is_empty() {
                        doc.remove("gpu_settings");
                    }
                }
                if let Some(name) = target {
                    let dest = gpu_mut(doc, name)?;
                    // Copy the whole set, including Auto choices represented by absent keys.
                    for key in crate::advanced::keys() {
                        dest.remove(key);
                    }
                    for (key, item) in values {
                        dest.insert(key, item);
                    }
                }
            }
            for profile in shown.assigned_to(from) {
                set_value(
                    profile_mut(doc, &profile.key)?,
                    "gpu",
                    Value::from(target.unwrap_or_default()),
                );
            }
            Ok(())
        })
    }

    fn edit_global(
        &mut self,
        gpu: &str,
        update: impl FnOnce(&mut dyn TableLike),
    ) -> Result<(), String> {
        self.edit(|doc| {
            let fresh = !crate::advanced::gpus(doc).any(|(key, _)| key == gpu);
            let initial = fresh
                .then(|| crate::advanced::source(doc).map(advanced_values))
                .flatten();
            let table = gpu_mut(doc, gpu)?;
            for (key, value) in initial.into_iter().flatten() {
                set_value(table, key, value);
            }
            update(table);
            // Returning the last preference to Auto still keeps this
            // GPU independent of the legacy defaults.
            if !crate::advanced::keys().any(|key| table.contains_key(key)) {
                set_value(table, "output_route", Value::from("auto"));
            }
            Ok(())
        })
    }

    pub fn set_output(&mut self, gpu: &str, value: Output) -> Result<(), String> {
        self.edit_global(gpu, |table| {
            set_value(table, "output_route", Value::from(value.setting()));
        })
    }

    pub fn set_compatibility(&mut self, gpu: &str, value: bool) -> Result<(), String> {
        self.edit_global(gpu, |table| {
            set_value(table, "compatibility", Value::from(value));
        })
    }

    pub fn set_copy_queue(&mut self, gpu: &str, queue: CopyQueue) -> Result<(), String> {
        self.edit_global(gpu, |table| {
            set_value(table, "copy_queue", Value::from(queue.setting()));
        })
    }

    pub fn set_isolate_output(&mut self, gpu: &str, mode: Option<bool>) -> Result<(), String> {
        self.set_switch(gpu, "isolate_output", mode)
    }

    pub fn set_isolated_overlap(&mut self, gpu: &str, enabled: bool) -> Result<(), String> {
        self.set_switch(gpu, "isolated_overlap", Some(enabled))
    }

    pub fn set_prefer_mailbox(&mut self, gpu: &str, enabled: bool) -> Result<(), String> {
        self.set_switch(gpu, "prefer_mailbox", Some(enabled))
    }

    pub fn set_anti_lag_target(&mut self, gpu: &str, enabled: bool) -> Result<(), String> {
        self.set_switch(gpu, "anti_lag_target", Some(enabled))
    }

    pub fn set_buffer_copy(&mut self, gpu: &str, mode: Option<bool>) -> Result<(), String> {
        self.set_switch(gpu, "buffer_copy", mode)
    }

    fn set_switch(&mut self, gpu: &str, key: &str, mode: Option<bool>) -> Result<(), String> {
        self.edit_global(gpu, |table| {
            if let Some(value) = mode {
                set_value(table, key, Value::from(value));
            } else {
                table.remove(key);
            }
        })
    }

    pub fn set_tuning(&mut self, gpu: &str, tuning: crate::tuning::Tuning) -> Result<(), String> {
        self.edit_global(gpu, |table| {
            for &rule in crate::tuning::Rule::ALL {
                let (key, _, _, default) = rule.spec();
                let value = tuning.rules[rule];
                if value != default || table.contains_key(key) {
                    set_value(table, key, Value::from(i64::from(value)));
                }
            }
            set_value(
                table,
                "cadence_history",
                Value::from(i64::from(tuning.cadence_history)),
            );
            set_value(
                table,
                "midpoint_history",
                Value::from(i64::from(tuning.midpoint_history)),
            );
            set_value(table, "target_early_wake", Value::from(tuning.early_wake));
            set_value(table, "target_late_grace", Value::from(tuning.late_grace));
            set_value(
                table,
                "target_wake_history",
                Value::from(i64::from(tuning.history)),
            );
            set_value(
                table,
                "target_reflex_headroom",
                Value::from(i64::from(tuning.headroom)),
            );
        })
    }

    fn location(&self) -> String {
        match &self.path {
            Ok(path) => path.display().to_string(),
            Err(_) => FILE_NAME.to_owned(),
        }
    }

    fn edit_profile<R>(
        &mut self,
        key: &ProfileKey,
        change: impl FnOnce(&mut Table) -> R,
    ) -> Result<R, String> {
        self.edit(|doc| Ok(change(profile_mut(doc, key)?)))
    }

    /// Applies one change to a fresh read of the file, then reloads the window state.
    fn edit<R>(
        &mut self,
        change: impl FnOnce(&mut DocumentMut) -> Result<R, String>,
    ) -> Result<R, String> {
        let outcome = self.apply(change);
        self.reload();
        outcome
    }

    fn apply<R>(
        &self,
        change: impl FnOnce(&mut DocumentMut) -> Result<R, String>,
    ) -> Result<R, String> {
        let path = self.path.as_ref().map_err(|reason| reason.clone())?;
        let text = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Err(format!("{} is missing. Create it first.", path.display()));
            }
            Err(error) => return Err(format!("Cannot read {}: {error}", path.display())),
        };
        let mut doc = parse_document(&text).map_err(|message| {
            format!("{}: {message}. The file was not changed.", path.display())
        })?;
        preserve_legacy_settings(&mut doc);
        let result = change(&mut doc)?;
        write_atomically(path, &doc.to_string())
            .map_err(|error| format!("Cannot save {}: {error}", path.display()))?;
        Ok(result)
    }
}

pub(crate) fn modified_time(path: &Path) -> Option<SystemTime> {
    fs::metadata(path).and_then(|meta| meta.modified()).ok()
}

fn create_file(path: &Path) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("Cannot create {}: {error}", parent.display()))?;
    }
    write_atomically(path, &default_document().to_string())
        .map_err(|error| format!("Cannot write {}: {error}", path.display()))
}

/// Parses and checks the root keys the window depends on. Unknown keys are kept.
fn parse_document(text: &str) -> Result<DocumentMut, String> {
    let doc: DocumentMut = text
        .parse()
        .map_err(|error: toml_edit::TomlError| error.to_string())?;
    if doc.get("version").and_then(Item::as_integer) != Some(FORMAT_VERSION) {
        return Err(format!(
            "unsupported configuration version; expected version = {FORMAT_VERSION}"
        ));
    }
    if doc
        .get("profile")
        .is_some_and(|item| !item.is_array_of_tables())
    {
        return Err("profile entries must be written as [[profile]] tables".to_owned());
    }
    if doc
        .get("global")
        .is_some_and(|item| item.as_table_like().is_none())
    {
        return Err("global must be a table".to_owned());
    }
    for table in profiles_ref(&doc).into_iter().flatten() {
        for (key, range) in [
            ("multiplier", MULTIPLIER_RANGE),
            ("base_fps_cap", BASE_FPS_CAP_RANGE),
            ("target_output_fps", TARGET_RANGE),
        ] {
            if let Some(item) = table.get(key) {
                if !item
                    .as_integer()
                    .is_some_and(|v| range.contains(&v) || key == "target_output_fps" && v == 0)
                {
                    return Err(format!("Invalid {key} in profile {}", profile_name(table)));
                }
            }
        }
        if let Some(item) = table.get("flow_scale") {
            if !item
                .as_float()
                .or_else(|| item.as_integer().map(|n| n as f64))
                .is_some_and(|v| FLOW_SCALE_RANGE.contains(&v))
            {
                return Err(format!(
                    "Invalid flow_scale in profile {}",
                    profile_name(table)
                ));
            }
        }
        if table
            .get("pacing")
            .and_then(Item::as_str)
            .is_some_and(|v| v != "none")
        {
            return Err(format!("Invalid pacing in profile {}", profile_name(table)));
        }
    }
    Ok(doc)
}

/// The document written when no file exists yet.
pub fn default_document() -> DocumentMut {
    let mut doc = DocumentMut::new();
    doc.insert("version", value(FORMAT_VERSION));
    write_default_profile(&mut doc, DEFAULT_PROFILE_NAME);
    let mut profiles = ArrayOfTables::new();
    profiles.push(new_profile(DEFAULT_PROFILE_NAME));
    doc.insert("profile", Item::ArrayOfTables(profiles));
    doc
}

fn new_profile(name: &str) -> Table {
    let mut table = Table::new();
    table.insert("name", value(name));
    table.insert("active_in", value(Array::new()));
    table.insert("frame_generation_enabled", value(true));
    table.insert("live_readings", value(false));
    table.insert("multiplier", value(DEFAULT_MULTIPLIER));
    table.insert("flow_scale", value(DEFAULT_FLOW_SCALE));
    table.insert("base_fps_cap", value(0_i64));
    // Explicit defaults keep legacy global values from leaking into new profiles.
    table.insert("dll", value(""));
    table.insert("allow_fp16", value(DEFAULT_ALLOW_FP16));
    table.insert("optical_flow", value(DEFAULT_OPTICAL_FLOW));
    table
}

/// Preserve the original default's choices before any edit can change the
/// default or the profile order. Leave old keys and their comments intact.
fn preserve_legacy_settings(doc: &mut DocumentMut) {
    let Some(source) = crate::advanced::legacy(doc) else {
        return;
    };
    let values = advanced_values(source);
    if values.is_empty()
        && !profiles_ref(doc)
            .into_iter()
            .flatten()
            .any(|profile| crate::advanced::keys().any(|key| profile.contains_key(key)))
    {
        return;
    }
    if let Some(global) = global_mut(doc) {
        if values.is_empty() {
            set_value(global, "output_route", Value::from("auto"));
        }
        for (key, value) in values {
            set_value(global, key, value);
        }
    }
}

fn advanced_values(source: &dyn TableLike) -> Vec<(&'static str, Value)> {
    crate::advanced::keys()
        .filter_map(|key| {
            let v = source.get(key)?.as_value()?;
            let mut v = v.clone();
            v.decor_mut().clear();
            Some((key, v))
        })
        .collect()
}

fn gpu_mut<'a>(doc: &'a mut DocumentMut, name: &str) -> Result<&'a mut dyn TableLike, String> {
    if name.is_empty() {
        return Err("Missing GPU name".into());
    }
    if !doc.contains_key("gpu_settings") {
        let mut group = Table::new();
        group.set_implicit(true);
        doc.insert("gpu_settings", Item::Table(group));
    }
    let group = doc
        .get_mut("gpu_settings")
        .and_then(Item::as_table_like_mut)
        .ok_or("Invalid gpu_settings table")?;
    if !group.contains_key(name) {
        group.insert(name, Item::Table(Table::new()));
    }
    group
        .get_mut(name)
        .and_then(Item::as_table_like_mut)
        .ok_or_else(|| format!("Invalid GPU settings for {name}"))
}

fn read_advanced(table: &dyn TableLike) -> Advanced {
    Advanced {
        output: Output::from_setting(table.get("output_route").and_then(Item::as_str)),
        compatibility: table
            .get("compatibility")
            .and_then(Item::as_bool)
            .unwrap_or(false),
        isolate_output: table.get("isolate_output").and_then(Item::as_bool),
        prefer_mailbox: table
            .get("prefer_mailbox")
            .and_then(Item::as_bool)
            .unwrap_or(false),
        isolated_overlap: table
            .get("isolated_overlap")
            .and_then(Item::as_bool)
            .unwrap_or(true),
        anti_lag_target: table
            .get("anti_lag_target")
            .and_then(Item::as_bool)
            .unwrap_or(true),
        buffer_copy: table.get("buffer_copy").and_then(Item::as_bool),
        tuning: crate::advanced::tuning(table),
        copy_queue: match table.get("copy_queue").and_then(Item::as_str) {
            Some("encode") => CopyQueue::Encode,
            Some("compute") => CopyQueue::Compute,
            Some("transfer") => CopyQueue::Transfer,
            Some("graphics") => CopyQueue::Graphics,
            None if table.get("nvidia_transfer_queue").and_then(Item::as_bool) == Some(true) => {
                CopyQueue::Transfer
            }
            _ => CopyQueue::Auto,
        },
    }
}

fn read_profiles(doc: &DocumentMut) -> Vec<Profile> {
    let legacy = doc.get("global").and_then(Item::as_table_like);
    profiles_ref(doc)
        .map(|profiles| {
            profiles
                .iter()
                .enumerate()
                .map(|(index, table)| read_profile(index, table, legacy))
                .collect()
        })
        .unwrap_or_default()
}

fn read_profile(index: usize, table: &Table, legacy: Option<&dyn TableLike>) -> Profile {
    let profile_bool = |key, default| {
        table
            .get(key)
            .and_then(Item::as_bool)
            .or_else(|| legacy?.get(key)?.as_bool())
            .unwrap_or(default)
    };
    let enabled = table
        .get("frame_generation_enabled")
        .and_then(Item::as_bool)
        .unwrap_or(true);
    Profile {
        key: ProfileKey {
            index,
            name: profile_name(table).to_owned(),
        },
        active_in: read_active_in(table.get("active_in")),
        gpu: table
            .get("gpu")
            .and_then(Item::as_str)
            .filter(|name| !name.is_empty())
            .map(str::to_owned),
        live_readings: table.get("live_readings").and_then(Item::as_bool),
        mode: Mode::from_settings(enabled, int_or(table, "multiplier", DEFAULT_MULTIPLIER)),
        flow_scale: float_or(table, "flow_scale", DEFAULT_FLOW_SCALE),
        base_fps_cap: int_or(table, "base_fps_cap", 0),
        target: int_or(table, "target_output_fps", 0),
        last_target: Some(int_or(table, LAST_TARGET, DEFAULT_TARGET))
            .filter(|last| TARGET_RANGE.contains(last))
            .unwrap_or(DEFAULT_TARGET),
        performance_mode: table
            .get("performance_mode")
            .and_then(Item::as_bool)
            .unwrap_or(DEFAULT_PERFORMANCE_MODE),
        dll: table
            .get("dll")
            .and_then(Item::as_str)
            .or_else(|| legacy?.get("dll")?.as_str())
            .filter(|path| !path.is_empty())
            .map(str::to_owned),
        allow_fp16: profile_bool("allow_fp16", DEFAULT_ALLOW_FP16),
        optical_flow: profile_bool("optical_flow", DEFAULT_OPTICAL_FLOW),
    }
}

/// Accepts either a single string or an array of strings. Other entries are ignored.
fn read_active_in(item: Option<&Item>) -> Vec<String> {
    match item {
        Some(item) => match (item.as_str(), item.as_array()) {
            (Some(entry), _) => vec![entry.to_owned()],
            (None, Some(array)) => array
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect(),
            _ => Vec::new(),
        },
        None => Vec::new(),
    }
}

fn read_default_profile(doc: &DocumentMut) -> Option<&str> {
    doc.get("global")?
        .as_table_like()?
        .get("default_profile")?
        .as_str()
        .filter(|name| !name.is_empty())
}

fn write_default_profile(doc: &mut DocumentMut, name: &str) {
    if let Some(global) = global_mut(doc) {
        set_value(global, "default_profile", Value::from(name));
    }
}

fn int_or(table: &Table, key: &str, default: i64) -> i64 {
    table.get(key).and_then(Item::as_integer).unwrap_or(default)
}

fn float_or(table: &Table, key: &str, default: f64) -> f64 {
    table
        .get(key)
        .and_then(|item| {
            item.as_float()
                .or_else(|| item.as_integer().map(|v| v as f64))
        })
        .unwrap_or(default)
}

fn profile_name(table: &Table) -> &str {
    table
        .get("name")
        .and_then(Item::as_str)
        .unwrap_or(UNNAMED_PROFILE)
}

fn profiles_ref(doc: &DocumentMut) -> Option<&ArrayOfTables> {
    doc.get("profile").and_then(Item::as_array_of_tables)
}

fn profiles_mut(doc: &mut DocumentMut) -> Result<&mut ArrayOfTables, String> {
    doc.get_mut("profile")
        .and_then(Item::as_array_of_tables_mut)
        .ok_or_else(|| MISSING_PROFILES.to_owned())
}

fn ensure_profiles(doc: &mut DocumentMut) -> Result<&mut ArrayOfTables, String> {
    if doc.get("profile").is_none() {
        doc.insert("profile", Item::ArrayOfTables(ArrayOfTables::new()));
    }
    profiles_mut(doc)
}

/// Appends a fresh profile, carrying over only the selected precision.
fn append_profile(
    doc: &mut DocumentMut,
    name: &str,
    precision_source: Option<&ProfileKey>,
) -> Result<usize, String> {
    let mut profile = new_profile(name);
    if let Some(source) = precision_source {
        let index = verified_index(doc, source)?;
        let selected = profiles_ref(doc)
            .and_then(|profiles| profiles.get(index))
            .ok_or_else(|| STALE_PROFILE.to_owned())?;
        let legacy = doc.get("global").and_then(Item::as_table_like);
        let allow_fp16 = read_profile(index, selected, legacy).allow_fp16;
        set_value(&mut profile, "allow_fp16", Value::from(allow_fp16));
    }
    let profiles = ensure_profiles(doc)?;
    if name_taken(profiles, name, None) {
        return Err(taken(name));
    }
    profiles.push(profile);
    Ok(profiles.len() - 1)
}

fn rename_profile_in(doc: &mut DocumentMut, key: &ProfileKey, name: &str) -> Result<(), String> {
    let index = verified_index(doc, key)?;
    let profiles = profiles_mut(doc)?;
    if name_taken(profiles, name, Some(index)) {
        return Err(taken(name));
    }
    let table = profiles
        .get_mut(index)
        .ok_or_else(|| STALE_PROFILE.to_owned())?;
    set_value(table, "name", Value::from(name));
    if read_default_profile(doc) == Some(key.name.as_str()) {
        write_default_profile(doc, name);
    }
    Ok(())
}

fn remove_profile_in(doc: &mut DocumentMut, key: &ProfileKey) -> Result<(), String> {
    let index = verified_index(doc, key)?;
    if read_default_profile(doc) == Some(key.name.as_str()) {
        return Err(DEFAULT_PROFILE_DELETE.to_owned());
    }
    let profiles = profiles_mut(doc)?;
    if profiles.len() <= 1 {
        return Err("The last profile cannot be deleted.".to_owned());
    }
    profiles.remove(index);
    Ok(())
}

fn verified_index(doc: &DocumentMut, key: &ProfileKey) -> Result<usize, String> {
    let profiles = profiles_ref(doc).ok_or_else(|| STALE_PROFILE.to_owned())?;
    match profiles.get(key.index) {
        Some(table) if profile_name(table) == key.name => Ok(key.index),
        _ => Err(STALE_PROFILE.to_owned()),
    }
}

fn profile_mut<'a>(doc: &'a mut DocumentMut, key: &ProfileKey) -> Result<&'a mut Table, String> {
    let index = verified_index(doc, key)?;
    profiles_mut(doc)?
        .get_mut(index)
        .ok_or_else(|| STALE_PROFILE.to_owned())
}

fn name_taken(profiles: &ArrayOfTables, name: &str, except: Option<usize>) -> bool {
    profiles
        .iter()
        .enumerate()
        .any(|(index, table)| Some(index) != except && profile_name(table) == name)
}

fn taken(name: &str) -> String {
    format!("A profile named \"{name}\" already exists.")
}

fn clean_name(name: &str) -> Result<&str, String> {
    let name = name.trim();
    if name.is_empty() {
        Err("Profile names cannot be empty.".to_owned())
    } else {
        Ok(name)
    }
}

fn check_i64(label: &str, value: i64, range: &RangeInclusive<i64>) -> Result<(), String> {
    if range.contains(&value) {
        Ok(())
    } else {
        Err(format!(
            "{label} must be a whole number from {} to {}.",
            range.start(),
            range.end()
        ))
    }
}

/// Replaces a value and keeps the formatting around it, including any trailing comment.
fn set_value(table: &mut dyn TableLike, key: &str, mut new: Value) {
    match table.get_mut(key) {
        Some(item) => {
            if let Some(old) = item.as_value() {
                *new.decor_mut() = old.decor().clone();
            }
            *item = Item::Value(new);
        }
        None => {
            table.insert(key, Item::Value(new));
        }
    }
}

fn write_active_in(table: &mut dyn TableLike, entries: &[String]) {
    let mut array = Array::new();
    for entry in entries {
        array.push(entry.as_str());
    }
    set_value(table, "active_in", Value::Array(array));
}

/// The `[global]` table, created empty when the file has none.
fn global_mut(doc: &mut DocumentMut) -> Option<&mut dyn TableLike> {
    if doc.get("global").is_none() {
        doc.insert("global", Item::Table(Table::new()));
    }
    doc.get_mut("global")?.as_table_like_mut()
}

/// Syncs an exclusively created sibling before replacing the target.
///
/// Symbolic links are followed so the link itself survives. The original file's
/// permissions carry over to the replacement.
pub(crate) fn write_atomically(path: &Path, text: &str) -> io::Result<()> {
    let target = match fs::canonicalize(path) {
        Ok(target) => target,
        Err(error) if error.kind() == io::ErrorKind::NotFound && !path.is_symlink() => {
            path.to_path_buf()
        }
        Err(error) => return Err(error),
    };
    replace_file(&target, text)
}

pub(crate) fn replace_file(target: &Path, text: &str) -> io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let Some(file_name) = target.file_name() else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "configuration path has no file name",
        ));
    };
    let permissions = fs::symlink_metadata(target)
        .ok()
        .filter(|m| m.is_file())
        .map(|m| m.permissions());
    let mut attempts = 0;
    let (tmp, mut file) = loop {
        let mut name = file_name.to_os_string();
        name.push(format!(
            ".{}.{}.tmp",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let tmp = target.with_file_name(name);
        match File::options()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)
        {
            Ok(file) => break (tmp, file),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists && attempts < 32 => {
                attempts += 1
            }
            Err(error) => return Err(error),
        }
    };
    let fill = || {
        file.write_all(text.as_bytes())?;
        if let Some(permissions) = permissions {
            file.set_permissions(permissions)?;
        }
        file.sync_all()?;
        fs::rename(&tmp, target)
    };
    if let Err(error) = fill() {
        // Created above, under a name of its own.
        let _ = fs::remove_file(&tmp);
        return Err(error);
    }
    if let Some(handle) = target.parent().and_then(|dir| File::open(dir).ok()) {
        let _ = handle.sync_all();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process;
    use std::time::{SystemTime, UNIX_EPOCH};

    const BASE: &str = "version = 2\n\n[global]\nallow_fp16 = true\n\n[[profile]]\nname = \"Alpha\"\nactive_in = [\"Game.exe\"]\nframe_generation_enabled = true\nmultiplier = 3\nflow_scale = 0.85\n";

    fn parse(text: &str) -> DocumentMut {
        text.parse().expect("test document parses")
    }

    fn profiles(doc: &DocumentMut) -> Vec<Profile> {
        read_profiles(doc)
    }

    fn key(index: usize, name: &str) -> ProfileKey {
        ProfileKey {
            index,
            name: name.to_owned(),
        }
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("fgvk-test-{tag}-{}-{nanos}", process::id()));
        fs::create_dir_all(&dir).expect("create test directory");
        dir
    }

    const POSITIONS: [Mode; 5] = [
        Mode::Off,
        Mode::Fixed(2),
        Mode::Fixed(3),
        Mode::Fixed(4),
        Mode::Fixed(5),
    ];

    #[test]
    fn mode_round_trips_all_five_positions() {
        for mode in POSITIONS {
            let mut doc = parse(BASE);
            let profile = profile_mut(&mut doc, &key(0, "Alpha")).expect("profile");
            mode.write(profile);
            let read = profiles(&doc).remove(0);
            assert_eq!(read.mode, mode, "round trip for {mode:?}");
        }
    }

    #[test]
    fn mode_writes_the_documented_keys() {
        let mut doc = parse(BASE);
        let profile = profile_mut(&mut doc, &key(0, "Alpha")).expect("profile");
        Mode::Fixed(4).write(profile);
        assert_eq!(profile["frame_generation_enabled"].as_bool(), Some(true));
        assert_eq!(profile["multiplier"].as_integer(), Some(4));

        Mode::Off.write(profile);
        assert_eq!(profile["frame_generation_enabled"].as_bool(), Some(false));
        assert_eq!(profile["multiplier"].as_integer(), Some(4));
    }

    #[test]
    fn disabled_wins_when_deriving_the_position() {
        assert_eq!(Mode::from_settings(false, 3), Mode::Off);
        assert_eq!(Mode::from_settings(true, 5), Mode::Fixed(5));
    }

    #[test]
    fn retired_adaptive_key_reads_as_fixed_and_survives_edits() {
        let text = "version = 2\n\n[[profile]]\nname = \"Legacy\"\nframe_generation_enabled = true\nmultiplier = 4\nadaptive = true\nadaptive_max_multiplier = 5\ntarget_fps = 144\n";
        let mut doc = parse(text);
        let profile = profiles(&doc).remove(0);
        assert_eq!(profile.mode, Mode::Fixed(4));

        let profile = profile_mut(&mut doc, &key(0, "Legacy")).expect("profile");
        Mode::Fixed(3).write(profile);
        let out = doc.to_string();
        assert!(out.contains("multiplier = 3"), "{out}");
        assert!(out.contains("adaptive = true"), "{out}");
        assert!(out.contains("adaptive_max_multiplier = 5"), "{out}");
        assert!(out.contains("target_fps = 144"), "{out}");
    }

    #[test]
    fn missing_keys_use_renderer_defaults() {
        let doc = parse("version = 2\n\n[[profile]]\nname = \"Bare\"\n");
        let profile = profiles(&doc).remove(0);
        assert_eq!(profile.mode, Mode::Fixed(2));
        assert!((profile.flow_scale - 0.8).abs() < f64::EPSILON);
        assert_eq!(profile.base_fps_cap, 0);
    }

    #[test]
    fn fps_toggle_restores_the_remembered_value() {
        let mut doc = parse(BASE);
        let mut memory = FpsMemory::default();
        assert_eq!(memory.enable_value("Alpha"), 60);

        let profile = profile_mut(&mut doc, &key(0, "Alpha")).expect("profile");
        set_value(profile, "base_fps_cap", Value::from(144_i64));
        memory.record("Alpha", profiles_cap(&doc));

        let profile = profile_mut(&mut doc, &key(0, "Alpha")).expect("profile");
        set_value(profile, "base_fps_cap", Value::from(0_i64));
        assert_eq!(profiles_cap(&doc), 0, "toggle off writes zero");
        assert_eq!(
            memory.enable_value("Alpha"),
            144,
            "toggle on reuses the last value"
        );

        memory.rename("Alpha", "Beta");
        assert_eq!(memory.enable_value("Beta"), 144);
        assert_eq!(memory.enable_value("Alpha"), 60);
    }

    fn profiles_cap(doc: &DocumentMut) -> i64 {
        profiles(doc).remove(0).base_fps_cap
    }

    #[test]
    fn fps_memory_ignores_zero_and_out_of_range_values() {
        let mut memory = FpsMemory::default();
        memory.record("A", 0);
        memory.record("A", 5000);
        assert_eq!(memory.enable_value("A"), 60);
        memory.record("A", 90);
        memory.record("A", 0);
        assert_eq!(memory.enable_value("A"), 90);
    }

    #[test]
    fn active_in_reads_a_string_and_an_array() {
        let doc = parse(
            "version = 2\n\n[[profile]]\nname = \"One\"\nactive_in = \"Single.exe\"\n\n[[profile]]\nname = \"Two\"\nactive_in = [\"A.exe\", 7, \"B.exe\"]\n",
        );
        let list = profiles(&doc);
        assert_eq!(list[0].active_in, vec!["Single.exe".to_owned()]);
        assert_eq!(
            list[1].active_in,
            vec!["A.exe".to_owned(), "B.exe".to_owned()]
        );
    }

    #[test]
    fn active_in_is_always_written_as_an_array() {
        let mut doc = parse(BASE);
        let profile = profile_mut(&mut doc, &key(0, "Alpha")).expect("profile");
        write_active_in(profile, &["Game.exe".to_owned(), "Other.exe".to_owned()]);
        assert!(doc
            .to_string()
            .contains("active_in = [\"Game.exe\", \"Other.exe\"]"));
    }

    #[test]
    fn edits_keep_comments_unknown_keys_and_order() {
        let text = "# top comment\nversion = 2\nfuture_root = \"keep\"\n\n[global]\n# dll note\nallow_fp16 = true\n\n[[profile]]\n# profile note\nname = \"Alpha\"\nunknown_profile_key = 42\nmultiplier = 3 # trailing note\nadaptive = true\nactive_in = [\"Game.exe\"]\n";
        let mut doc = parse(text);
        let profile = profile_mut(&mut doc, &key(0, "Alpha")).expect("profile");
        Mode::Fixed(4).write(profile);
        write_active_in(profile, &["Game.exe".to_owned(), "New.exe".to_owned()]);
        set_value(profile, "dll", Value::from("C:/games/Lossless.dll"));
        let out = doc.to_string();

        assert!(out.contains("# top comment"));
        assert!(out.contains("future_root = \"keep\""));
        assert!(out.contains("# dll note"));
        assert!(out.contains("allow_fp16 = true"));
        assert!(out.contains("# profile note"));
        assert!(out.contains("unknown_profile_key = 42"));
        assert!(out.contains("multiplier = 4 # trailing note"), "{out}");
        assert!(out.contains("adaptive = true"), "{out}");
        assert!(out.contains("active_in = [\"Game.exe\", \"New.exe\"]"));
        assert!(out.find("name = \"Alpha\"") < out.find("multiplier = 4"));
        assert!(out.contains("dll = \"C:/games/Lossless.dll\""));
    }

    fn ready(config: &Config) -> Settings {
        match config.view() {
            ConfigView::Ready(settings) => settings,
            other => panic!("expected ready view, got {other:?}"),
        }
    }

    #[test]
    fn missing_fp16_and_performance_keys_read_as_defaults() {
        let doc = parse("version = 2\n\n[[profile]]\nname = \"Bare\"\n");
        assert!(
            !profiles(&doc)[0].allow_fp16,
            "missing precision setting reads as FP32"
        );
        assert!(
            !profiles(&doc).remove(0).performance_mode,
            "missing key reads as off"
        );

        let doc = parse(
            "version = 2\n\n[global]\nallow_fp16 = \"no\"\n\n[[profile]]\nname = \"Bare\"\nperformance_mode = 1\n",
        );
        assert!(!profiles(&doc)[0].allow_fp16, "non-boolean reads as FP32");
        assert!(
            !profiles(&doc).remove(0).performance_mode,
            "non-boolean reads as off"
        );
    }

    #[test]
    fn optical_flow_toggle_preserves_lossless_settings() {
        let dir = temp_dir("optical-flow");
        let path = dir.join(FILE_NAME);
        let fixture = BASE.replace("[global]", "[global]\ndll = '/games/Lossless.dll'");
        assert!(
            fixture.ends_with("flow_scale = 0.85\n"),
            "BASE ends in its profile table"
        );
        let fixture = format!("{fixture}performance_mode = true\n");
        fs::write(&path, fixture).expect("write fixture");
        let mut config = Config::open(Ok(path.clone()));
        assert!(
            ready(&config).profiles[0].optical_flow,
            "missing key means the built-in optical flow"
        );

        for enabled in [false, true, false] {
            config
                .set_optical_flow(&key(0, "Alpha"), enabled)
                .expect("save toggle");
            let settings = ready(&Config::open(Ok(path.clone())));
            assert_eq!(settings.profiles[0].optical_flow, enabled);
            assert_eq!(
                settings.profiles[0].dll.as_deref(),
                Some("/games/Lossless.dll")
            );
            assert!((settings.profiles[0].flow_scale - 0.85).abs() < f64::EPSILON);
            assert!(settings.profiles[0].performance_mode);
        }
    }

    #[test]
    fn fp16_and_performance_mode_setters_round_trip() {
        let dir = temp_dir("toggles");
        let path = dir.join(FILE_NAME);
        fs::write(&path, BASE).expect("write fixture");
        let mut config = Config::open(Ok(path.clone()));
        let alpha = key(0, "Alpha");

        let settings = ready(&config);
        assert!(
            settings.profiles[0].allow_fp16,
            "BASE writes allow_fp16 = true"
        );
        assert!(!settings.profiles[0].performance_mode);

        config
            .set_allow_fp16(&key(0, "Alpha"), false)
            .expect("fp16 off saves");
        config
            .set_performance_mode(&alpha, true)
            .expect("performance mode on saves");
        let settings = ready(&config);
        assert!(!settings.profiles[0].allow_fp16);
        assert!(settings.profiles[0].performance_mode);

        config.set_allow_fp16(&alpha, true).expect("fp16 on saves");
        config
            .set_performance_mode(&alpha, false)
            .expect("performance mode off saves");
        let settings = ready(&config);
        assert!(settings.profiles[0].allow_fp16);
        assert!(!settings.profiles[0].performance_mode);
    }

    #[test]
    fn retired_timing_keys_are_ignored_and_survive_unrelated_edits() {
        let text = "version = 2\n\n[[profile]]\nname = \"Alpha\"\nframe_generation_enabled = true\nmultiplier = 3\nlow_latency = false\nbatch_hold = true\nreal_present_lead = true\n";
        let doc = parse(text);
        let profile = profiles(&doc).remove(0);
        assert_eq!(profile.mode, Mode::Fixed(3));

        let dir = temp_dir("retired-low-latency");
        let path = dir.join(FILE_NAME);
        fs::write(&path, text).expect("write fixture");
        let mut config = Config::open(Ok(path.clone()));
        let alpha = key(0, "Alpha");
        config
            .set_optical_flow(&alpha, true)
            .expect("backend saves");
        let saved = fs::read_to_string(&path).expect("read saved file");
        assert!(saved.contains("real_present_lead = true"), "{saved}");
        assert!(saved.contains("low_latency = false"), "{saved}");
        assert!(saved.contains("batch_hold = true"), "{saved}");
    }

    #[test]
    fn a_target_rate_is_bounded_and_keeps_the_multiplier() {
        let dir = temp_dir("target-rate");
        let path = dir.join(FILE_NAME);
        fs::write(
            &path,
            "version = 2\n[[profile]]\nname = 'Alpha'\nmultiplier = 4\n",
        )
        .expect("write fixture");
        let mut config = Config::open(Ok(path.clone()));
        let alpha = key(0, "Alpha");
        assert_eq!(ready(&config).profiles[0].target, 0);
        for value in [144, 0] {
            config.set_target(&alpha, value).expect("save target");
            let settings = ready(&Config::open(Ok(path.clone())));
            assert_eq!(settings.profiles[0].target, value);
            assert_eq!(settings.profiles[0].mode, Mode::Fixed(4));
        }
        config
            .set_output_mode(&alpha, Mode::Off, 0)
            .expect("turn off");
        config
            .set_output_mode(&alpha, Mode::Fixed(4), 165)
            .expect("choose a target");
        let settings = ready(&Config::open(Ok(path.clone())));
        assert_eq!(settings.profiles[0].target, 165);
        assert_eq!(settings.profiles[0].mode, Mode::Fixed(4));
        config
            .set_output_mode(&alpha, Mode::Fixed(3), 0)
            .expect("choose a multiplier");
        let settings = ready(&Config::open(Ok(path.clone())));
        assert_eq!(settings.profiles[0].target, 0);
        assert_eq!(settings.profiles[0].mode, Mode::Fixed(3));
        assert!(config
            .set_output_mode(&alpha, Mode::Fixed(3), 1001)
            .is_err());
        assert!(config.set_target(&alpha, 29).is_err());
        assert!(config.set_target(&alpha, 1001).is_err());
    }

    #[test]
    fn a_target_rate_returns_after_a_multiplier() {
        let dir = temp_dir("last-target");
        let path = dir.join(FILE_NAME);
        fs::write(
            &path,
            "version = 2\n[[profile]]\nname = 'Alpha'\nmultiplier = 2\n[[profile]]\nname = 'Beta'\n",
        )
        .expect("write fixture");
        // Every read opens the file again, as after closing the window.
        let read = || ready(&Config::open(Ok(path.clone())));
        let alpha = key(0, "Alpha");
        assert_eq!(read().profiles[0].last_target, DEFAULT_TARGET);
        let mut config = Config::open(Ok(path.clone()));
        for (mode, target, last) in [
            (Mode::Fixed(2), 150, DEFAULT_TARGET),
            (Mode::Fixed(3), 0, 150),
            (Mode::Fixed(4), 0, 150),
            (Mode::Off, 0, 150),
            (Mode::Fixed(2), 90, 150),
            (Mode::Fixed(2), 0, 90),
        ] {
            config
                .set_output_mode(&alpha, mode, target)
                .expect("choose a mode");
            let settings = read();
            assert_eq!(settings.profiles[0].target, target);
            assert_eq!(settings.profiles[0].last_target, last);
            assert_eq!(settings.profiles[1].last_target, DEFAULT_TARGET);
        }
        fs::write(
            &path,
            "version = 2\n[[profile]]\nname = 'Alpha'\nlast_target_output_fps = 5\n",
        )
        .expect("write fixture");
        assert_eq!(read().profiles[0].last_target, DEFAULT_TARGET);
    }

    #[test]
    fn live_readings_only_change_the_chosen_profile() {
        let path = temp_dir("live-profile").join(FILE_NAME);
        fs::write(&path, BASE).unwrap();
        let mut config = Config::open(Ok(path.clone()));
        let other = config.add_profile("Other", None).unwrap();
        let old = key(0, "Alpha");
        assert_eq!(ready(&config).profiles[0].live_readings, None);
        assert_eq!(ready(&config).profiles[1].live_readings, Some(false));
        config.set_live_readings(&other, true).unwrap();
        config.set_live_readings(&old, false).unwrap();
        let profiles = ready(&Config::open(Ok(path))).profiles;
        assert_eq!(profiles[0].live_readings, Some(false));
        assert_eq!(profiles[1].live_readings, Some(true));
    }

    #[test]
    fn migrating_a_gpu_moves_exact_assignments_and_protects_existing_settings() {
        let path = temp_dir("gpu-migration").join(FILE_NAME);
        let original = r#"version=2
[gpu_settings.Old]
copy_queue='transfer'
cadence_history=7
future=12
[gpu_settings.New]
output_route='graphics'
buffer_copy=false
future=34
[[profile]]
name='Game'
gpu='Old' # keep
[[profile]]
name='Game 2'
gpu='Old'
[[profile]]
name='Other'
gpu='Old Plus'
[[profile]]
name='Auto'
"#;
        fs::write(&path, original).unwrap();
        let mut config = Config::open(Ok(path.clone()));
        let before = ready(&config);
        let migrate = |replace| GpuChange::Migrate {
            to: "New".into(),
            replace,
        };
        assert!(config.change_gpu(&before, "Old", &migrate(false)).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
        config.change_gpu(&before, "Old", &migrate(true)).unwrap();
        let migrated = ready(&config);
        assert!(!migrated.gpus.contains_key("Old"));
        assert_eq!(migrated.gpus["New"], before.gpus["Old"]);
        assert_eq!(migrated.assigned_to("New").count(), 2);
        assert_eq!(&migrated.profiles[2..], &before.profiles[2..]);
        let saved = fs::read_to_string(&path).unwrap();
        assert!(
            saved.contains("future=12") && saved.contains("future=34") && saved.contains("# keep")
        );
        config
            .change_gpu(&migrated, "New", &GpuChange::Forget)
            .unwrap();
        let forgot = ready(&config);
        assert!(forgot.profiles[..2].iter().all(|p| p.gpu.is_none()));
        assert_eq!(&forgot.profiles[2..], &before.profiles[2..]);
        assert!(forgot.gpus.is_empty());
    }

    #[test]
    fn a_profile_only_gpu_leaves_the_target_intact_and_rejects_stale_confirmations() {
        let path = temp_dir("gpu-filter").join(FILE_NAME);
        let original = "version=2\n[gpu_settings.New]\ncopy_queue='encode'\n[[profile]]\nname='A'\ngpu='Old'\n";
        fs::write(&path, original).unwrap();
        let mut config = Config::open(Ok(path.clone()));
        let before = ready(&config);
        let change = GpuChange::Migrate {
            to: "New".into(),
            replace: false,
        };
        let edited = format!("{original}[[profile]]\nname='B'\ngpu='Old'\n");
        fs::write(&path, &edited).unwrap();
        assert!(config.change_gpu(&before, "Old", &change).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), edited);
        config.change_gpu(&ready(&config), "Old", &change).unwrap();
        let after = ready(&config);
        assert_eq!(after.gpus, before.gpus);
        assert_eq!(after.assigned_to("New").count(), 2);
    }

    #[test]
    fn gpu_edits_keep_other_devices_and_profile_filters_independent() {
        let path = temp_dir("gpu-settings").join(FILE_NAME);
        fs::write(&path, "version=2\n[[profile]]\nname='Alpha'\ngpu='Card A' # keep\ncopy_queue='compute'\nbuffer_copy=true\ncadence_history=3\n[gpu_settings.'Card A']\nfuture=1\n").unwrap();
        let mut config = Config::open(Ok(path.clone()));
        let a = "Card A";
        let b = "GPU 2.0 [vendor]";
        assert_eq!(ready(&config).profiles[0].gpu.as_deref(), Some(a));
        config.set_output(a, Output::Compute).unwrap();
        config.set_buffer_copy(a, None).unwrap();
        config.set_copy_queue(b, CopyQueue::Transfer).unwrap();
        config.set_compatibility(b, true).unwrap();
        config.set_isolate_output(b, Some(false)).unwrap();
        config.set_isolated_overlap(b, false).unwrap();
        config.set_prefer_mailbox(b, true).unwrap();
        config.set_anti_lag_target(b, false).unwrap();
        config
            .set_tuning(b, crate::tuning::Tuning::DEFAULT)
            .unwrap();
        assert!(config.set_copy_queue("", CopyQueue::Graphics).is_err());
        let beta = config.add_profile("Beta", None).unwrap();
        assert_eq!(ready(&config).profiles[1].gpu, None);
        config.set_gpu(&beta, Some(b)).unwrap();
        let settings = ready(&Config::open(Ok(path.clone())));
        assert_eq!(settings.advanced.copy_queue, CopyQueue::Compute);
        let first = settings.gpus["Card A"];
        assert_eq!(first.output, Output::Compute);
        assert_eq!(first.copy_queue, CopyQueue::Compute);
        assert_eq!(first.buffer_copy, None);
        assert_eq!(first.tuning.cadence_history, 3);
        let second = settings.gpus["GPU 2.0 [vendor]"];
        assert!(second.compatibility);
        assert_eq!(first.isolate_output, None);
        assert_eq!(second.isolate_output, Some(false));
        assert!(first.anti_lag_target && first.isolated_overlap);
        assert!(!first.prefer_mailbox && second.prefer_mailbox);
        assert!(!second.anti_lag_target && !second.isolated_overlap);
        assert_eq!(second.copy_queue, CopyQueue::Transfer);
        assert_eq!(second.tuning, crate::tuning::Tuning::DEFAULT);
        assert_eq!(second.buffer_copy, Some(true));
        config.set_gpu(&key(0, "Alpha"), None).unwrap();
        let settings = ready(&config);
        assert_eq!(settings.profiles[0].gpu, None);
        assert_eq!(settings.profiles[1].gpu.as_deref(), Some(b));
        assert_eq!(settings.gpus[a], first);
        assert_eq!(settings.gpus["GPU 2.0 [vendor]"], second);
        let text = fs::read_to_string(path).unwrap();
        assert!(text.contains("future=1") && text.contains("# keep"));
    }

    #[test]
    fn global_controls_work_without_profiles_and_auto_cannot_revive_old_values() {
        let path = temp_dir("global-auto").join(FILE_NAME);
        std::fs::write(&path, "version=2\n").unwrap();
        let mut config = Config::open(Ok(path.clone()));
        config.set_buffer_copy("GPU", Some(false)).unwrap();
        assert_eq!(ready(&config).gpus["GPU"].buffer_copy, Some(false));
        assert!(ready(&config).profiles.is_empty());
        std::fs::write(&path, "version=2\n[global]\nbuffer_copy=true\n[[profile]]\nname='A'\ncopy_queue='graphics'\nbuffer_copy=false\n").unwrap();
        config.set_buffer_copy("GPU", None).unwrap();
        assert_eq!(ready(&config).gpus["GPU"], Advanced::default());
        assert_eq!(ready(&config).advanced.buffer_copy, Some(true));
        assert!(std::fs::read_to_string(path)
            .unwrap()
            .contains("copy_queue='graphics'"));
    }

    #[test]
    fn global_output_ignores_legacy_overrides_and_survives_default_changes() {
        let path = temp_dir("output-route").join(FILE_NAME);
        let text = "version = 2\n[[profile]]\nname = 'Alpha'\n[[profile]]\nname = 'Beta'\noutput_route = 'graphics' # old override\n";
        fs::write(&path, text).unwrap();
        let mut config = Config::open(Ok(path.clone()));
        assert_eq!(ready(&config).advanced.output, Output::Auto);
        config.set_default_profile(&key(1, "Beta"), true).unwrap();
        assert_eq!(ready(&config).advanced.output, Output::Auto);
        for route in [Output::Dmabuf, Output::Graphics, Output::Auto] {
            config.set_output("GPU", route).unwrap();
            let settings = ready(&Config::open(Ok(path.clone())));
            assert_eq!(settings.gpus["GPU"].output, route);
            assert_eq!(settings.advanced.output, Output::Auto);
        }
        let saved = fs::read_to_string(&path).unwrap();
        assert_eq!(saved.matches("output_route").count(), 3, "{saved}");
        assert!(saved.contains("output_route = 'graphics' # old override"));
    }

    #[test]
    fn target_mode_keeps_the_game_limit_without_a_spacing_setting() {
        let path = temp_dir("target-limit").join(FILE_NAME);
        fs::write(&path, "version=2\n[[profile]]\nname='A'\nbase_fps_cap=80\n").unwrap();
        let mut config = Config::open(Ok(path.clone()));
        config
            .set_output_mode(&key(0, "A"), Mode::Fixed(2), 170)
            .unwrap();
        let stored = ready(&Config::open(Ok(path.clone())));
        assert_eq!(stored.profiles[0].target, 170);
        assert_eq!(stored.profiles[0].base_fps_cap, 80);
        assert!(!fs::read_to_string(path)
            .unwrap()
            .contains("steady_real_frames"));
    }

    #[test]
    fn advanced_options_round_trip_and_pacing_reset_keeps_queues() {
        use crate::tuning::Tuning;
        let path = temp_dir("advanced").join(FILE_NAME);
        let mut config = Config::open(Ok(path.clone()));
        config.create_default().unwrap();
        config.add_profile("Second", None).unwrap();
        assert!(!ready(&config).advanced.compatibility);
        let mut custom = Tuning {
            rules: Default::default(),
            cadence_history: 32,
            midpoint_history: 0,
            history: 3,
            headroom: 0,
            late_grace: false,
            early_wake: false,
        };
        for &rule in crate::tuning::Rule::ALL {
            let (_, min, max, default) = rule.spec();
            custom
                .rules
                .set(rule, if default == min { max } else { min });
        }
        config.set_compatibility("GPU", true).unwrap();
        config.set_tuning("GPU", custom).unwrap();
        config.set_output("GPU", Output::Compute).unwrap();
        config.set_copy_queue("GPU", CopyQueue::Encode).unwrap();
        for mode in [Some(false), None, Some(true)] {
            config.set_buffer_copy("GPU", mode).unwrap();
            config.set_isolate_output("GPU", mode.map(|v| !v)).unwrap();
            let saved = ready(&Config::open(Ok(path.clone())));
            assert_eq!(saved.gpus["GPU"].buffer_copy, mode);
            assert_eq!(saved.gpus["GPU"].isolate_output, mode.map(|v| !v));
            assert_eq!(saved.gpus["GPU"].tuning, custom);
            assert_eq!(saved.profiles.len(), 2);
        }
        config.set_tuning("GPU", Tuning::DEFAULT).unwrap();
        let settings = ready(&config);
        let p = &settings.gpus["GPU"];
        assert_eq!(p.tuning, Tuning::DEFAULT);
        assert!(p.compatibility);
        assert_eq!(p.output, Output::Compute);
        assert_eq!(p.copy_queue, CopyQueue::Encode);
        assert_eq!(p.buffer_copy, Some(true));
    }

    #[test]
    fn old_profiles_without_a_copy_setting_keep_direct() {
        let dir = temp_dir("compatibility");
        let path = dir.join(FILE_NAME);
        let text = "version = 2\n[[profile]]\nname = 'Alpha'\n[[profile]]\nname = 'Beta'\noutput_route = 'graphics'\n";
        fs::write(&path, text).expect("write fixture");
        let mut config = Config::open(Ok(path.clone()));
        assert!(!ready(&config).advanced.compatibility);
        for on in [true, false] {
            config
                .set_compatibility("GPU", on)
                .expect("save compatibility");
            let settings = ready(&Config::open(Ok(path.clone())));
            assert_eq!(settings.gpus["GPU"].compatibility, on);
            assert_eq!(settings.advanced.output, Output::Auto);
        }
    }

    #[test]
    fn legacy_default_queue_seeds_shared_settings_on_the_first_edit() {
        let path = temp_dir("transfer-queue").join(FILE_NAME);
        fs::write(
            &path,
            "version=2\n[global]\ndefault_profile='B'\n[[profile]]\nname='A'\n[[profile]]\nname='B'\ncompatibility=true\nnvidia_transfer_queue=true\n",
        )
        .unwrap();
        let mut config = Config::open(Ok(path.clone()));
        assert_eq!(ready(&config).advanced.copy_queue, CopyQueue::Transfer);
        for choice in [
            CopyQueue::Encode,
            CopyQueue::Compute,
            CopyQueue::Transfer,
            CopyQueue::Graphics,
            CopyQueue::Auto,
        ] {
            config.set_copy_queue("GPU", choice).unwrap();
            let settings = ready(&Config::open(Ok(path.clone())));
            assert_eq!(settings.gpus["GPU"].copy_queue, choice);
            assert!(settings.gpus["GPU"].compatibility);
            assert_eq!(settings.gpus["GPU"].output, Output::Auto);
            assert_eq!(settings.advanced.copy_queue, CopyQueue::Transfer);
        }
    }

    #[test]
    fn profile_settings_override_legacy_values_and_stay_independent() {
        let dir = temp_dir("profile-settings");
        let path = dir.join(FILE_NAME);
        let text = "version = 2\n[global]\nallow_fp16 = true\noptical_flow = false\ndll = '/shared/Lossless.dll'\n[[profile]]\nname = 'Alpha'\n[[profile]]\nname = 'Beta'\n";
        fs::write(&path, text).expect("write fixture");
        let mut config = Config::open(Ok(path.clone()));
        let alpha = key(0, "Alpha");
        let beta = ready(&config).profiles[1].clone();
        assert!(beta.allow_fp16 && !beta.optical_flow);
        assert_eq!(beta.dll.as_deref(), Some("/shared/Lossless.dll"));

        config
            .set_allow_fp16(&alpha, false)
            .expect("save precision");
        config.set_optical_flow(&alpha, true).expect("save backend");
        config.set_dll(&alpha, "").expect("clear inherited DLL");
        let settings = ready(&Config::open(Ok(path)));
        assert_eq!(settings.profiles[1], beta);
        let changed = &settings.profiles[0];
        assert!(!changed.allow_fp16 && changed.optical_flow);
        assert!(changed.dll.is_none());
    }

    #[test]
    fn new_profile_uses_factory_values_with_a_custom_default_profile() {
        let mut doc = parse("version = 2\n[global]\ndefault_profile = 'Beta'\ndll = '/shared/Lossless.dll'\nallow_fp16 = true\noptical_flow = false\nreal_present_lead = true\n[[profile]]\nname = 'Alpha'\nmultiplier = 4\n[[profile]]\nname = 'Beta'\nactive_in = ['Beta.exe']\nallow_fp16 = false\nbase_fps_cap = 60\n");
        let existing = read_profiles(&doc);
        let mut expected = read_profiles(&default_document()).remove(0);
        let index = append_profile(&mut doc, "New", None).expect("add profile");
        expected.key = key(index, "New");
        let profiles = read_profiles(&doc);
        assert_eq!(profiles[..index], existing);
        assert_eq!(profiles[index], expected);
        assert!(profiles[index].active_in.is_empty());
        assert!(profiles[index].dll.is_none());
        assert!(!profiles[index].allow_fp16);
        assert_eq!(read_default_profile(&doc), Some("Beta"));

        let index = append_profile(&mut doc, "FP16", Some(&key(0, "Alpha"))).expect("add profile");
        expected.key = key(index, "FP16");
        expected.allow_fp16 = true;
        assert_eq!(read_profiles(&doc)[index], expected);
    }

    #[test]
    fn new_edits_keep_comments_unknown_keys_and_order() {
        let text = "# top comment\nversion = 2\nfuture_root = \"keep\"\n\n[global]\n# fp16 note\nallow_fp16 = true # trailing fp16 note\nfuture_global = 7\n\n[[profile]]\n# profile note\nname = \"Alpha\"\nunknown_profile_key = 42\nperformance_mode = false # trailing performance note\nmultiplier = 3 # trailing note\nactive_in = [\"Game.exe\"]\n";
        let dir = temp_dir("keep-comments");
        let path = dir.join(FILE_NAME);
        fs::write(&path, text).expect("write fixture");
        let mut config = Config::open(Ok(path.clone()));

        config
            .set_allow_fp16(&key(0, "Alpha"), false)
            .expect("fp16 off saves");
        config
            .set_performance_mode(&key(0, "Alpha"), true)
            .expect("performance mode on saves");
        let out = fs::read_to_string(&path).expect("read back");

        assert!(out.contains("# top comment"));
        assert!(out.contains("future_root = \"keep\""));
        assert!(out.contains("# fp16 note"));
        assert!(
            out.contains("allow_fp16 = true # trailing fp16 note")
                && out.contains("allow_fp16 = false"),
            "{out}"
        );
        assert!(out.contains("future_global = 7"));
        assert!(out.contains("# profile note"));
        assert!(out.contains("unknown_profile_key = 42"));
        assert!(
            out.contains("performance_mode = true # trailing performance note"),
            "{out}"
        );
        assert!(out.contains("multiplier = 3 # trailing note"));
        assert!(out.find("[global]") < out.find("[[profile]]"));
        assert!(out.find("name = \"Alpha\"") < out.find("performance_mode = true"));
    }

    #[test]
    fn new_profile_has_the_specified_defaults() {
        let mut doc = default_document();
        let profiles_mut = ensure_profiles(&mut doc).expect("profiles");
        profiles_mut.push(new_profile("Fresh"));
        let fresh = read_profiles(&doc).remove(1);
        assert_eq!(fresh.key.name, "Fresh");
        assert!(fresh.active_in.is_empty());
        assert_eq!(fresh.mode, Mode::Fixed(2));
        assert_eq!(fresh.base_fps_cap, 0);
        assert!((fresh.flow_scale - 0.8).abs() < f64::EPSILON);
        let text = doc.to_string();
        let order = [
            "name",
            "active_in",
            "frame_generation_enabled",
            "multiplier",
            "flow_scale",
            "base_fps_cap",
        ];
        let positions: Vec<usize> = order
            .iter()
            .map(|k| text.find(&format!("{k} =")).expect("key written"))
            .collect();
        assert!(positions.windows(2).all(|pair| pair[0] < pair[1]), "{text}");
    }

    #[test]
    fn default_document_is_version_two_with_one_default_profile() {
        let text = default_document().to_string();
        let doc = parse_document(&text).expect("default document is valid");
        let list = read_profiles(&doc);
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].key.name, "Main profile");
        assert_eq!(read_default_profile(&doc), Some("Main profile"));
        assert!(text.starts_with("version = 2"));
    }

    #[test]
    fn last_profile_cannot_be_deleted() {
        let mut doc = parse(BASE);
        assert_eq!(
            remove_profile_in(&mut doc, &key(0, "Alpha")),
            Err("The last profile cannot be deleted.".to_owned())
        );
        assert_eq!(profiles(&doc).len(), 1);

        let mut doc =
            parse("version = 2\n\n[[profile]]\nname = \"One\"\n\n[[profile]]\nname = \"Two\"\n");
        remove_profile_in(&mut doc, &key(0, "One")).expect("second profile can be removed");
        let remaining = profiles(&doc);
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].key.name, "Two");
    }

    #[test]
    fn stale_profile_keys_are_refused_before_any_change() {
        let mut doc = parse(BASE);
        let stale = key(0, "Wrong");
        assert_eq!(verified_index(&doc, &stale), Err(STALE_PROFILE.to_owned()));
        assert!(rename_profile_in(&mut doc, &stale, "Renamed").is_err());
        assert!(remove_profile_in(&mut doc, &stale).is_err());
        assert_eq!(profiles(&doc)[0].key.name, "Alpha", "document is unchanged");
    }

    #[test]
    fn rename_and_add_refuse_duplicate_names() {
        let mut doc =
            parse("version = 2\n\n[[profile]]\nname = \"One\"\n\n[[profile]]\nname = \"Two\"\n");
        assert_eq!(
            rename_profile_in(&mut doc, &key(0, "One"), "Two"),
            Err(taken("Two"))
        );
        rename_profile_in(&mut doc, &key(0, "One"), "One")
            .expect("keeping the same name is allowed");
        rename_profile_in(&mut doc, &key(1, "Two"), "Three").expect("unique rename succeeds");
        assert_eq!(append_profile(&mut doc, "One", None), Err(taken("One")));
        assert_eq!(append_profile(&mut doc, "Four", None), Ok(2));
        let names: Vec<String> = profiles(&doc).into_iter().map(|p| p.key.name).collect();
        assert_eq!(names, ["One", "Three", "Four"]);
    }

    #[test]
    fn unsupported_or_malformed_roots_are_rejected() {
        assert!(parse_document("version = 1\n").is_err());
        assert!(parse_document("[[profile]]\nname = \"x\"\n").is_err());
        assert!(parse_document("version = 2\nprofile = [1, 2]\n").is_err());
        assert!(parse_document("version = 2\nglobal = 5\n").is_err());
        assert!(parse_document("version = 2\n").is_ok());
    }

    #[test]
    fn flow_scale_reads_integers_and_floats() {
        let doc = parse("version = 2\n\n[[profile]]\nname = \"Whole\"\nflow_scale = 1\n");
        assert!((profiles(&doc).remove(0).flow_scale - 1.0).abs() < f64::EPSILON);
    }

    #[test]
    fn resolve_path_prefers_the_override_then_xdg_then_home() {
        let env = |pairs: &[(&str, &str)]| {
            let map: HashMap<String, OsString> = pairs
                .iter()
                .map(|(k, v)| ((*k).to_owned(), OsString::from(v)))
                .collect();
            move |key: &str| map.get(key).cloned()
        };
        assert_eq!(
            resolve_path(env(&[("FGVK_CONFIG", "/x/y.toml"), ("HOME", "/h")])),
            Ok(PathBuf::from("/x/y.toml"))
        );
        assert_eq!(
            resolve_path(env(&[("XDG_CONFIG_HOME", "/xdg"), ("HOME", "/h")])),
            Ok(PathBuf::from("/xdg/framegen-vulkan/conf.toml"))
        );
        assert_eq!(
            resolve_path(env(&[("XDG_CONFIG_HOME", "relative"), ("HOME", "/h")])),
            Ok(PathBuf::from("/h/.config/framegen-vulkan/conf.toml"))
        );
        assert!(resolve_path(env(&[])).is_err());
    }

    #[test]
    fn default_profile_tracks_rename_and_delete() {
        let dir = temp_dir("default-profile");
        let path = dir.join(FILE_NAME);
        fs::write(&path, BASE).expect("write fixture");
        let mut config = Config::open(Ok(path.clone()));
        let alpha = key(0, "Alpha");
        let beta = config
            .add_profile("Beta", None)
            .expect("add second profile");

        config
            .set_default_profile(&alpha, true)
            .expect("select Alpha");
        config
            .set_default_profile(&beta, true)
            .expect("select Beta");
        assert!(config.set_default_profile(&alpha, false).is_err());
        config
            .rename_profile(&beta, "Renamed")
            .expect("rename Beta");
        assert_eq!(
            read_default_profile(&parse_document(&fs::read_to_string(&path).unwrap()).unwrap()),
            Some("Renamed")
        );

        let renamed = key(beta.index, "Renamed");
        assert!(config.set_default_profile(&renamed, false).is_err());
        assert!(
            matches!(config.view(), ConfigView::Ready(settings) if settings.default_profile.as_deref() == Some("Renamed"))
        );
        config
            .set_default_profile(&renamed, true)
            .expect("restore default");
        assert_eq!(
            config.delete_profile(&renamed),
            Err(DEFAULT_PROFILE_DELETE.to_owned())
        );
        config
            .set_default_profile(&alpha, true)
            .expect("move default to Alpha");
        config
            .delete_profile(&renamed)
            .expect("delete former default");
        assert!(
            matches!(config.view(), ConfigView::Ready(settings) if settings.default_profile.as_deref() == Some("Alpha"))
        );
    }

    #[test]
    fn refuses_bad_renderer_numbers_and_stale_game_edits() {
        for setting in [
            "multiplier=6",
            "flow_scale=0.01",
            "target_output_fps=20",
            "base_fps_cap='60'",
            "pacing='auto'",
        ] {
            assert!(parse_document(&format!("version=2\n[[profile]]\n{setting}")).is_err());
        }
        let dir = temp_dir("games");
        let path = dir.join("conf.toml");
        fs::write(&path, BASE).unwrap();
        let mut config = Config::open(Ok(path.clone()));
        let snapshot = ready(&config);
        let external = BASE.replace("Game.exe", "Other.exe");
        fs::write(&path, &external).unwrap();
        assert!(config.set_active_in(&snapshot.profiles[0], &[]).is_err());
        assert_eq!(fs::read_to_string(path).unwrap(), external);
    }

    #[test]
    fn atomic_save_preserves_existing_temporary_links() {
        let dir = temp_dir("links");
        let other = dir.join("other");
        fs::write(&other, "preserve").unwrap();
        std::os::unix::fs::symlink(&other, dir.join("conf.toml.tmp")).unwrap();
        write_atomically(&dir.join("conf.toml"), BASE).unwrap();
        assert!(dir.join("conf.toml.tmp").is_symlink());
        assert_eq!(fs::read_to_string(other).unwrap(), "preserve");
    }

    #[test]
    fn atomic_save_leaves_no_tmp_file_behind() {
        let dir = temp_dir("atomic");
        let path = dir.join(FILE_NAME);
        fs::write(&path, BASE).expect("write fixture");

        let mut config = Config::open(Ok(path.clone()));
        config
            .set_output_mode(&key(0, "Alpha"), Mode::Fixed(5), 0)
            .expect("save succeeds");

        let saved = fs::read_to_string(&path).expect("read back");
        assert!(saved.contains("multiplier = 5"));
        assert!(!dir.join("conf.toml.tmp").exists(), "no .tmp left behind");
    }

    #[test]
    fn failed_save_leaves_no_tmp_file_behind() {
        let dir = temp_dir("failed-save");
        // A folder with something in it cannot be replaced by a file.
        let target = dir.join(FILE_NAME);
        fs::create_dir(&target).expect("write fixture");
        fs::write(target.join("kept"), "mine").expect("write fixture");
        assert!(replace_file(&target, BASE).is_err());
        let left: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(left.as_slice(), std::slice::from_ref(&target));
        assert_eq!(fs::read_to_string(target.join("kept")).unwrap(), "mine");
    }

    #[test]
    fn unparseable_file_is_never_overwritten() {
        let dir = temp_dir("invalid");
        let path = dir.join(FILE_NAME);
        let broken = "version = 2\n[[profile]\nname = \"oops\"\n";
        fs::write(&path, broken).expect("write fixture");

        let mut config = Config::open(Ok(path.clone()));
        assert!(matches!(config.view(), ConfigView::Invalid(_)));
        assert!(config
            .set_output_mode(&key(0, "oops"), Mode::Fixed(3), 0)
            .is_err());
        assert!(
            config.create_default().is_err(),
            "create refuses to replace a file"
        );
        assert!(config.set_dll(&key(0, "Alpha"), "C:/x.dll").is_err());
        assert!(config.set_allow_fp16(&key(0, "Alpha"), false).is_err());
        assert!(config.set_performance_mode(&key(0, "oops"), true).is_err());

        assert_eq!(fs::read_to_string(&path).expect("read back"), broken);
        assert!(!dir.join("conf.toml.tmp").exists());
    }

    #[test]
    fn missing_file_is_created_with_the_default_profile() {
        let dir = temp_dir("create");
        let path = dir.join("nested").join(FILE_NAME);
        let mut config = Config::open(Ok(path.clone()));
        assert!(matches!(config.view(), ConfigView::Missing(_)));
        config.create_default().expect("create succeeds");
        match config.view() {
            ConfigView::Ready(settings) => {
                assert_eq!(settings.profiles[0].key.name, "Main profile");
                assert_eq!(settings.default_profile.as_deref(), Some("Main profile"));
            }
            other => panic!("expected ready view, got {other:?}"),
        }
    }

    #[test]
    fn ensure_default_profile_repairs_a_missing_default() {
        let dir = temp_dir("ensure-default");
        let path = dir.join(FILE_NAME);
        fs::write(&path, BASE).expect("write fixture");
        let mut config = Config::open(Ok(path.clone()));
        config.ensure_default_profile().expect("repair succeeds");
        assert!(
            matches!(config.view(), ConfigView::Ready(settings) if settings.default_profile.as_deref() == Some("Alpha"))
        );
        config
            .ensure_default_profile()
            .expect("repair is idempotent");
        assert!(
            matches!(config.view(), ConfigView::Ready(settings) if settings.default_profile.as_deref() == Some("Alpha"))
        );
    }
}
