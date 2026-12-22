// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! A watched profile shared by attached devices. Swapchains can retain an older
//! selection while a new one is being applied.
use fgvk_config::{Entry, Error, Identity, Watch};
use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Instant,
};

pub(crate) struct Settings {
    origin: Instant,
    state: Mutex<State>,
}

struct State {
    watch: Watch,
    identity: Identity,
    selected: Option<Arc<Entry>>,
}

fn select(watch: &Watch, identity: &Identity) -> Option<Arc<Entry>> {
    watch
        .snapshot()
        .select(identity)
        .map(|selection| Arc::new(selection.entry.clone()))
}

impl Settings {
    pub(crate) fn open(path: PathBuf, identity: Identity) -> Result<Self, Error> {
        // Watch accepts environment strings. Reject unusable paths here so
        // the diagnostic never falls back to the user's configuration.
        let path = path
            .into_os_string()
            .into_string()
            .ok()
            .filter(|s| !s.is_empty())
            .ok_or(Error::Invalid("FGVK_CONFIG"))?;
        let watch = Watch::open(|key| (key == "FGVK_CONFIG").then(|| path.clone()))?;
        Self::from_watch(watch, identity)
    }

    pub(super) fn system(identity: Identity) -> Result<Self, Error> {
        Self::from_watch(Watch::open(|key| std::env::var(key).ok())?, identity)
    }

    fn from_watch(watch: Watch, identity: Identity) -> Result<Self, Error> {
        let selected = select(&watch, &identity);
        Ok(Self {
            origin: Instant::now(),
            state: Mutex::new(State {
                watch,
                identity,
                selected,
            }),
        })
    }

    pub(crate) fn snapshot(&self, force: bool) -> Option<Arc<Entry>> {
        let mut state = self.state.lock().unwrap();
        state.snapshot(self.origin.elapsed().as_nanos() as u64, force)
    }
}

impl State {
    fn snapshot(&mut self, now_ns: u64, force: bool) -> Option<Arc<Entry>> {
        // Watch owns both polling intervals and preserves the parsed file
        // on error. Only a successful reload can remove the active match.
        if let Ok(true) = self.watch.poll(now_ns, force) {
            self.selected = select(&self.watch, &self.identity);
        }
        self.selected.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        io::Write,
        time::{Duration, SystemTime},
    };

    const GAME: &str = "version=2\n[[profile]]\nname='game'\nactive_in='probe'\ngpu='card'";
    const OTHER: &str = "version=2\n[[profile]]\nname='other'\nactive_in='elsewhere'";

    struct Fixture(PathBuf);

    impl Fixture {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("fgvk-{name}-{}", std::process::id()));
            fs::create_dir(&dir).unwrap();
            Self(dir.join("conf.toml"))
        }

        fn write(&self, text: &str, stamp: u64) {
            let mut file = fs::File::create(&self.0).unwrap();
            file.write_all(text.as_bytes()).unwrap();
            file.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(stamp))
                .unwrap();
        }

        fn open(&self) -> Result<Settings, Error> {
            Settings::open(
                self.0.clone(),
                Identity {
                    executable: "/bin/probe".into(),
                    ..Identity::default()
                },
            )
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.0);
            let _ = fs::remove_dir(self.0.parent().unwrap());
        }
    }

    #[test]
    fn explicit_file_and_match_are_required_for_activation() {
        let file = Fixture::new("settings-startup");
        assert!(Settings::open(PathBuf::new(), Identity::default()).is_err());
        assert!(matches!(file.open(), Err(Error::Read(_))));
        file.write("version=", 10);
        assert!(matches!(file.open(), Err(Error::Parse(_))));
        file.write(OTHER, 20);
        let settings = file.open().unwrap();
        assert!(settings.snapshot(false).is_none());
        file.write(GAME, 30);
        let matched = settings.snapshot(true).unwrap();
        assert!(Arc::ptr_eq(&matched, &settings.snapshot(false).unwrap()));
        file.write(OTHER, 40);
        assert!(settings.snapshot(true).is_none());
        assert_eq!(matched.profile().device.gpu, Some("card"));
    }

    #[test]
    fn shared_poll_budget_and_last_good_selection_survive_failed_edits() {
        let file = Fixture::new("settings-reload");
        file.write(GAME, 10);
        let settings = file.open().unwrap();
        let mut state = settings.state.lock().unwrap();
        let first = state.snapshot(0, false).unwrap();
        file.write(&format!("{GAME}\nbase_fps_cap=60"), 20);
        assert!(Arc::ptr_eq(
            &first,
            &state.snapshot(249_999_999, false).unwrap()
        ));
        let edited = state.snapshot(250_000_000, false).unwrap();
        assert_eq!(edited.profile().base_fps_cap, 60);
        assert_eq!(first.profile().base_fps_cap, 0);
        assert!(Arc::ptr_eq(
            &edited,
            &state.snapshot(250_000_001, true).unwrap()
        ));
        fs::remove_file(&file.0).unwrap();
        assert!(Arc::ptr_eq(
            &edited,
            &state.snapshot(260_000_000, true).unwrap()
        ));
        file.write("version=", 30);
        assert!(Arc::ptr_eq(
            &edited,
            &state.snapshot(270_000_000, true).unwrap()
        ));
        file.write(OTHER, 30);
        assert!(Arc::ptr_eq(
            &edited,
            &state.snapshot(319_999_999, true).unwrap()
        ));
        assert!(state.snapshot(320_000_000, true).is_none());
    }
}
