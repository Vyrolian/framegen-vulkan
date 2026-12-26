// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! The kernel calls behind [`Files`]. Every folder is held open, every name is
//! a single component, and `openat2` refuses mounts and links on its own.

use std::ffi::{CStr, CString, OsStr};
use std::fs::File;
use std::io::{Error, Read, Write};
use std::mem::{size_of, zeroed};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

use crate::rules::{Facts, Files, Stop, empty};

/// Written into each new folder. It names the folder it was written for, so a
/// copy of it in another folder is worth nothing.
const RECORD: &CStr = c".own-folder";
const NEEDED: u32 =
    libc::STATX_TYPE | libc::STATX_INO | libc::STATX_UID | libc::STATX_BTIME | libc::STATX_MNT_ID;

struct Kernel {
    /// The private folder. It holds one entry at a time.
    private: Open,
    /// What was being looked at, for the message after a refusal.
    last: (PathBuf, String),
}

const ENTRY: &CStr = c"entry";

struct Open {
    file: OwnedFd,
    path: PathBuf,
}

fn facts(folder: &OwnedFd, name: &CStr, flags: i32) -> Result<Facts, Error> {
    // SAFETY: an all-zero statx is valid, and the kernel fills it in.
    let mut found: libc::statx = unsafe { zeroed() };
    let flags =
        flags | libc::AT_SYMLINK_NOFOLLOW | libc::AT_NO_AUTOMOUNT | libc::AT_STATX_FORCE_SYNC;
    // SAFETY: the descriptor is open, the name ends with zero, and `found` is
    // large enough.
    let done = unsafe { libc::statx(folder.as_raw_fd(), name.as_ptr(), flags, NEEDED, &mut found) };
    if done != 0 {
        return Err(Error::last_os_error());
    }
    if found.stx_mask & NEEDED != NEEDED {
        return Err(Error::other(
            "this file system does not tell when a file was born",
        ));
    }
    Ok(Facts {
        folder: u32::from(found.stx_mode) & libc::S_IFMT == libc::S_IFDIR,
        mount: found.stx_mnt_id,
        device: u64::from(found.stx_dev_major) << 32 | u64::from(found.stx_dev_minor),
        inode: found.stx_ino,
        owner: found.stx_uid,
        born: i128::from(found.stx_btime.tv_sec) * 1_000_000_000
            + i128::from(found.stx_btime.tv_nsec),
    })
}

/// Opens one name below a folder, on the same mount and without links.
fn open_below(folder: &OwnedFd, name: &CStr, flags: i32) -> Result<OwnedFd, Error> {
    // SAFETY: an all-zero open_how is valid.
    let mut how: libc::open_how = unsafe { zeroed() };
    how.flags = (flags | libc::O_NOFOLLOW | libc::O_CLOEXEC) as u64;
    how.resolve = libc::RESOLVE_BENEATH
        | libc::RESOLVE_NO_SYMLINKS
        | libc::RESOLVE_NO_MAGICLINKS
        | libc::RESOLVE_NO_XDEV;
    // SAFETY: the descriptor is open, the name ends with zero, and the size is
    // that of `how`.
    let file = unsafe {
        libc::syscall(
            libc::SYS_openat2,
            folder.as_raw_fd(),
            name.as_ptr(),
            &how,
            size_of::<libc::open_how>(),
        )
    };
    if file < 0 {
        return Err(Error::last_os_error());
    }
    // SAFETY: the kernel just returned this descriptor, and nobody else has it.
    Ok(unsafe { OwnedFd::from_raw_fd(file as i32) })
}

fn delete(folder: &OwnedFd, name: &CStr, flags: i32) -> Result<(), Error> {
    // SAFETY: the descriptor is open and the name ends with zero.
    match unsafe { libc::unlinkat(folder.as_raw_fd(), name.as_ptr(), flags) } {
        0 => Ok(()),
        _ => Err(Error::last_os_error()),
    }
}

/// Moves an entry within the file system. Never replaces anything.
fn rename(from: &OwnedFd, name: &CStr, to: &OwnedFd, new: &CStr) -> Result<(), Error> {
    // SAFETY: both descriptors are open and both names end with zero.
    match unsafe {
        libc::renameat2(
            from.as_raw_fd(),
            name.as_ptr(),
            to.as_raw_fd(),
            new.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    } {
        0 => Ok(()),
        _ => Err(Error::last_os_error()),
    }
}

/// A single component: not empty, not `.` or `..`, and without a slash.
fn single(name: &[u8]) -> bool {
    !name.is_empty() && name != b"." && name != b".." && !name.contains(&b'/')
}

impl Kernel {
    fn note<T>(&mut self, folder: &Open, name: &CStr, result: Result<T, Error>) -> Result<T, Stop> {
        let path = folder.path.join(OsStr::from_bytes(name.to_bytes()));
        result.map_err(|error| {
            self.last = (path, error.to_string());
            Stop::System
        })
    }
}

impl Files for Kernel {
    type Folder = Open;
    type Name = CString;
    type Taken = ();

    fn facts_of(&mut self, folder: &Open) -> Result<Facts, Stop> {
        let result = facts(&folder.file, c"", libc::AT_EMPTY_PATH);
        self.note(folder, c"", result)
    }

    fn names(&mut self, folder: &Open) -> Result<Vec<CString>, Stop> {
        let read = || -> Result<Vec<CString>, Error> {
            // The magic link leads to the open folder itself, not to a path.
            let mut names = Vec::new();
            for entry in std::fs::read_dir(format!("/proc/self/fd/{}", folder.file.as_raw_fd()))? {
                let name = entry?.file_name().into_vec();
                if !single(&name) {
                    return Err(Error::other("a name that is not a single component"));
                }
                names.push(CString::new(name)?);
            }
            Ok(names)
        };
        let result = read();
        self.note(folder, c"", result)
    }

    fn facts(&mut self, folder: &Open, name: &CString) -> Result<Facts, Stop> {
        let result = facts(&folder.file, name, 0);
        let found = self.note(folder, name, result)?;
        let path = folder.path.join(OsStr::from_bytes(name.to_bytes()));
        self.last = (path, String::new());
        Ok(found)
    }

    fn open(&mut self, folder: &Open, name: &CString) -> Result<Open, Stop> {
        let result = open_below(&folder.file, name, libc::O_RDONLY | libc::O_DIRECTORY);
        let file = self.note(folder, name, result)?;
        let path = folder.path.join(OsStr::from_bytes(name.to_bytes()));
        Ok(Open { file, path })
    }

    fn take(&mut self, folder: &Open, name: &CString) -> Result<(), Stop> {
        let result = rename(&folder.file, name, &self.private.file, ENTRY);
        self.note(folder, name, result)
    }

    fn facts_of_taken(&mut self, (): &()) -> Result<Facts, Stop> {
        facts(&self.private.file, ENTRY, 0).map_err(|_| Stop::System)
    }

    fn put_back(&mut self, (): (), folder: &Open, name: &CString) -> Result<(), Stop> {
        let result = rename(&self.private.file, ENTRY, &folder.file, name).map_err(|error| {
            let kept = self.private.path.join("entry");
            Error::other(format!("now kept at {}: {error}", kept.display()))
        });
        self.note(folder, name, result)
    }

    fn delete(&mut self, (): (), folder: bool) -> Result<(), Stop> {
        let flags = if folder { libc::AT_REMOVEDIR } else { 0 };
        delete(&self.private.file, ENTRY, flags).map_err(|error| {
            let kept = self.private.path.join("entry");
            self.last = (kept, format!("could not be deleted: {error}"));
            Stop::System
        })
    }
}

/// Opens the parent of a path and splits off the last name. The path has to be
/// complete, and no part of it may be a link.
fn parent_and_name(path: &OsStr) -> Result<(Open, CString), String> {
    let bytes = path.as_bytes();
    let cut = bytes
        .iter()
        .rposition(|byte| *byte == b'/')
        .ok_or("the path has to start with /")?;
    let (parent, name) = (&bytes[..cut], &bytes[cut + 1..]);
    if bytes[0] != b'/' || !single(name) {
        return Err(format!(
            "not a complete path of a folder: {}",
            path.display()
        ));
    }
    Ok((
        open_path(OsStr::from_bytes(parent))?,
        CString::new(name).map_err(|e| e.to_string())?,
    ))
}

fn open_path(path: &OsStr) -> Result<Open, String> {
    let shown = Path::new(path).display();
    let root = File::open("/").map_err(|error| error.to_string())?;
    let mut open = Open {
        file: root.into(),
        path: PathBuf::from("/"),
    };
    for part in path
        .as_bytes()
        .split(|byte| *byte == b'/')
        .filter(|part| !part.is_empty())
    {
        if !single(part) {
            return Err(format!("the path may not contain . or ..: {shown}"));
        }
        let name = CString::new(part).map_err(|error| error.to_string())?;
        // Mounts above the work folder are normal, links are not.
        // SAFETY: the descriptor is open and the name ends with zero.
        let file = unsafe {
            libc::openat(
                open.file.as_raw_fd(),
                name.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if file < 0 {
            return Err(format!("{shown}: {}", Error::last_os_error()));
        }
        // SAFETY: the kernel just returned this descriptor.
        open.file = unsafe { OwnedFd::from_raw_fd(file) };
        open.path.push(OsStr::from_bytes(part));
    }
    Ok(open)
}

fn record_of(work: &Facts) -> String {
    format!("own-folder 1 {} {} {}\n", work.inode, work.owner, work.born)
}

/// Makes a new folder with a name that nobody can guess.
fn new_folder(parent: &Open, name: &[u8]) -> Result<(Open, CString), Error> {
    let mut random = [0_u8; 8];
    File::open("/dev/urandom")?.read_exact(&mut random)?;
    let mut full = name.to_vec();
    full.extend_from_slice(format!(".{:016x}", u64::from_ne_bytes(random)).as_bytes());
    let full = CString::new(full)?;
    // SAFETY: the descriptor is open and the name ends with zero.
    if unsafe { libc::mkdirat(parent.file.as_raw_fd(), full.as_ptr(), 0o700) } != 0 {
        return Err(Error::last_os_error());
    }
    let file = open_below(&parent.file, &full, libc::O_RDONLY | libc::O_DIRECTORY)?;
    let path = parent.path.join(OsStr::from_bytes(full.to_bytes()));
    Ok((Open { file, path }, full))
}

pub fn make(parent: &OsStr, name: &OsStr) -> Result<(), String> {
    let text = |error: Error| error.to_string();
    if !single(name.as_bytes()) || parent.as_bytes().first() != Some(&b'/') {
        return Err("make needs the complete path of a folder and a single name".into());
    }
    let (folder, _) = new_folder(&open_path(parent)?, name.as_bytes()).map_err(text)?;
    let work = facts(&folder.file, c"", libc::AT_EMPTY_PATH).map_err(text)?;
    // SAFETY: the descriptor is open and the name ends with zero.
    let record = unsafe {
        libc::openat(
            folder.file.as_raw_fd(),
            RECORD.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o600,
        )
    };
    if record < 0 {
        return Err(text(Error::last_os_error()));
    }
    // SAFETY: the kernel just returned this descriptor.
    let mut record = File::from(unsafe { OwnedFd::from_raw_fd(record) });
    record
        .write_all(record_of(&work).as_bytes())
        .map_err(text)?;
    let mut line = folder.path.into_os_string().into_vec();
    line.push(b'\n');
    std::io::stdout().write_all(&line).map_err(text)
}

// Age alone cannot tell whether a newer file was moved in from elsewhere.
// Only empty work trees on a disposable sandbox mount. Refuse bind mounts
// of subdirectories, private mounts below a host home and host /tmp.
fn scratch(mount: u64) -> bool {
    if std::env::var_os("FGVK_IN_SANDBOX").as_deref() != Some(OsStr::new("1")) {
        return false;
    }
    let Ok(mounts) = std::fs::read_to_string("/proc/self/mountinfo") else {
        return false;
    };
    let mut isolated_root = false;
    let mut disposable = false;
    for line in mounts.lines() {
        let Some((before, after)) = line.split_once(" - ") else {
            return false;
        };
        let mut fields = before.split_ascii_whitespace();
        let id = fields.next().and_then(|v| v.parse::<u64>().ok());
        let root = fields.nth(2);
        let point = fields.next();
        // Bubblewrap pivots into the newroot directory of its own tmpfs.
        isolated_root |=
            point == Some("/") && root == Some("/newroot") && after.starts_with("tmpfs ");
        if root == Some("/") && after.starts_with("tmpfs ") {
            disposable |= id == Some(mount) && matches!(point, Some("/tmp" | "/repo" | "/work"));
        }
    }
    isolated_root && disposable
}

pub fn remove(path: &OsStr) -> Result<(), String> {
    let shown = Path::new(path).display();
    let text = |error: Error| format!("{shown}: {error}");
    // SAFETY: these two calls only read numbers.
    let (user, real) = unsafe { (libc::geteuid(), libc::getuid()) };
    if user == 0 || real == 0 {
        return Err("does not run as root".into());
    }
    let (parent, name) = parent_and_name(path)?;
    let file = open_below(&parent.file, &name, libc::O_RDONLY | libc::O_DIRECTORY).map_err(text)?;
    let folder = Open {
        file,
        path: PathBuf::from(path),
    };
    let work = facts(&folder.file, c"", libc::AT_EMPTY_PATH).map_err(text)?;
    if !scratch(work.mount) {
        return Err(format!(
            "{shown}: outside disposable sandbox storage, nothing deleted"
        ));
    }
    let mut record = String::new();
    let read = open_below(&folder.file, RECORD, libc::O_RDONLY | libc::O_NONBLOCK)
        .and_then(|file| File::from(file).take(200).read_to_string(&mut record));
    if read.is_err() || record != record_of(&work) || work.owner != user {
        return Err(format!("{shown}: not made by own-folder, nothing deleted"));
    }
    let (private, private_name) = new_folder(&parent, b".own-folder-private").map_err(text)?;
    let mut kernel = Kernel {
        private,
        last: Default::default(),
    };
    let result = empty(&mut kernel, &folder, &work).map_err(|stop| {
        let (at, why) = &kernel.last;
        format!("{shown}: stopped at {} ({stop:?}) {why}", at.display())
    });
    // Both calls only ever delete an empty folder.
    let private = delete(&parent.file, &private_name, libc::AT_REMOVEDIR).map_err(text);
    result?;
    private?;
    if facts(&parent.file, &name, 0).map_err(text)? != work {
        return Err(format!("{shown}: changed, left as an empty folder"));
    }
    delete(&parent.file, &name, libc::AT_REMOVEDIR).map_err(text)
}
