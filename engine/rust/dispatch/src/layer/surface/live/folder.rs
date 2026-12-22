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
        // SAFETY: geteuid takes no arguments.
        let uid = unsafe { libc::geteuid() };
        let prefix = format!("fgvk-live-{uid}");
        let directory = child(Path::new("/dev/shm"), &prefix, uid, true).or_else(|| {
            let runtime = std::env::var_os("XDG_RUNTIME_DIR")
                .filter(|v| Path::new(v).is_absolute())
                .unwrap_or_else(|| format!("/run/user/{uid}").into());
            child(Path::new(&runtime), "fgvk-live", uid, false)
        })?;
        let name = format!("{prefix}-{}-{}.snapshot", std::process::id(), now());
        let folder = Self {
            directory,
            temporary: CString::new(format!("{name}.new")).ok()?,
            name: CString::new(name).ok()?,
        };
        folder.sweep(&prefix);
        Some(folder)
    }

    /// Remove snapshots that a killed game left in memory.
    fn sweep(&self, prefix: &str) {
        let path = format!("/proc/self/fd/{}", self.directory.as_raw_fd());
        for entry in std::fs::read_dir(path).into_iter().flatten().flatten() {
            let name = entry.file_name();
            let ours = name
                .to_str()
                .is_some_and(|n| n.starts_with(prefix) && n.contains(".snapshot"));
            let old = entry.metadata().and_then(|m| m.modified()).is_ok_and(|at| {
                SystemTime::now()
                    .duration_since(at)
                    .is_ok_and(|age| age > ABANDONED)
            });
            if let (true, Ok(name)) = (ours && old, CString::new(name.as_bytes())) {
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
        let flags =
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_CLOEXEC | libc::O_NOFOLLOW;
        let Some(mut file) = at(Some(&self.directory), &self.temporary, flags) else {
            return;
        };
        let written = file.write_all(text).is_ok();
        drop(file);
        let fd = self.directory.as_raw_fd();
        // SAFETY: both names are terminated and below this private directory.
        let renamed = written
            && unsafe { libc::renameat(fd, self.temporary.as_ptr(), fd, self.name.as_ptr()) } == 0;
        if !renamed {
            self.unlink(&self.temporary);
        }
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        self.unlink(&self.name);
    }
}
