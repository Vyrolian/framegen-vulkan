# Building framegen-vulkan from source

This guide covers local development, source installation, and distributable Renderer packages.

Once cloned, run build and packaging commands from `engine/` unless a section says otherwise. Paths in the build-path table are relative to the repository root.

> [!IMPORTANT]
> If you are planning on compiling framegen-vulkan on SteamOS, check the direct-build prerequisites from the repository root, then run the installer if anything is missing:
>
> ```bash
> ./engine/scripts/install-steamos-build-tools.sh --check
> ./engine/scripts/install-steamos-build-tools.sh --install
> ```
>
> The installer restores the original SteamOS read-only state, initializes the official Arch and Holo keyrings, and reinstalls the native build packages without `--needed`. Some SteamOS images preserve Pacman's installed-package records while removing development files or the local keyring. The script prompts before the Pacman transaction and does not build or deploy framegen-vulkan.

SteamOS image updates can also leave X11, XCB and Wayland packages registered with Pacman while their development files are absent. The installer restores these with the compiler, the 32-bit C library, the shader tools and the Flatpak tools. Its `--check` mode reports missing commands and headers without changing the host. Rust comes from [rustup](https://rustup.rs/).

Already writable roots remain writable. Initially read-only roots are restored after the package transaction, including when it fails. SteamOS 3.9 provides `steamos-readonly` through its `steamos-alias` package, forwarding to `holo-readonly`; the installer accepts the command's `disabled` result with exit status 1.

## Prerequisites

[The README](../../README.md#build-dependencies) lists what a build needs, with the package names of each distribution: Rust 1.95 or newer, a C compiler for linking, binutils, Python 3, Git, tar and xz. No C++ compiler, CMake or Vulkan SDK is needed.

A few tasks need more:

| Task | Also needs |
| --- | --- |
| Flatpak extensions | `flatpak` and `flatpak-builder` |
| Arch package | `makepkg` and `fakeroot` |
| Reproducible release archive | Podman or Docker |
| Changing a shader | `glslangValidator` and `spirv-val` |
| `scripts/dev.sh check-device-create-sizes` | A C++ compiler for 32 and 64 bits, and the [Vulkan headers](#vulkan-headers) |
| `scripts/dev.sh test-scripts` | A C++ compiler, for the library that the launcher test preloads |

A package contains the renderer from `engine/rust`, built by [`build-release.sh`](../rust/build-release.sh) for each architecture into `lib` and `lib32`, and the settings window from `engine/fgvk-ui`.

## Choose the right build path

| Need | Entry point | Result |
| --- | --- | --- |
| Standalone Renderer archive | `engine/scripts/package-local.sh` | Tests and packages the host Renderer payload; does not publish |
| Complete local Renderer release-shaped set | `engine/scripts/package-local-release.sh` | Builds the host archive, Flatpak archive, verified Arch package, and `SHA256SUMS` natively without changing release pins or publishing; Linux only |
| Complete local release candidate | `engine/scripts/package-local-release.sh`, then `scripts/check-release-candidate.sh` with the host and Flatpak archives from `engine/out/` | Builds once from a clean pushed commit and checks the existing complete archives without a CI rebuild or installation |
| Public release | `scripts/publish-release.sh X.Y.Z` from the repository root | Publishes framegen-vulkan, records its checksums in `engine/renderer-release.json`, and synchronizes the Arch recipe |

`package-local-release.sh` writes under `engine/out/` and synchronizes a disposable Arch recipe. The complete local archives serve as release candidates. Publication separately applies version and pin commits and rebuilds public assets.

Packaging is native and Linux only: the packaging scripts exit with status 2 on other hosts. Flatpak packaging needs `flatpak` and `flatpak-builder` on the host, and Arch package verification needs `makepkg` and `fakeroot`; when one is missing, the script stops with an install hint.

The [`release-build`](../../.github/workflows/release-build.yml) GitHub Actions workflow builds and publishes releases. A manual run builds and checks everything without publishing. A pushed `vX.Y.Z` tag that matches `engine/VERSION` also publishes. Two machines build the native archive, and the workflow stops unless both files are identical. The Flatpak build has no network inside its sandbox: `package-flatpaks.sh` fetches the crates pinned in `Cargo.lock` first.

### Reproducible release archive

`engine/scripts/build-release.sh [--commit REF] [OUTPUT_DIRECTORY]` builds the native archive of a commit in a container with the toolchain pinned in [`engine/release-toolchain.env`](../release-toolchain.env). It uses Podman, or Docker when Podman is missing, and `FGVK_CONTAINER` chooses one. The same commit gives the same bytes on every computer. To check a release, compare the printed SHA-256 with the `.sha256` file on its page. The command ignores uncommitted changes.

`package-local.sh` builds the working tree with the compilers of this computer instead. It does not run the renderer and launcher tests: `scripts/dev.sh test` does. Two such builds of one clean commit match when the compiler, binutils, Rust and xz are the same, wherever the checkout is. The binaries need the glibc of this computer or newer, and `package-local.sh` warns when that is newer than Ubuntu 22.04's 2.35. An archive from a changed tree carries `.dirty.` and a digest in its build fingerprint.

`engine/scripts/publish-package.sh` and complete tester packages from `package-local-release.sh` build the host and Flatpak archives on the local host, with `flatpak-builder` for each declared runtime. To match the release baseline, use the [reproducible archive](#reproducible-release-archive). `package-local.sh` warns when `fgvk` needs a newer glibc.

## Vulkan headers

The build does not use them. The Rust crate `ash` declares Vulkan, at the version pinned in `Cargo.lock`. [`engine/vulkan-headers-revision.txt`](../vulkan-headers-revision.txt) names the official headers that `scripts/dev.sh check-device-create-sizes` compares the sizes of the device creation structures with. The script reads them from `engine/build/vulkan-headers/<revision>/`, or from the include folder that `FGVK_VULKAN_HEADERS_INCLUDE_DIR` names.

The `api_version` of the layer manifests describes the API that the layer supports. It does not follow the headers.

## Package contents

Distributable archives and Flatpak extensions include the project license, third-party notices, and asset-provenance record. Packaging fails if those files or another required payload entry is missing.

## Flatpak extension builds

From the monorepo root:

```bash
cd engine
./scripts/package-flatpaks.sh
```

The script verifies the renderer for 64-bit and 32-bit processes on every supported runtime and writes the archive under `engine/out/`.

[`runtime-versions.json`](../dist/flatpak/fgvk-render/runtime-versions.json) owns the ordered Freedesktop branches and LLVM SDK versions; the adjacent `org.freedesktop.Platform.VulkanLayer.fgvkrender.yml.in` owns the common manifest. After adding or retiring a branch, run from the monorepo root:

```bash
scripts/dev.sh generate-flatpak-runtimes
scripts/dev.sh check-flatpak-runtimes
```

The subcommands run `python3 scripts/generate-flatpak-runtimes.py` and its `--check` mode.

Generation updates Renderer manifests and the shell matrix, and removes retired generated manifests. Never edit generated outputs independently. Packaging and `scripts/dev.sh test-scripts` reject stale outputs without rewriting them.

The same catalogue drives the bundles and extension refresh. When it changes, build a complete current-source Flatpak archive; older archives may lack new branches. Installed components share no source-checkout dependency. Builds use the compiler and libraries of each runtime SDK.

## SteamOS Flatpak development cache

Reusable package data lives under `build/cache`; disposable staging lives under `build/work`. This shows how large both are:

```bash
./scripts/prune-build-cache.sh
```

For only the Flatpak cache and staging area, run:

```bash
./scripts/prune-steamos-flatpak-cache.sh
```

Neither script deletes anything. Remove the folders by hand if you need the space; later builds download what they need again.

Set `FGVK_BUILD_JOBS=4` to limit parallelism on a memory-constrained Deck.

## Build and install framegen-vulkan

[The README](../../README.md#build-and-install) has the commands. To build a specific release, check out its tag first with `git checkout tags/vX.Y.Z`.

Start a native game with `fgvk <command>`. The helper selects the private manifests of its installation, activates framegen-vulkan for that child, excludes competing frame generation layers, and defaults to SDR. Read [Loading and device setup](spec/layer.md) and [Optional graphics integrations](LAYER-CHAINING.md) before changing manifests or launch variables.

## Arch package maintenance

User installation, updates and removal are in the [Arch guide](../dist/arch/README.md). `engine/dist/arch/PKGBUILD` repackages the verified host archive; it provides and conflicts with `fgvk-renderer`, the identity reserved for a source-built alternative. Run recipe scripts from `engine/dist/arch/` unless a command specifies the repository root.

### Payload layout

The package installs:

- `fgvk` into `/usr/bin` for Settings, game launches and `fgvk cli`.
- the private helpers `fgvk-launch` and `fgvk-cli` into `/usr/libexec/framegen-vulkan`.
- the 64-bit Vulkan layers into `/usr/lib` and the 32-bit layers into `/usr/lib32`.
- the public implicit-layer manifest into `/usr/share/vulkan/implicit_layer.d`, gated by `ENABLE_FGVK`.
- the private manifest used by `fgvk` into `/usr/share/framegen-vulkan/vulkan/implicit_layer.d`.
- license texts into `/usr/share/licenses/framegen-vulkan-bin`.
- `ASSET_PROVENANCE.md`, the version file, and the upstream checksum manifest into `/usr/share/doc/framegen-vulkan-bin`.

The package deliberately excludes:

- `libexec/framegen-vulkan/fgvk-installer` and the `./install` script, which form the user-local installer and target `~/.local`.
- the archive's `README.txt`, which documents the user-local installer flow that this package does not provide.

Two details differ from the archive layout: the archived `share/doc/framegen-vulkan/*` files are installed under `/usr/share/licenses/framegen-vulkan-bin/` and `/usr/share/doc/framegen-vulkan-bin/`, and shared libraries are installed as mode `0755` instead of the archive's `0644`, following Arch convention. Content hashes are unaffected, so the checksum manifest still matches.

### Release pins

Before the first public framegen-vulkan release, the public pin and the Arch recipe’s download source are empty. Use `scripts/dev.sh package-renderer-local-release` to build from the current checkout. Published releases use `vX.Y.Z` tags.

The publisher pins the verified host archive in `engine/renderer-release.json`, runs `sync-release-pin.py` (resetting `pkgrel` to 1 for a new version), and checks it with `check-release-pin.sh`. `verify-release-package.sh` packages that exact local archive and retains the verified `.pkg.tar.zst` for publication and checksum recording. The archive manifest owns payload membership; do not maintain a second list.

The verifier checks every ELF's architecture and direct `DT_NEEDED` dependencies against `.PKGINFO`; a new shared-library dependency requires a reviewed package dependency and soname mapping. Dynamically opened libraries still need Arch launch testing.

For a packaging-only fix, leave `pkgver` and `sha256sums` unchanged and increment `pkgrel`. Run `scripts/dev.sh check-arch-package` from the repository root before committing. `check-release-pin.sh` also runs in `scripts/dev.sh test-scripts` and fails when `pkgver`, the source URL, or `sha256sums` drifts from `engine/renderer-release.json`.

### AUR publication

This repository owns the reviewed `PKGBUILD` and publishes its verified binary package on GitHub, but the release publisher does not push to the AUR. An AUR package needs its own package repository, generated `.SRCINFO`, and maintainer credentials; those are separate publication and trust boundaries. If it is published later, generate `.SRCINFO` from this exact recipe after each synchronized Renderer release instead of maintaining a second independent pin.

### Verification

- `makepkg` verifies the release archive against `sha256sums` before packaging.
- Renderer publication runs `verify-release-package.sh` after synchronizing the recipe, uploads that exact verified package, records its checksum in release metadata, and refuses to consider the release complete if the asset is missing or differs from the recorded checksum.
- The build wrapper rejects a stale or renamed package unless its filename, `.PKGINFO` name/version/architecture, embedded `framegen-vulkan-version.txt`, synchronized recipe, and source archive checksum all agree.
- The build wrapper rejects a new or undeclared ELF dependency in the CLI or either Renderer role. It also rejects an ELF with the wrong 32-bit or 64-bit class for its package path.
- Every payload file this package installs has the same SHA-256 as its entry in `framegen-vulkan-install-manifest.txt`. The recipe verifies the complete archive manifest, packages every supported entry instead of maintaining a second payload allowlist, and fails on unsafe or unsupported paths. The manifest is installed unchanged at `/usr/share/doc/framegen-vulkan-bin/framegen-vulkan-install-manifest.txt` so the claim can be re-checked. The only manifest entries without a matching installed file are `libexec/framegen-vulkan/fgvk-installer` and desktop entries, both excluded by design.
- A Vulkan loader run with `VK_IMPLICIT_LAYER_PATH` pointed at each packaged manifest directory discovers and activates `VK_LAYER_FGVK_render` for the public set, and the matching layer for each private directory, with the relative `library_path` values resolving to `/usr/lib` and `/usr/lib32`.
- `bash -n PKGBUILD`, `sh -n framegen-vulkan-bin.install`, and `./check-release-pin.sh` all pass.
