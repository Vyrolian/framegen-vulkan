// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! The private folder that the settings window reads. Steam Linux Runtime can
//! mount its own XDG_RUNTIME_DIR, so prefer the shared tmpfs. Every path is
//! opened relative to a verified directory and never through a link.
use super::now;
use std::{
    ffi::{CStr, CString},
    fs::File,
    io::Write,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::{ffi::OsStrExt, fs::MetadataExt},
    },
    path::Path,
    sync::Mutex,
    time::{Duration, SystemTime},
};

const DIRECTORY: i32 = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_NOFOLLOW;
/// A live writer replaces its file every second.
const ABANDONED: Duration = Duration::from_secs(60);

pub(super) struct Folder {
    directory: File,
    name: CString,
    temporary: CString,
}

/// A game can create devices just to check their capabilities. Report a
/// mismatch only while the wrong device actually owns a swapchain.
pub(in crate::layer) struct Mismatch {
    message: String,
    state: Mutex<(usize, Option<Marker>)>,
}

struct Marker {
    _owner: Folder,
    _lock: File,
}

impl Mismatch {
    pub(in crate::layer) fn new(profile: u64, required: &str, actual: &str) -> Self {
        let line = |name: &str| {
            name.chars()
                .filter(|c| !c.is_control())
                .take(256)
                .collect::<String>()
        };
        Self {
            message: format!(
                "fgvk-gpu-mismatch-v1 {profile}\n{}\n{}\n",
                line(actual),
                line(required)
            ),
            state: Mutex::default(),
        }
    }

    pub(in crate::layer) fn opened(&self) {
        self.opened_in(|| Folder::named("gpu"));
    }

    fn opened_in(&self, location: impl FnOnce() -> Option<Folder>) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.0 += 1;
        if state.1.is_none() {
            state.1 = location().and_then(|folder| self.publish(folder));
        }
    }

    pub(in crate::layer) fn closed(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.0 = state.0.saturating_sub(1);
        if state.0 == 0 {
            state.1 = None;
        }
    }

    // Holding a lock avoids both a heartbeat thread and stale warnings
    // after a crash. Publish only after the record is complete.
    fn publish(&self, folder: Folder) -> Option<Marker> {
        let file = folder.write(self.message.as_bytes(), true)?;
        Some(Marker {
            _owner: folder,
            _lock: file,
        })
    }
}

fn at(directory: Option<&File>, name: &CStr, flags: i32) -> Option<File> {
    let parent = directory.map_or(libc::AT_FDCWD, |d| d.as_raw_fd());
    // SAFETY: the name is terminated and the result is a new descriptor.
    let fd = unsafe { libc::openat(parent, name.as_ptr(), flags, 0o600) };
    // SAFETY: a nonnegative result is owned by this call alone.
    (fd >= 0).then(|| File::from(unsafe { OwnedFd::from_raw_fd(fd) }))
}

fn private(directory: &File, uid: u32) -> bool {
    directory
        .metadata()
        .is_ok_and(|m| m.uid() == uid && m.mode() & 0o077 == 0)
}

fn child(parent: &Path, name: &str, uid: u32, shared: bool) -> Option<File> {
    let parent = at(
        None,
        &CString::new(parent.as_os_str().as_bytes()).ok()?,
        DIRECTORY,
    )?;
    let trusted = if shared {
        // Others cannot rename or remove entries of a sticky directory.
        parent.metadata().ok()?.mode() & libc::S_ISVTX != 0
    } else {
        private(&parent, uid)
    };
    if !trusted {
        return None;
    }
    let name = CString::new(name).ok()?;
    // SAFETY: a terminated name below a verified directory. An existing entry
    // is checked after opening.
    unsafe { libc::mkdirat(parent.as_raw_fd(), name.as_ptr(), 0o700) };
    at(Some(&parent), &name, DIRECTORY).filter(|d| private(d, uid))
}

impl Folder {
    pub(super) fn open() -> Option<Self> {
        Self::named("snapshot")
    }

    fn named(suffix: &str) -> Option<Self> {
        // SAFETY: geteuid takes no arguments.
        let uid = unsafe { libc::geteuid() };
        let prefix = format!("fgvk-live-{uid}");
        let directory = child(Path::new("/dev/shm"), &prefix, uid, true).or_else(|| {
            let runtime = std::env::var_os("XDG_RUNTIME_DIR")
                .filter(|v| Path::new(v).is_absolute())
                .unwrap_or_else(|| format!("/run/user/{uid}").into());
            child(Path::new(&runtime), "fgvk-live", uid, false)
        })?;
        Self::in_directory(directory, &prefix, suffix)
    }

    fn in_directory(directory: File, prefix: &str, suffix: &str) -> Option<Self> {
        let name = format!("{prefix}-{}-{}.{suffix}", std::process::id(), now());
        let folder = Self {
            directory,
            temporary: CString::new(format!("{name}.new")).ok()?,
            name: CString::new(name).ok()?,
        };
        folder.sweep(prefix, suffix);
        Some(folder)
    }

    /// Remove snapshots that a killed game left in memory.
    fn sweep(&self, prefix: &str, suffix: &str) {
        let path = format!("/proc/self/fd/{}", self.directory.as_raw_fd());
        let ending = format!(".{suffix}");
        let prefix = format!("{prefix}-");
        for entry in std::fs::read_dir(path).into_iter().flatten().flatten() {
            let name = entry.file_name();
            let ours = name.to_str().is_some_and(|n| {
                n.strip_suffix(".new")
                    .unwrap_or(n)
                    .strip_suffix(&ending)
                    .and_then(|n| n.strip_prefix(&prefix))
                    .and_then(|n| n.split_once('-'))
                    .is_some_and(|(pid, time)| {
                        pid.parse::<u32>().is_ok() && time.parse::<u64>().is_ok()
                    })
            });
            let old = entry.metadata().and_then(|m| m.modified()).is_ok_and(|at| {
                SystemTime::now()
                    .duration_since(at)
                    .is_ok_and(|age| age > ABANDONED)
            });
            if let (true, Ok(name)) = (ours && old, CString::new(name.as_bytes())) {
                if suffix == "gpu" {
                    let Some(marker) = at(
                        Some(&self.directory),
                        &name,
                        libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
                    ) else {
                        continue;
                    };
                    if marker.try_lock().is_err() {
                        continue;
                    }
                }
                self.unlink(&name);
            }
        }
    }

    fn unlink(&self, name: &CStr) {
        // SAFETY: a terminated name below this private directory.
        unsafe { libc::unlinkat(self.directory.as_raw_fd(), name.as_ptr(), 0) };
    }

    /// Publish a complete snapshot. A reader never sees a partial one.
    pub(super) fn replace(&self, text: &[u8]) {
        let _ = self.write(text, false);
    }

    fn write(&self, text: &[u8], lock: bool) -> Option<File> {
        let flags =
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_CLOEXEC | libc::O_NOFOLLOW;
        let mut file = at(Some(&self.directory), &self.temporary, flags)?;
        let fd = self.directory.as_raw_fd();
        let written = (!lock || file.try_lock().is_ok()) && file.write_all(text).is_ok();
        if written
            // SAFETY: both names are terminated and below this private directory.
            && unsafe { libc::renameat(fd, self.temporary.as_ptr(), fd, self.name.as_ptr()) } == 0
        {
            Some(file)
        } else {
            self.unlink(&self.temporary);
            None
        }
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        self.unlink(&self.name);
    }
}

#[test]
fn a_mismatch_lasts_until_the_last_swapchain_closes() {
    let dir = std::env::temp_dir().join(format!("fgvk-marker-{}-{}", std::process::id(), now()));
    std::fs::create_dir(&dir).unwrap();
    let warning = Mismatch::new(42, "Discrete GPU", "Integrated GPU");
    assert!(warning.state.lock().unwrap().1.is_none());
    warning.opened_in(|| Folder::in_directory(File::open(&dir).unwrap(), "fgvk-live-1", "gpu"));
    warning.opened_in(|| panic!("resizing must keep the existing marker"));
    warning.closed();
    let path = {
        let state = warning.state.lock().unwrap();
        let folder = &state.1.as_ref().unwrap()._owner;
        dir.join(folder.name.to_str().unwrap())
    };
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "fgvk-gpu-mismatch-v1 42\nIntegrated GPU\nDiscrete GPU\n"
    );
    let reader = File::open(&path).unwrap();
    assert!(matches!(
        reader.try_lock_shared(),
        Err(std::fs::TryLockError::WouldBlock)
    ));
    warning.closed();
    assert!(!path.exists());
    assert!(reader.try_lock_shared().is_ok());
}
