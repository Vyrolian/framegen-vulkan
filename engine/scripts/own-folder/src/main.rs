// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! own-folder make PARENT NAME    makes PARENT/NAME.XXXXXXXXXXXXXXXX, prints it
//! own-folder remove FOLDER       deletes a folder that `make` made
//!
//! This is the only program in the project that may delete a folder with its
//! contents. See `rules.rs` for what it refuses.

mod rules;
mod system;

use std::process::ExitCode;

fn main() -> ExitCode {
    let arguments: Vec<_> = std::env::args_os().skip(1).collect();
    let words: Vec<_> = arguments.iter().map(|word| word.as_os_str()).collect();
    let result = match words.as_slice() {
        [verb, parent, name] if *verb == "make" => system::make(parent, name),
        [verb, folder] if *verb == "remove" => system::remove(folder),
        _ => Err("usage: own-folder make PARENT NAME | own-folder remove FOLDER".into()),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("own-folder: {message}");
            ExitCode::FAILURE
        }
    }
}
