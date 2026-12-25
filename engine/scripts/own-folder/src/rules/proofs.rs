// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! `cargo kani -Z stubbing`. The file system here is as hostile as it can be:
//! every answer is arbitrary and unrelated to the one before, as if other
//! programs mounted, linked, moved and swapped entries between any two calls.
//! Only a taken entry stays what it is, because nobody else can reach it.
//!
//! [`step`] is the only function that deletes. The first proof covers one step
//! from any state, with everything that happens below it replaced by "anything
//! at all". A walk is a row of such steps, so this holds for a tree of any
//! width and depth.

use super::*;

impl kani::Arbitrary for Facts {
    fn any() -> Self {
        Self {
            folder: kani::any(),
            mount: kani::any(),
            device: kani::any(),
            inode: kani::any(),
            owner: kani::any(),
            born: kani::any(),
        }
    }
}

struct Hostile {
    work: Facts,
    may_delete: bool,
    taken: usize,
    back: usize,
    deleted: usize,
}

impl Hostile {
    fn new(work: Facts, may_delete: bool) -> Self {
        Self {
            work,
            may_delete,
            taken: 0,
            back: 0,
            deleted: 0,
        }
    }
}

fn perhaps<T>(value: T) -> Result<T, Stop> {
    if kani::any() {
        Ok(value)
    } else {
        Err(Stop::System)
    }
}

impl Files for Hostile {
    type Folder = ();
    type Name = ();
    type Taken = Facts;

    fn facts_of(&mut self, (): &()) -> Result<Facts, Stop> {
        perhaps(kani::any())
    }
    fn names(&mut self, (): &()) -> Result<Vec<()>, Stop> {
        let count: usize = kani::any_where(|count| *count <= 2);
        perhaps(vec![(); count])
    }
    fn facts(&mut self, (): &(), (): &()) -> Result<Facts, Stop> {
        perhaps(kani::any())
    }
    fn open(&mut self, (): &(), (): &()) -> Result<(), Stop> {
        perhaps(())
    }
    fn take(&mut self, (): &(), (): &()) -> Result<Facts, Stop> {
        // Whatever was swapped in at the last moment.
        let entry = perhaps(kani::any())?;
        self.taken += 1;
        Ok(entry)
    }
    fn facts_of_taken(&mut self, taken: &Facts) -> Result<Facts, Stop> {
        perhaps(*taken)
    }
    fn put_back(&mut self, _: Facts, (): &(), (): &()) -> Result<(), Stop> {
        self.back += 1;
        perhaps(())
    }
    fn delete(&mut self, taken: Facts, folder: bool) -> Result<(), Stop> {
        assert!(self.may_delete, "the first look deletes nothing");
        assert!(
            taken.born >= self.work.born,
            "existed before the work folder"
        );
        assert!(taken.mount == self.work.mount, "lies on another mount");
        assert!(
            taken.device == self.work.device,
            "lies on another file system"
        );
        assert!(taken.owner == self.work.owner, "belongs to someone else");
        assert!(taken.folder == folder);
        self.deleted += 1;
        perhaps(())
    }
}

fn anything_below<F: Files>(
    _: &mut F,
    _: &F::Folder,
    _: &Facts,
    _: bool,
    _: usize,
) -> Result<(), Stop> {
    perhaps(())
}

/// Never deletes a file that is older than the work folder, or that lies on
/// another mount or file system, or that belongs to someone else.
#[kani::proof]
#[kani::stub(walk, anything_below)]
fn one_step_deletes_only_what_was_made_in_the_work_folder() {
    let work = kani::any();
    let delete = kani::any();
    let mut files = Hostile::new(work, delete);
    let result = step(&mut files, &(), &(), &work, delete, kani::any());
    // What was taken is either deleted or put back, never lost.
    assert!(files.taken == files.deleted + files.back);
    assert!(delete || files.taken == 0);
    assert!(result.is_err() || files.deleted == usize::from(delete));
    kani::cover!(files.deleted == 1 && result.is_ok());
    kani::cover!(files.back == 1);
}

/// The same with real recursion, two entries wide and two folders deep.
#[kani::proof]
#[kani::unwind(4)]
fn a_small_tree_with_real_recursion() {
    let work = kani::any();
    let mut files = Hostile::new(work, true);
    let result = walk(&mut files, &(), &work, true, 2);
    assert!(files.taken == files.deleted + files.back);
    kani::cover!(files.deleted == 4 && result.is_ok());
}

/// A tree that holds still, with one foreign entry anywhere in it.
struct Still {
    entries: [Facts; 3],
    deleted: usize,
}

impl Files for Still {
    type Folder = usize;
    type Name = usize;
    type Taken = usize;

    // Folder 0 is the work folder with entries 0 and 1. Entry 2 lies in entry 1.
    fn facts_of(&mut self, folder: &usize) -> Result<Facts, Stop> {
        Ok(self.entries[*folder])
    }
    fn names(&mut self, folder: &usize) -> Result<Vec<usize>, Stop> {
        Ok(match folder {
            0 => vec![0, 1],
            _ => vec![2],
        })
    }
    fn facts(&mut self, _: &usize, name: &usize) -> Result<Facts, Stop> {
        Ok(self.entries[*name])
    }
    fn open(&mut self, _: &usize, name: &usize) -> Result<usize, Stop> {
        Ok(*name)
    }
    fn take(&mut self, _: &usize, name: &usize) -> Result<usize, Stop> {
        Ok(*name)
    }
    fn facts_of_taken(&mut self, taken: &usize) -> Result<Facts, Stop> {
        Ok(self.entries[*taken])
    }
    fn put_back(&mut self, _: usize, _: &usize, _: &usize) -> Result<(), Stop> {
        Ok(())
    }
    fn delete(&mut self, _: usize, _: bool) -> Result<(), Stop> {
        self.deleted += 1;
        Ok(())
    }
}

/// One foreign entry, as in the accident of 25 December 2026, and nothing at
/// all is deleted.
#[kani::proof]
#[kani::unwind(5)]
fn one_foreign_entry_and_nothing_is_deleted() {
    let work: Facts = kani::any();
    let mut entries: [Facts; 3] = kani::any();
    entries[0].folder = false;
    entries[1].folder = true;
    entries[2].folder = false;
    let foreign = entries.iter().any(|entry| !may_delete(&work, entry));
    let mut files = Still {
        entries,
        deleted: 0,
    };
    let result = empty(&mut files, &0, &work);
    assert!(result.is_err() == foreign);
    assert!(files.deleted == if foreign { 0 } else { 3 });
}
