// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! DRM synchronization objects of one render node, through the kernel's own
//! interface in drm.h. Every structure here has the same layout in 32 and 64
//! bits.
use std::{
    fs::{File, OpenOptions},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt},
    },
    sync::Arc,
};

const WAIT_ALL: u32 = 1;
const WAIT_FOR_SUBMIT: u32 = 2;
const IMPORT_SYNC_FILE: u32 = 1;

#[repr(C)]
#[derive(Default)]
struct Pair {
    handle: u32,
    flags: u32,
}

#[repr(C)]
#[derive(Default)]
struct Export {
    handle: u32,
    flags: u32,
    fd: i32,
    pad: u32,
    point: u64,
}

#[repr(C)]
#[derive(Default)]
struct Transfer {
    source: u32,
    destination: u32,
    source_point: u64,
    destination_point: u64,
    flags: u32,
    pad: u32,
}

#[repr(C)]
#[derive(Default)]
struct Wait {
    handles: u64,
    points: u64,
    timeout_ns: i64,
    count: u32,
    flags: u32,
    first: u32,
    pad: u32,
    deadline_ns: u64,
}

#[repr(C)]
#[derive(Default)]
struct Signal {
    handles: u64,
    points: u64,
    count: u32,
    flags: u32,
}

pub(super) struct Node(File);

impl Node {
    /// Open the render node with this device number and check its identity.
    pub fn open((major, minor): (u32, u32)) -> Option<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_CLOEXEC)
            .open(format!("/dev/dri/renderD{minor}"))
            .ok()?;
        let data = file.metadata().ok()?;
        (data.file_type().is_char_device() && data.rdev() == libc::makedev(major, minor))
            .then_some(Self(file))
    }

    fn call<T>(&self, number: u8, argument: &mut T) -> std::io::Result<()> {
        // _IOWR('d', number, T)
        let request = (3u32 << 30)
            | ((size_of::<T>() as u32) << 16)
            | (u32::from(b'd') << 8)
            | u32::from(number);
        loop {
            // SAFETY: the number and structure come from the same drm.h
            // command. Pointers inside it stay live for this call.
            let result = unsafe {
                libc::ioctl(
                    self.0.as_raw_fd(),
                    request as _,
                    std::ptr::from_mut(argument),
                )
            };
            if result == 0 {
                return Ok(());
            }
            let error = std::io::Error::last_os_error();
            if !matches!(error.raw_os_error(), Some(libc::EINTR | libc::EAGAIN)) {
                return Err(error);
            }
        }
    }
}

/// A binary object or a timeline. The kernel does not distinguish them.
pub(super) struct Object {
    node: Arc<Node>,
    handle: u32,
}

impl Object {
    pub fn new(node: &Arc<Node>) -> Option<Self> {
        let mut create = Pair::default();
        node.call(0xbf, &mut create).ok()?;
        Some(Self {
            node: node.clone(),
            handle: create.handle,
        })
    }

    pub fn export(&self) -> Option<OwnedFd> {
        let mut export = Export {
            handle: self.handle,
            fd: -1,
            ..Default::default()
        };
        self.node.call(0xc1, &mut export).ok()?;
        // SAFETY: a successful export returns a new descriptor.
        (export.fd >= 0).then(|| unsafe { OwnedFd::from_raw_fd(export.fd) })
    }

    /// Replace the binary payload with a sync file. The kernel keeps its own
    /// reference to the fence.
    pub fn import(&self, file: &OwnedFd) -> bool {
        let mut import = Export {
            handle: self.handle,
            flags: IMPORT_SYNC_FILE,
            fd: file.as_raw_fd(),
            ..Default::default()
        };
        self.node.call(0xc2, &mut import).is_ok()
    }

    /// Append the binary payload to this timeline as `point`.
    pub fn append(&self, point: u64, binary: &Self) -> bool {
        let mut transfer = Transfer {
            source: binary.handle,
            destination: self.handle,
            destination_point: point,
            ..Default::default()
        };
        self.node.call(0xcc, &mut transfer).is_ok()
    }

    pub fn signal(&self, point: u64) -> bool {
        let mut signal = Signal {
            handles: std::ptr::from_ref(&self.handle) as u64,
            points: std::ptr::from_ref(&point) as u64,
            count: 1,
            ..Default::default()
        };
        self.node.call(0xcd, &mut signal).is_ok()
    }

    /// Whether both objects have reached the point, or an error.
    pub fn both_reached(&self, other: &Self, point: u64) -> Result<bool, ()> {
        let handles = [self.handle, other.handle];
        let points = [point; 2];
        let mut wait = Wait {
            handles: handles.as_ptr() as u64,
            points: points.as_ptr() as u64,
            count: 2,
            flags: WAIT_ALL | WAIT_FOR_SUBMIT,
            ..Default::default()
        };
        match self.node.call(0xca, &mut wait) {
            Ok(()) => Ok(true),
            Err(error) if matches!(error.raw_os_error(), Some(libc::ETIME | libc::ETIMEDOUT)) => {
                Ok(false)
            }
            Err(_) => Err(()),
        }
    }
}

impl Drop for Object {
    fn drop(&mut self) {
        let mut destroy = Pair {
            handle: self.handle,
            flags: 0,
        };
        let _ = self.node.call(0xc0, &mut destroy);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn structures_match_the_kernel_interface() {
        assert_eq!(size_of::<Pair>(), 8);
        assert_eq!(size_of::<Export>(), 24);
        assert_eq!(size_of::<Transfer>(), 32);
        assert_eq!(size_of::<Wait>(), 48);
        assert_eq!(size_of::<Signal>(), 24);
    }
}
