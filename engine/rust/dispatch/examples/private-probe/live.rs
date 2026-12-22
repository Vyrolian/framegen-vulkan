// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! Edits for the first swapchain of the live profile probe.
use super::{Result, Status, INVALID};
use std::{
    fs::File,
    io::{self, Seek, Write},
    thread,
    time::Duration,
};

pub const FINAL_CAP: u64 = 20;

pub struct Script(File);

fn profile(multiplier: u8, cap: u64, scale: f32) -> String {
    format!(
        "version = 2\n[[profile]]\nname = \"live\"\nactive_in = \"private-probe\"\n\
         multiplier = {multiplier}\nbase_fps_cap = {cap}\nflow_scale = {scale:.1}\n"
    )
}

fn failed(error: io::Error) -> Status {
    eprintln!("framegen-vulkan: live profile write failed {error}");
    INVALID
}

impl Script {
    pub fn start() -> Result<Option<Self>> {
        if std::env::var("FGVK_RUST_PROBE_FAULT").as_deref() != Ok("generated-live") {
            return Ok(None);
        }
        if std::env::var("FGVK_RUST_PROBE_GENERATE").as_deref() != Ok("1")
            || std::env::var("FGVK_RUST_PROBE_WORKER").as_deref() != Ok("1")
        {
            return Err(INVALID);
        }
        let path = std::env::var_os("FGVK_RUST_PROBE_CONFIG").ok_or(INVALID)?;
        // Never open a pre-existing file. All edits stay on this descriptor.
        let mut file = File::create_new(path).map_err(failed)?;
        file.write_all(profile(5, 30, 1.0).as_bytes())
            .map_err(failed)?;
        Ok(Some(Self(file)))
    }

    pub fn before_frame(&mut self, turn: usize) -> Result<()> {
        let edit = match turn {
            4 => profile(2, 0, 1.0),
            8 => profile(2, 0, 1.0) + "frame_generation_enabled = false\n",
            10 => "version = 2\n[[profile]]\nname = \"other\"\nactive_in = \"other-game\"\n".into(),
            12 => profile(3, 30, 1.0),
            16 => "version = 2\n[[profile]\n".into(),
            18 => profile(3, FINAL_CAP, 1.0) + "allow_fp16 = true\n",
            19 => profile(3, FINAL_CAP, 0.8) + "allow_fp16 = false\n",
            20 => {
                // Start the quiet period after the preceding present returned.
                thread::sleep(Duration::from_millis(540));
                return Ok(());
            }
            _ => return Ok(()),
        };
        self.0.set_len(0).map_err(failed)?;
        self.0.rewind().map_err(failed)?;
        self.0.write_all(edit.as_bytes()).map_err(failed)?;
        thread::sleep(Duration::from_millis(270));
        Ok(())
    }
}
