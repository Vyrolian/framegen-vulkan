//! Checks a Lossless.dll before a profile uses it. A game whose profile names a missing or
//! unusable DLL gets no picture, so the settings window never saves such a path.

use crate::launch;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::SystemTime;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dll {
    /// It has the Vulkan models of the `lsfg-vk` branch.
    Vulkan,
    /// It has only the DirectX models of the default branch.
    DirectX,
    Unusable,
    Missing,
    /// There is a file, but the CLI helper that inspects it is not installed.
    Unchecked,
}

impl Dll {
    /// Why a profile must not use this DLL, and what to do about it.
    pub fn problem(self) -> Option<&'static str> {
        match self {
            Self::Vulkan | Self::Unchecked => None,
            Self::DirectX => Some(
                "This Lossless.dll has no Vulkan models. In Steam, open Lossless Scaling > Properties > Betas and select lsfg-vk.",
            ),
            Self::Unusable => Some(
                "This file is not a usable Lossless.dll. Choose the one from Lossless Scaling's lsfg-vk branch in Steam.",
            ),
            Self::Missing => Some(
                "Lossless.dll was not found. Install Lossless Scaling in Steam and select its lsfg-vk branch under Properties > Betas, or use Browse.",
            ),
        }
    }
}

fn inspect(path: &Path) -> Dll {
    if !path.is_absolute() || !path.is_file() {
        return Dll::Missing;
    }
    let Some(helper) = launch::cli_helper().filter(|helper| helper.is_file()) else {
        return Dll::Unchecked;
    };
    let output = Command::new(helper)
        .args(["inspect-dll", "--dll"])
        .arg(path)
        .output();
    output.map_or(Dll::Unchecked, |output| {
        verdict(
            output.status.success(),
            &String::from_utf8_lossy(&output.stdout),
        )
    })
}

/// Reads the answer of `fgvk cli inspect-dll`.
fn verdict(success: bool, report: &str) -> Dll {
    if !success {
        Dll::Unusable
    } else if report.contains("shaders=directx") {
        Dll::DirectX
    } else {
        Dll::Vulkan
    }
}

/// The DLL to turn Lossless Scaling on with: the configured one if usable, else the one in Steam.
/// The error describes the DLL that came closest.
pub fn choose(
    configured: Option<&Path>,
    locate: impl FnOnce() -> Option<PathBuf>,
    mut check: impl FnMut(&Path) -> Dll,
) -> Result<PathBuf, &'static str> {
    let mut problem = Dll::Missing.problem();
    if let Some(path) = configured {
        problem = check(path).problem();
        if problem.is_none() {
            return Ok(path.to_owned());
        }
    }
    if let Some(path) = locate() {
        problem = check(&path).problem();
        if problem.is_none() {
            return Ok(path);
        }
    }
    Err(problem.unwrap_or_default())
}

/// Remembers the last answer until the path or the file changes, because the window asks on
/// every frame and Steam may replace the file at any time.
#[derive(Default)]
pub struct Checker {
    last: Option<(PathBuf, Stamp, Dll)>,
}

type Stamp = Option<(SystemTime, u64)>;

impl Checker {
    pub fn check(&mut self, path: &Path) -> Dll {
        self.check_with(path, inspect)
    }

    fn check_with(&mut self, path: &Path, inspect: impl FnOnce(&Path) -> Dll) -> Dll {
        let stamp = std::fs::metadata(path)
            .ok()
            .and_then(|data| Some((data.modified().ok()?, data.len())));
        if let Some((known, at, dll)) = &self.last {
            if known == path && *at == stamp {
                return *dll;
            }
        }
        let dll = inspect(path);
        self.last = Some((path.to_owned(), stamp, dll));
        dll
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_report_tells_the_models_apart() {
        let vulkan = "FP32: compatible; precision=fp32; shaders=spirv\n";
        let directx = "FP32: compatible; precision=fp32; shaders=directx\n";
        assert_eq!(verdict(true, vulkan), Dll::Vulkan);
        assert_eq!(verdict(true, directx), Dll::DirectX);
        assert_eq!(verdict(false, "FP32: unsupported (…)\n"), Dll::Unusable);
    }

    #[test]
    fn a_relative_or_absent_path_is_missing() {
        assert_eq!(inspect(Path::new("Cargo.toml")), Dll::Missing);
        assert_eq!(
            inspect(Path::new("/nonexistent/Lossless.dll")),
            Dll::Missing
        );
        assert_eq!(inspect(Path::new("/")), Dll::Missing, "a folder");
    }

    #[test]
    fn choose_prefers_the_configured_dll_and_falls_back_to_steam() {
        let steam = || Some(PathBuf::from("/steam"));
        let check = |path: &Path| match path.to_str() {
            Some("/good" | "/steam") => Dll::Vulkan,
            Some("/old") => Dll::DirectX,
            _ => Dll::Missing,
        };
        let good = Some(Path::new("/good"));
        let gone = Some(Path::new("/gone"));
        let old = || Some(PathBuf::from("/old"));
        assert_eq!(choose(good, steam, check), Ok("/good".into()));
        assert_eq!(choose(gone, steam, check), Ok("/steam".into()));
        assert_eq!(choose(None, steam, check), Ok("/steam".into()));
        assert_eq!(
            choose(gone, old, check),
            Err(Dll::DirectX.problem().unwrap())
        );
        for configured in [None, gone] {
            let missing = Err(Dll::Missing.problem().unwrap());
            assert_eq!(choose(configured, || None, check), missing);
        }
    }

    #[test]
    fn a_replaced_file_is_checked_again() {
        let path = std::env::temp_dir().join(format!("fgvk-dll-check-{}", std::process::id()));
        std::fs::write(&path, "one").unwrap();
        let mut checker = Checker::default();
        assert_eq!(checker.check_with(&path, |_| Dll::DirectX), Dll::DirectX);
        assert_eq!(checker.check_with(&path, |_| Dll::Vulkan), Dll::DirectX);
        std::fs::write(&path, "longer").unwrap();
        assert_eq!(checker.check_with(&path, |_| Dll::Vulkan), Dll::Vulkan);
        std::fs::remove_file(&path).unwrap();
        assert_eq!(checker.check_with(&path, |_| Dll::Missing), Dll::Missing);
    }
}
