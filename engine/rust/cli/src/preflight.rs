// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! Finds the profile a command will use, before it starts, and checks its
//! Lossless.dll. A game cannot show a picture when that DLL does not work.
use fgvk_backend::lossless::Model;
use fgvk_config::{Config, Entry, Identity, Match};
use std::{
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
};

/// Folders of a game to look through for the program its launcher starts.
const DEEPEST: usize = 6;
const MOST_FILES: usize = 50_000;

/// The program as the renderer will see it.
fn identity(path: &str) -> Identity {
    let name = path.rsplit('/').next().unwrap_or_default();
    Identity {
        executable: path.to_owned(),
        // The kernel keeps 15 bytes of a process name.
        process: String::from_utf8_lossy(&name.as_bytes()[..name.len().min(15)]).into_owned(),
        ..Identity::default()
    }
}

/// The folder of the Steam game a Windows program belongs to.
fn game_folder(program: &str) -> Option<PathBuf> {
    let path = Path::new(program);
    if !is_exe(path) {
        return None;
    }
    path.ancestors()
        .find(|folder| {
            folder
                .parent()
                .is_some_and(|parent| parent.ends_with("steamapps/common"))
        })
        .map(Path::to_owned)
}

fn is_exe(path: &Path) -> bool {
    path.extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("exe"))
}

fn programs(folder: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut folders = vec![(folder.to_owned(), 0)];
    let mut seen = 0;
    while let Some((folder, depth)) = folders.pop() {
        for entry in fs::read_dir(folder).into_iter().flatten().flatten() {
            seen += 1;
            if seen > MOST_FILES {
                return found;
            }
            match entry.file_type() {
                Ok(kind) if kind.is_dir() && depth < DEEPEST => {
                    folders.push((entry.path(), depth + 1));
                }
                Ok(kind) if kind.is_file() && is_exe(&entry.path()) => found.push(entry.path()),
                _ => {}
            }
        }
    }
    found.sort();
    found
}

/// The profile the command, or the game its launcher starts, will use.
fn profile<'a>(
    config: &'a Config,
    command: &[OsString],
    get: impl Fn(&str) -> Option<String>,
) -> Option<&'a Entry> {
    // The launch script always enables the default profile.
    let mut general = Identity::default().with_overrides(get);
    general.use_default = true;
    let general = config.select(&general);
    if let Some(chosen) = general.as_ref().filter(|s| s.how == Match::Override) {
        return Some(chosen.entry);
    }
    let words: Vec<_> = command.iter().filter_map(|word| word.to_str()).collect();
    let named = |path: &str| config.select(&identity(path)).map(|s| s.entry);
    if let Some(entry) = words.iter().find_map(|word| named(word)) {
        return Some(entry);
    }
    let inside = words
        .iter()
        .filter(|word| identity(word).excluded())
        .filter_map(|word| game_folder(word))
        .flat_map(|folder| programs(&folder))
        .find_map(|path| named(path.to_str()?));
    if inside.is_some() {
        return inside;
    }
    // A launcher draws without the renderer, so the default says nothing about it.
    if words.iter().any(|word| identity(word).excluded()) {
        return None;
    }
    general.map(|s| s.entry)
}

fn fault(dll: Option<&str>) -> Option<String> {
    let betas = "In Steam, open Lossless Scaling > Properties > Betas and select lsfg-vk.";
    let Some(dll) = dll.filter(|dll| !dll.is_empty()) else {
        return Some("No Lossless.dll is set.".to_owned());
    };
    let path = Path::new(dll);
    if !path.is_file() {
        return Some(format!("Lossless.dll was not found:\n{dll}"));
    }
    match Model::open(path, false) {
        Ok(model) if model.vulkan() => None,
        Ok(_) => Some(format!("This Lossless.dll has no Vulkan models. {betas}")),
        Err(error) => Some(format!(
            "This Lossless.dll does not work ({error}). {betas}"
        )),
    }
}

/// The launcher can expose RADV's transfer queue only before Vulkan starts.
/// A DLL error is still the only condition that prevents the launch.
pub fn check_launch(
    config: &Config,
    command: &[OsString],
    get: impl Fn(&str) -> Option<String>,
) -> Result<bool, (String, String)> {
    let Some(entry) = profile(config, command, &get) else {
        return Ok(false);
    };
    let profile = entry.profile();
    let startup = profile.startup;
    if !startup.provisioned || startup.image_compatibility {
        return Ok(false);
    }
    if !profile.resources.optical_flow {
        if let Some(problem) = fault(entry.dll()) {
            return Err((entry.name.clone(), problem));
        }
    }
    let compute = get("FGVK_COMPUTE_PRESENT").map(|v| v != "0");
    let override_queue = get("FGVK_COPY_QUEUE");
    Ok(entry.any_startup(|startup| {
        startup.output.compute(compute)
            && startup
                .copy_queue
                .with_override(override_queue.as_deref())
                .mesa_transfer()
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONFIG: &str = "version = 2
[global]
default_profile = 'default'
[[profile]]
name = 'default'
[[profile]]
name = 'lossless'
active_in = ['Game.exe', 'native-game']
optical_flow = false
dll = '/nonexistent/Lossless.dll'
[[profile]]
name = 'unset'
active_in = 'Unset.exe'
optical_flow = false
";

    fn check(config: &str, words: &[&str], chosen: Option<&str>) -> Option<(String, String)> {
        let command: Vec<_> = words.iter().map(OsString::from).collect();
        let get = |key: &str| {
            (key == "FGVK_PROFILE")
                .then(|| chosen.map(str::to_owned))
                .flatten()
        };
        check_launch(&Config::parse(config).unwrap(), &command, get).err()
    }

    fn faulty(words: &[&str], chosen: Option<&str>) -> Option<String> {
        check(CONFIG, words, chosen).map(|(name, _)| name)
    }

    #[test]
    fn transfer_exposure_follows_the_selected_profile_and_overrides() {
        let run = |options: &str, copy: Option<&str>, compute: Option<&str>| {
            let config = Config::parse(&format!(
                "version=2\n[[profile]]\nname='game'\nactive_in='Game.exe'\n{options}"
            ))
            .unwrap();
            check_launch(&config, &["/g/Game.exe".into()], |key| match key {
                "FGVK_COPY_QUEUE" => copy.map(str::to_owned),
                "FGVK_COMPUTE_PRESENT" => compute.map(str::to_owned),
                _ => None,
            })
            .unwrap()
        };
        assert!(run("", None, None));
        assert!(run("copy_queue='transfer'", None, None));
        assert!(run("copy_queue='compute'", Some("transfer"), None));
        assert!(run("output_route='graphics'", None, Some("1")));
        assert!(!run("", Some("compute"), None));
        assert!(!run("", Some("encode"), None));
        assert!(!run("", Some("graphics"), None));
        let cards = "copy_queue='compute'\n[gpu_settings.Radeon]\ncopy_queue='transfer'";
        assert!(run(cards, None, None));
        assert!(!run(cards, Some("compute"), None));
        assert!(!run(&format!("gpu='GeForce'\n{cards}"), None, None));
        assert!(run(&format!("gpu='Radeon'\n{cards}"), None, None));
        assert!(!run(
            "gpu='Radeon'\n[gpu_settings.Radeon]\noutput_route='graphics'",
            None,
            None
        ));
        assert!(!run("", None, Some("0")));
        for option in [
            "copy_queue='compute'",
            "copy_queue='graphics'",
            "output_route='graphics'",
            "output_route='dmabuf'",
            "swapchain_image_count_compatibility=true",
            "frame_generation_provisioned=false",
        ] {
            assert!(!run(option, None, None), "{option}");
        }
        let cfg = Config::parse(CONFIG).unwrap();
        assert!(!check_launch(&cfg, &["/g/REDprelauncher.exe".into()], |_| None).unwrap());
    }

    #[test]
    fn the_command_names_the_profile() {
        let lossless = Some("lossless".to_owned());
        let proton = ["/s/proton", "waitforexitandrun", "/g/bin/Game.exe", "-x"];
        assert_eq!(faulty(&proton, None), lossless);
        assert_eq!(faulty(&["/usr/bin/native-game"], None), lossless);
        assert_eq!(faulty(&["native-game"], None), lossless);
        assert_eq!(faulty(&["/g/Other.exe"], Some("lossless")), lossless);
        assert_eq!(faulty(&proton, Some("default")), None);
        assert_eq!(faulty(&["/g/Other.exe"], None), None);
        let (_, missing) = check(CONFIG, &proton, None).unwrap();
        assert!(missing.ends_with("/nonexistent/Lossless.dll"));
        let (_, unset) = check(CONFIG, &["/g/Unset.exe"], None).unwrap();
        assert!(unset.starts_with("No Lossless.dll"));
        let native = format!("{CONFIG}swapchain_image_count_compatibility = true\n");
        assert!(check(&native, &["Unset.exe"], None).is_none());
    }

    #[test]
    fn a_broken_default_stops_games_but_not_launchers() {
        let config = "version = 2
[global]
default_profile = 'only'
[[profile]]
name = 'only'
optical_flow = false
dll = '/dev/null'
";
        assert!(check(config, &["/g/Any.exe"], None).is_some());
        assert!(check(config, &["/g/REDprelauncher.exe"], None).is_none());
    }

    #[test]
    fn a_launcher_leads_to_the_game_in_its_folder() {
        let root = std::env::temp_dir().join(format!(
            "fgvk-preflight-{}",
            std::time::UNIX_EPOCH.elapsed().unwrap().as_nanos()
        ));
        let game = root.join("steamapps/common/Some Game");
        fs::create_dir_all(game.join("bin/x64")).unwrap();
        let launcher = game.join("REDprelauncher.exe");
        let launcher = launcher.to_str().unwrap();
        assert_eq!(faulty(&[launcher], None), None);
        fs::write(game.join("bin/x64/Game.exe"), "").unwrap();
        assert_eq!(faulty(&[launcher], None).as_deref(), Some("lossless"));
        assert_eq!(
            faulty(&[game.join("Other.exe").to_str().unwrap()], None),
            None
        );
        // Without a Steam library around it, nothing else is searched.
        let outside = root.join("Setup.exe");
        assert_eq!(faulty(&[outside.to_str().unwrap()], None), None);
    }
}
