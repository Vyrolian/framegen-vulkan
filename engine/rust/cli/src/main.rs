// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! `fgvk cli`: checks a configuration or a Lossless.dll and writes hitch marks.
mod preflight;
mod queues;

use fgvk_backend::lossless::Model;
use fgvk_config::{config_path, Config, Watch};
use std::{
    env,
    ffi::{OsStr, OsString},
    fs::{self, DirBuilder, OpenOptions},
    io::{self, ErrorKind, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
    process::ExitCode,
};

const USAGE: &str = "\
Validate and inspect framegen-vulkan.

USAGE:
    fgvk cli <COMMAND> [OPTIONS]

COMMANDS:
    validate [-c, --config <PATH>]   Check a configuration file
    mark [NOTE...]                   Add a timestamped hitch mark to $XDG_RUNTIME_DIR/framegen-vulkan/marks.log
    inspect-dll -d, --dll <PATH>     Check which frame generation models a Lossless.dll offers
    queue-options                    Preview the automatic queue choices for each GPU
    check-launch <COMMAND...>        Check the profile's DLL and report RADV transfer eligibility
";

#[derive(Debug, PartialEq, Eq)]
enum Command {
    Help,
    Queues,
    Validate(Option<PathBuf>),
    Mark(String),
    Inspect(PathBuf),
    CheckLaunch(Vec<OsString>),
}

/// `check-launch` found a reason not to start. Other failures never stop a game.
const DO_NOT_START: u8 = 3;

/// `-x VALUE`, `--name VALUE` or `--name=VALUE`, and nothing else.
fn option(arguments: &[OsString], short: &str, long: &str) -> Option<PathBuf> {
    match arguments {
        [name, value] if name == short || name == long => Some(value.into()),
        [joined] => {
            use std::os::unix::ffi::OsStrExt;
            let value = joined.as_bytes().strip_prefix(long.as_bytes())?;
            Some(OsStr::from_bytes(value.strip_prefix(b"=")?).into())
        }
        _ => None,
    }
}

fn parse(arguments: &[OsString]) -> Option<Command> {
    let (command, rest) = arguments.split_first()?;
    match command.to_str()? {
        "-h" | "--help" => Some(Command::Help),
        "queue-options" if rest.is_empty() => Some(Command::Queues),
        "validate" if rest.is_empty() => Some(Command::Validate(None)),
        "validate" => option(rest, "-c", "--config").map(|path| Command::Validate(Some(path))),
        "mark" => {
            let words: Vec<_> = rest.iter().map(|word| word.to_string_lossy()).collect();
            // A mark is one line.
            Some(Command::Mark(words.join(" ").replace(['\n', '\r'], " ")))
        }
        "inspect-dll" => option(rest, "-d", "--dll").map(Command::Inspect),
        "check-launch" => Some(Command::CheckLaunch(rest.to_vec())),
        _ => None,
    }
}

fn validate(path: &Path) -> Result<(), String> {
    let text = match fs::read_to_string(path) {
        Err(error) if error.kind() == ErrorKind::NotFound => {
            Err("configuration file does not exist".to_owned())
        }
        other => other.map_err(|error| error.to_string()),
    };
    text.and_then(|text| Config::parse(&text).map_err(|error| error.to_string()))
        .map_err(|error| format!("Validation failed: {error}"))?;
    eprintln!("Validation success");
    Ok(())
}

/// The renderer's traces use the same clock.
fn monotonic_ns() -> io::Result<i128> {
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: a live output for the call.
    if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut now) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(i128::from(now.tv_sec) * 1_000_000_000 + i128::from(now.tv_nsec))
}

fn mark(note: &str) -> Result<(), String> {
    let failed = |what: &str, error: io::Error| format!("fgvk cli: mark cannot {what}: {error}");
    let now = monotonic_ns().map_err(|error| failed("read the clock", error))?;
    let runtime = env::var_os("XDG_RUNTIME_DIR").filter(|path| !path.is_empty());
    let runtime = runtime.ok_or("fgvk cli: mark needs XDG_RUNTIME_DIR, which is unset")?;
    let folder = Path::new(&runtime).join("framegen-vulkan");
    match DirBuilder::new().mode(0o700).create(&folder) {
        Err(error) if error.kind() != ErrorKind::AlreadyExists => {
            return Err(failed("create its folder", error));
        }
        _ => {}
    }
    // Refuse a link planted at the path. One append keeps the line whole.
    let mut file = OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(folder.join("marks.log"))
        .map_err(|error| failed("open marks.log", error))?;
    let line = format!("framegen-vulkan: mark monotonic_ns={now} note={note}\n");
    file.write_all(line.as_bytes())
        .map_err(|error| failed("write marks.log", error))
}

fn inspect(dll: &Path) -> Result<(), String> {
    let full = Model::open(dll, false);
    for (name, model) in [("FP32", &full), ("FP16", &Model::open(dll, true))] {
        match model {
            Ok(model) if name == "FP16" && !model.native_fp16() => {
                println!("{name}: not in this DLL, FP32 is used instead");
            }
            Ok(model) => println!("{name}: compatible; {}", model.describe()),
            Err(error) => println!("{name}: unsupported ({error})"),
        }
    }
    // Every GPU can run FP32, so it alone decides.
    if full.as_ref().is_ok_and(|model| !model.vulkan()) {
        println!("Only DirectX models. Select the lsfg-vk branch of Lossless Scaling in Steam.");
    }
    full.map(drop)
        .map_err(|_| "framegen-vulkan: this DLL has no usable frame generation model".to_owned())
}

fn main() -> ExitCode {
    let arguments: Vec<_> = env::args_os().skip(1).collect();
    let result = match parse(&arguments) {
        Some(Command::Help) => {
            print!("{USAGE}");
            Ok(())
        }
        Some(Command::Validate(path)) => {
            let path = path.unwrap_or_else(|| config_path(|name| env::var(name).ok()));
            validate(&path)
        }
        Some(Command::Queues) => queues::report(),
        Some(Command::Mark(note)) => mark(&note),
        Some(Command::Inspect(dll)) => inspect(&dll),
        Some(Command::CheckLaunch(command)) => {
            let get = |name: &str| env::var(name).ok();
            // The renderer reports a configuration it cannot read.
            if let Ok(config) = Watch::open(get) {
                match preflight::check_launch(config.snapshot(), &command, get) {
                    Ok(true) => println!("radv-transfer"),
                    Ok(false) => (),
                    Err((profile, fault)) => {
                        println!("{profile}\n{fault}");
                        return ExitCode::from(DO_NOT_START);
                    }
                }
            }
            Ok(())
        }
        None => Err(USAGE.to_owned()),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("{message}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(words: &[&str]) -> Option<Command> {
        parse(&words.iter().map(OsString::from).collect::<Vec<_>>())
    }

    #[test]
    fn commands_take_only_their_own_options() {
        assert_eq!(read(&["--help"]), Some(Command::Help));
        assert_eq!(read(&["validate"]), Some(Command::Validate(None)));
        let chosen = Some(Command::Validate(Some("/a b".into())));
        for form in [
            &["validate", "-c", "/a b"][..],
            &["validate", "--config", "/a b"],
        ] {
            assert_eq!(read(form), chosen);
        }
        assert_eq!(read(&["validate", "--config=/a b"]), chosen);
        let dll = Some(Command::Inspect("/l.dll".into()));
        assert_eq!(read(&["inspect-dll", "--dll", "/l.dll"]), dll);
        for wrong in [
            &[][..],
            &["validate", "/a"],
            &["validate", "-c"],
            &["validate", "-c", "/a", "/b"],
            &["inspect-dll"],
            &["other"],
        ] {
            assert_eq!(read(wrong), None, "{wrong:?}");
        }
    }

    #[test]
    fn a_mark_stays_on_one_line() {
        let note = Some(Command::Mark("big hitch  now".into()));
        assert_eq!(read(&["mark", "big", "hitch\n\rnow"]), note);
        assert_eq!(read(&["mark"]), Some(Command::Mark(String::new())));
    }
}
