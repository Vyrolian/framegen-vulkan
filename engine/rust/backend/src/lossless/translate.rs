// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! DirectX bytecode to SPIR-V through the system's or Steam's vkd3d-shader.
//! The library is loaded for setup only and is not part of the renderer.
use crate::{
    spirv::{self, Contract},
    Error, Result,
};
use libloading::Library;
use std::{
    cmp::Reverse,
    ffi::{c_char, c_int, c_void, CStr, CString, OsString},
    fs,
    path::{Path, PathBuf},
    ptr, slice,
};

/// Declarations of vkd3d-shader's stable C interface, see vkd3d_shader.h.
mod abi {
    use super::*;

    #[repr(C)]
    pub struct Code {
        pub code: *const c_void,
        pub size: usize,
    }
    #[repr(C)]
    pub struct Binding {
        pub kind: i32,
        pub register_space: u32,
        pub register: u32,
        pub visibility: i32,
        pub flags: u32,
        pub set: u32,
        pub binding: u32,
        pub count: u32,
    }
    #[repr(C)]
    pub struct Interface {
        pub tag: i32,
        pub next: *const c_void,
        pub bindings: *const Binding,
        pub binding_count: u32,
        pub push_constants: *const c_void,
        pub push_constant_count: u32,
        pub combined_samplers: *const c_void,
        pub combined_sampler_count: u32,
        pub counters: *const c_void,
        pub counter_count: u32,
    }
    #[repr(C)]
    pub struct Target {
        pub tag: i32,
        pub next: *const c_void,
        pub entry_point: *const c_char,
        pub environment: i32,
        pub extensions: *const c_void,
        pub extension_count: u32,
        pub parameters: *const c_void,
        pub parameter_count: u32,
        pub dual_source_blending: bool,
        pub swizzles: *const u32,
        pub swizzle_count: u32,
    }
    #[repr(C)]
    pub struct Compile {
        pub tag: i32,
        pub next: *const c_void,
        pub source: Code,
        pub source_type: i32,
        pub target_type: i32,
        pub options: *const c_void,
        pub option_count: u32,
        pub log_level: i32,
        pub source_name: *const c_char,
    }

    pub const COMPILE_INFO: i32 = 0;
    pub const INTERFACE_INFO: i32 = 1;
    pub const SPIRV_TARGET_INFO: i32 = 4;
    pub const DXBC_TPF: i32 = 1;
    pub const SPIRV_BINARY: i32 = 1;
    pub const LOG_WARNING: i32 = 2;
    pub const VULKAN_1_0: i32 = 2;
    pub const VISIBILITY_COMPUTE: i32 = 1_000_000_000;
    pub const SRV: i32 = 0;
    pub const UAV: i32 = 1;
    pub const CBV: i32 = 2;
    pub const SAMPLER: i32 = 3;
    pub const FLAG_BUFFER: u32 = 1;
    pub const FLAG_IMAGE: u32 = 2;

    pub type Run = unsafe extern "C" fn(*const Compile, *mut Code, *mut *mut c_char) -> c_int;
    pub type FreeCode = unsafe extern "C" fn(*mut Code);
    pub type FreeMessages = unsafe extern "C" fn(*mut c_char);
}

pub struct Translator {
    run: abi::Run,
    free_code: abi::FreeCode,
    free_messages: abi::FreeMessages,
    _library: Library,
}

fn children(directory: &Path) -> impl Iterator<Item = PathBuf> {
    fs::read_dir(directory)
        .into_iter()
        .flatten()
        .filter_map(|entry| Some(entry.ok()?.path()))
}

fn newest_library(directory: &Path) -> Option<PathBuf> {
    children(directory)
        .filter(|path| {
            path.is_file()
                && path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("libvkd3d-shader.so."))
        })
        .max()
}

/// Steam keeps its runtimes beside the DLL's own directory. Prefer a stable
/// platform tree over a temporary one, then the newest.
fn runtime_libraries(dll: &Path) -> Vec<PathBuf> {
    let Some(common) = dll.parent().and_then(Path::parent) else {
        return Vec::new();
    };
    let architecture = if cfg!(target_pointer_width = "64") {
        "x86_64-linux-gnu"
    } else {
        "i386-linux-gnu"
    };
    let mut result = Vec::new();
    for runtime in ["_4", "_sniper", "_soldier", ""] {
        let mut found: Vec<_> = children(&common.join(format!("SteamLinuxRuntime{runtime}")))
            .flat_map(|tree| {
                [("files/lib", true), ("usr/lib", false)]
                    .map(|(lib, stable)| (stable, tree.join(lib).join(architecture)))
            })
            .filter_map(|(stable, lib)| Some(Reverse((stable, newest_library(&lib)?))))
            .collect();
        found.sort();
        result.extend(found.into_iter().map(|Reverse((_, path))| path));
    }
    result
}

/// Owned by the translator, so it must release both.
struct Output<'a> {
    translator: &'a Translator,
    code: abi::Code,
    messages: *mut c_char,
}

impl Drop for Output<'_> {
    fn drop(&mut self) {
        // SAFETY: each non-null pointer came from this library's compile call.
        unsafe {
            if !self.code.code.is_null() {
                (self.translator.free_code)(&mut self.code);
            }
            if !self.messages.is_null() {
                (self.translator.free_messages)(self.messages);
            }
        }
    }
}

impl Translator {
    pub fn load(dll: &Path) -> Result<Self> {
        let configured = std::env::var_os("FGVK_VKD3D_SHADER_PATH").filter(|p| !p.is_empty());
        let candidates = configured
            .into_iter()
            .chain(runtime_libraries(dll).into_iter().map(OsString::from))
            .chain([OsString::from("libvkd3d-shader.so.1")]);
        let mut last = None;
        for candidate in candidates {
            // SAFETY: the user's own system or Steam library, used only
            // through the declared interface.
            match unsafe { Self::open(&candidate) } {
                Ok(translator) => return Ok(translator),
                Err(error) => last = Some(error),
            }
        }
        Err(Error::new(format!(
            "no usable libvkd3d-shader.so.1: {}",
            last.map_or_else(String::new, |e| e.to_string())
        )))
    }

    unsafe fn open(path: &OsString) -> std::result::Result<Self, libloading::Error> {
        // SAFETY: forwarded from load. The library outlives its functions.
        unsafe {
            let library = Library::new(path)?;
            Ok(Self {
                run: *library.get(b"vkd3d_shader_compile")?,
                free_code: *library.get(b"vkd3d_shader_free_shader_code")?,
                free_messages: *library.get(b"vkd3d_shader_free_messages")?,
                _library: library,
            })
        }
    }

    /// Translate one validated container and check what comes back.
    pub fn run(
        &self,
        dxbc: &[u8],
        contract: Contract,
        format: u32,
        name: &str,
    ) -> Result<Vec<u32>> {
        let bindings: Vec<_> = [
            (
                abi::CBV,
                contract.uniforms,
                spirv::UNIFORMS,
                abi::FLAG_BUFFER,
            ),
            (abi::SAMPLER, contract.samplers, spirv::SAMPLERS, 0),
            (abi::SRV, contract.sampled, spirv::SAMPLED, abi::FLAG_IMAGE),
            (abi::UAV, contract.storage, spirv::STORAGE, abi::FLAG_IMAGE),
        ]
        .into_iter()
        .flat_map(|(kind, count, base, flags)| {
            (0..count).map(move |register| abi::Binding {
                kind,
                register_space: 0,
                register,
                visibility: abi::VISIBILITY_COMPUTE,
                flags,
                set: 0,
                binding: base + register,
                count: 1,
            })
        })
        .collect();
        let target = abi::Target {
            tag: abi::SPIRV_TARGET_INFO,
            next: ptr::null(),
            entry_point: ptr::null(),
            environment: abi::VULKAN_1_0,
            extensions: ptr::null(),
            extension_count: 0,
            parameters: ptr::null(),
            parameter_count: 0,
            dual_source_blending: false,
            swizzles: ptr::null(),
            swizzle_count: 0,
        };
        let interface = abi::Interface {
            tag: abi::INTERFACE_INFO,
            next: ptr::from_ref(&target).cast(),
            bindings: bindings.as_ptr(),
            binding_count: bindings.len() as u32,
            push_constants: ptr::null(),
            push_constant_count: 0,
            combined_samplers: ptr::null(),
            combined_sampler_count: 0,
            counters: ptr::null(),
            counter_count: 0,
        };
        let source_name = CString::new(name).unwrap_or_default();
        let info = abi::Compile {
            tag: abi::COMPILE_INFO,
            next: ptr::from_ref(&interface).cast(),
            source: abi::Code {
                code: dxbc.as_ptr().cast(),
                size: dxbc.len(),
            },
            source_type: abi::DXBC_TPF,
            target_type: abi::SPIRV_BINARY,
            options: ptr::null(),
            option_count: 0,
            log_level: abi::LOG_WARNING,
            source_name: source_name.as_ptr(),
        };
        let mut output = Output {
            translator: self,
            code: abi::Code {
                code: ptr::null(),
                size: 0,
            },
            messages: ptr::null_mut(),
        };
        // SAFETY: every borrowed input lives across this synchronous call.
        // The library fills the two outputs, which Output releases.
        let bytes = unsafe {
            let status = (self.run)(&info, &mut output.code, &mut output.messages);
            if status != 0 || output.code.code.is_null() {
                let detail = if output.messages.is_null() {
                    "".into()
                } else {
                    CStr::from_ptr(output.messages).to_string_lossy()
                };
                return Err(Error::new(format!("cannot translate {name}: {detail}")));
            }
            slice::from_raw_parts(output.code.code.cast::<u8>(), output.code.size)
        };
        let mut code = spirv::words(bytes)?;
        spirv::set_storage_format(&mut code, format)?;
        if spirv::validate(&code, contract)?.float16 {
            return Err(Error::new(format!("translated {name} requires FP16")));
        }
        Ok(code)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steam_runtimes_are_searched_in_order_of_stability() {
        let root = std::env::temp_dir().join(format!(
            "fgvk-translate-{}",
            std::time::UNIX_EPOCH.elapsed().unwrap().as_nanos()
        ));
        let library = |tree: &str, version: &str| {
            let directory = root.join("common").join(tree);
            fs::create_dir_all(&directory).unwrap();
            let path = directory.join(format!("libvkd3d-shader.so.{version}"));
            fs::write(&path, []).unwrap();
            path
        };
        let lib = if cfg!(target_pointer_width = "64") {
            "x86_64-linux-gnu"
        } else {
            "i386-linux-gnu"
        };
        let soldier = library(&format!("SteamLinuxRuntime_soldier/a/files/lib/{lib}"), "9");
        let temporary = library(&format!("SteamLinuxRuntime_sniper/z/usr/lib/{lib}"), "9");
        library(
            &format!("SteamLinuxRuntime_sniper/a/files/lib/{lib}"),
            "1.10",
        );
        let stable = library(
            &format!("SteamLinuxRuntime_sniper/a/files/lib/{lib}"),
            "1.12",
        );
        let found = runtime_libraries(&root.join("common/Lossless Scaling/Lossless.dll"));
        assert_eq!(found, [stable, temporary, soldier]);
    }
}
