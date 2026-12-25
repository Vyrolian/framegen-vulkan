// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! Which entries may be deleted, and in which order. Nothing here talks to the
//! system: every access goes through [`Files`], so that the proofs below can
//! put a hostile file system in its place.
//!
//! An entry may only be deleted if it lies on the same mount and the same file
//! system as the work folder, has the same owner, and was born no earlier than
//! the folder. A file that existed before the folder was made is therefore
//! never deleted, whatever is mounted, linked or moved into the folder.
//!
//! Another program could swap an entry between the check and the delete. So
//! each entry is first taken away into a private folder, checked there, and put
//! back if it is not the one that was looked at.

/// Deeper trees are refused.
pub const DEEPEST: usize = 64;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Facts {
    /// A real folder. A link to a folder is not one.
    pub folder: bool,
    pub mount: u64,
    pub device: u64,
    pub inode: u64,
    pub owner: u32,
    /// Time of birth in nanoseconds. It cannot be changed afterwards.
    pub born: i128,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Stop {
    /// Something lies in the folder that must not be deleted.
    Foreign,
    /// It changed while it was looked at.
    Changed,
    TooDeep,
    /// The system refused an operation, or could not name one of the facts.
    System,
}

pub trait Files {
    type Folder;
    type Name;
    /// An entry that now lies in the private folder, out of everyone's reach.
    type Taken;
    fn facts_of(&mut self, folder: &Self::Folder) -> Result<Facts, Stop>;
    fn names(&mut self, folder: &Self::Folder) -> Result<Vec<Self::Name>, Stop>;
    /// Facts of the entry itself. A link is not followed.
    fn facts(&mut self, folder: &Self::Folder, name: &Self::Name) -> Result<Facts, Stop>;
    /// Opens a folder below. Never crosses a mount and never follows a link.
    fn open(&mut self, folder: &Self::Folder, name: &Self::Name) -> Result<Self::Folder, Stop>;
    /// Moves an entry into the private folder. Never replaces anything.
    fn take(&mut self, folder: &Self::Folder, name: &Self::Name) -> Result<Self::Taken, Stop>;
    fn facts_of_taken(&mut self, taken: &Self::Taken) -> Result<Facts, Stop>;
    /// Moves it back. Never replaces anything.
    fn put_back(
        &mut self,
        taken: Self::Taken,
        folder: &Self::Folder,
        name: &Self::Name,
    ) -> Result<(), Stop>;
    /// Deletes one file or link, or one folder, which fails unless it is empty.
    fn delete(&mut self, taken: Self::Taken, folder: bool) -> Result<(), Stop>;
}

pub fn may_delete(work: &Facts, entry: &Facts) -> bool {
    entry.mount == work.mount
        && entry.device == work.device
        && entry.owner == work.owner
        && entry.born >= work.born
}

/// Empties the work folder. Looks at everything first and deletes nothing at
/// all if a single entry is foreign. Then looks at each entry again, and stops
/// at the first one that has changed.
pub fn empty<F: Files>(files: &mut F, folder: &F::Folder, work: &Facts) -> Result<(), Stop> {
    walk(files, folder, work, false, DEEPEST)?;
    walk(files, folder, work, true, DEEPEST)
}

fn walk<F: Files>(
    files: &mut F,
    folder: &F::Folder,
    work: &Facts,
    delete: bool,
    left: usize,
) -> Result<(), Stop> {
    let Some(left) = left.checked_sub(1) else {
        return Err(Stop::TooDeep);
    };
    for name in files.names(folder)? {
        step(files, folder, &name, work, delete, left)?;
    }
    Ok(())
}

/// One entry. This is the only place that deletes.
fn step<F: Files>(
    files: &mut F,
    folder: &F::Folder,
    name: &F::Name,
    work: &Facts,
    delete: bool,
    left: usize,
) -> Result<(), Stop> {
    let entry = files.facts(folder, name)?;
    if !may_delete(work, &entry) {
        return Err(Stop::Foreign);
    }
    if entry.folder {
        let below = files.open(folder, name)?;
        if files.facts_of(&below)? != entry {
            return Err(Stop::Changed);
        }
        walk(files, &below, work, delete, left)?;
    }
    if !delete {
        return Ok(());
    }
    let taken = files.take(folder, name)?;
    if files.facts_of_taken(&taken) != Ok(entry) {
        files.put_back(taken, folder, name)?;
        return Err(Stop::Changed);
    }
    files.delete(taken, entry.folder)
}

#[cfg(kani)]
mod proofs;
