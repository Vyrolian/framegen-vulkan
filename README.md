# framegen-vulkan

framegen-vulkan (`fgvk`) is a Vulkan layer that brings frame generation to Linux, with a focus on even frame pacing and low latency. It generates frames with its own optical flow and needs no other software; Lossless Scaling frame generation is available as an option if you own it. It works with native Vulkan games, Zink, and with Proton games through DXVK and VKD3D-Proton.

## Features

- Built-in optical-flow frame generation that keeps game HUDs and overlays steady
- Optional Lossless Scaling frame generation with your own copy of Lossless Scaling
- Fixed frame generation multipliers from 2× to 5×, or a target FPS that generates only as many frames as it needs
- NVIDIA Reflex support in games that offer it
- Configurable FPS cap and an automatic cap based on refresh rate and multiplier
- Wayland, X11/Xwayland, and gamescope support
- Variable refresh rate (VRR) support
- HDR10 and scRGB frame generation
- One renderer in Rust for 64-bit games, 32-bit games and Flatpak apps

## Frame pacing vs NVIDIA Smooth Motion

Cyberpunk 2077, 2560×1440, RTX 4060 Laptop GPU, NVIDIA 620.85.02, 2× frame generation, Reflex enabled, tearing enabled, VRR disabled.

In these runs of the built-in benchmark, framegen-vulkan had **66% lower median midpoint error** and **0.6 ms lower median latency**. Both methods displayed about 170 FPS with no lost frames.

| Metric | framegen-vulkan | NVIDIA Smooth Motion |
|---|---:|---:|
| Game FPS | 85.04 | 84.55 |
| Displayed FPS | 170 | 169 |
| Midpoint error — median | **76 µs** | 226 µs |
| Midpoint error — P95 | **278 µs** | 515 µs |
| Midpoint error — P99 | **517 µs** | 714 µs |
| Real frame gap change — median | **0.11 ms** | 0.25 ms |
| Real frame gap change — P95 | **0.57 ms** | 0.97 ms |
| Real frame gap change — P99 | **1.22 ms** | 1.61 ms |
| Latency — median | **29.74 ms** | 30.34 ms |
| Latency — P95 | **35.90 ms** | 36.85 ms |
| Latency — P99 | **37.90 ms** | 39.03 ms |
| Lost frames | 0 | 0 |

- **Midpoint error** measures how far a generated frame appears from the exact midpoint between its two real neighbours.
- **Real frame gap change** measures how much the interval between consecutive real frames varies.
- **Latency** measures the time from the game's Reflex simulation start marker to presentation of the corresponding real frame on screen.

Each column shows the second of two consecutive runs on the same system with matching game settings. We recorded presentation times using Wayland feedback for framegen-vulkan development build `6bf1f305` on 31 December 2026 and Smooth Motion on 26 December 2026. Results vary by run, game, hardware and compositor. This comparison covers timing only.

## Installation

### Requirements

- Linux on x86_64 with a Vulkan 1.3 driver. Lossless Scaling also runs with Vulkan 1.2.
- For generated frames, a driver with `VK_EXT_swapchain_maintenance1` and a compute queue that can present. Games were tested on NVIDIA only.
- On AMD only test programs ran so far, on a Radeon 780M. The AMD driver usually offers a single graphics queue, which the game takes. The renderer therefore keeps one compute queue for itself and works through that alone, for SDR and HDR swapchains. Intel is treated the same way, but nothing was tested there. A card with a single compute queue may get no generated frames.
- Optional, only for Lossless Scaling frame generation: a purchased copy of Lossless Scaling installed through Steam, on the `lsfg-vk` branch (right-click it in Steam > **Properties** > **Betas**). That branch has the Vulkan models `fgvk` needs, the default branch only DirectX ones. `fgvk` reads `Lossless.dll` from that installation at runtime; enable it with **Use Lossless Scaling** in the settings window. [Lossless Scaling on Steam](https://store.steampowered.com/app/993090/Lossless_Scaling/)

### Install a release

Download `framegen-vulkan-vX.Y.Z.zip` from [GitHub Releases](https://github.com/Vyrolian/framegen-vulkan/releases) and extract it. It has two folders with their own installers: `native` for Steam and other Linux apps (built on Ubuntu 22.04, 64-bit and 32-bit Vulkan layers), and `flatpak` for Flatpak apps.

For native apps, run from the extracted folder. The installer uses `~/.local` and keeps existing profiles.

```bash
cd framegen-vulkan-vX.Y.Z/native
./install
```

For Flatpak apps, run the extension installer and follow the guide to configure each app. [Flatpak setup guide](engine/docs/FLATPAK-GUIDE.md)

```bash
cd framegen-vulkan-vX.Y.Z/flatpak
./install-flatpak
```

You can [build the native package yourself](#reproducible-builds) and compare it with the `native` folder.

Releases up to v1.1.0 ship separate `-linux.tar.xz` and `-flatpak.tar.xz` archives. The original v1.0.0 archives use `"./Install framegen-vulkan"` and `"./Install framegen-vulkan Flatpak Extensions"`.

### Uninstall

Close the games and apps using framegen-vulkan. For a native installation, run:

```bash
~/.local/bin/fgvk uninstall
```

If you still have the original v1.0.0 native package installed, run `~/.local/bin/fgvk-installer --uninstall`. Confirm removal. The native uninstaller asks separately whether to delete your profiles, settings, and diagnostics.

For the Flatpak extension on runtime 26.08, run and confirm:

```bash
flatpak uninstall --user org.freedesktop.Platform.VulkanLayer.fgvkrender//26.08
```

Repeat for each installed runtime branch. Your profiles and app overrides remain. [Flatpak removal and override cleanup](engine/docs/FLATPAK-GUIDE.md#uninstall-the-flatpak-extension)

### Build dependencies

A source build needs Rust 1.95 or newer with Cargo, a C compiler for linking, binutils, Python 3, Git, tar and xz. Cargo downloads the Rust crates at the versions pinned in `Cargo.lock`. No C++ compiler, CMake or Vulkan SDK is needed.

**Arch Linux and SteamOS with a writable root**

```bash
sudo pacman -S --needed base-devel git python rust
```

**Debian and Ubuntu**, with Rust from [rustup](https://rustup.rs/), because the packaged Rust is often too old

```bash
sudo apt install build-essential git python3 xz-utils curl
curl --proto '=https' -sSf https://sh.rustup.rs | sh
```

**Fedora**

```bash
sudo dnf install gcc binutils git python3 xz tar cargo
```

**openSUSE Tumbleweed**

```bash
sudo zypper install findutils gcc binutils git python3 xz tar gzip cargo
```

For the 32-bit renderer, also install the 32-bit C library and the 32-bit Rust target:

| Distribution | Packages |
| --- | --- |
| Arch Linux (multilib repository) | `lib32-glibc lib32-gcc-libs lib32-rust-libs` |
| Debian and Ubuntu | `gcc-multilib`, then `rustup target add i686-unknown-linux-gnu` |

### Build and install

Run these commands from the repository root.

```bash
cd engine
./scripts/package-local.sh --64-bit-only build/package/framegen-vulkan.tar.xz
mkdir -p build/package/x && tar -xf build/package/framegen-vulkan.tar.xz -C build/package/x
cd build/package/x && ./install
```

The installer puts everything under `~/.local`, keeps existing profiles, and prints the launch option. Close games using `fgvk` before updating. To update, run `./install` from the newer extracted package.

The original v1.0.0 package uses `~/.local/bin/fgvk-cli validate` for configuration checks.

To also build the 32-bit layer, omit `--64-bit-only`. [Building from source](engine/docs/BUILDING-FROM-SOURCE.md)

### Reproducible builds

Anyone can check that a release was built from the public source and nothing else. The native package of a commit is the same file, byte for byte, on every computer. The build runs in a container with a pinned Ubuntu image, pinned Ubuntu packages and a pinned Rust version, all listed in [`engine/release-toolchain.env`](engine/release-toolchain.env). It needs only Git and Podman or Docker.

```bash
git clone https://github.com/Vyrolian/framegen-vulkan
cd framegen-vulkan
engine/scripts/build-release.sh --commit vX.Y.Z my-build
mkdir unpacked
tar -xJf my-build/framegen-vulkan-vX.Y.Z-linux.tar.xz -C unpacked
diff -r unpacked framegen-vulkan-vX.Y.Z/native
```

The last folder is the `native` folder of the extracted release zip. `diff` prints nothing if both are the same. GitHub Actions does the same check: two machines build every release, and it is published only when both files are identical.

This covers the native package from v2.0.0 on. The Flatpak packages are built from the same source, but the Flatpak SDK has no pinned version, so their files can differ. A local `package-local.sh` build uses your own compiler and will not match either.

## Launch a game

1. Run `~/.local/bin/fgvk` to open Settings and create a game profile. You can also edit `~/.config/framegen-vulkan/conf.toml` directly and check it with `~/.local/bin/fgvk cli validate`.
2. Start the game through `fgvk` using the command for your launcher.

| Launcher | How |
| --- | --- |
| Steam (native or Proton) | Set `~/.local/bin/fgvk %command%` in Launch Options |
| Heroic or Lutris (native) | Use the full path to `~/.local/bin/fgvk` as the wrapper or command prefix |
| Heroic and other Flatpak apps | [Flatpak setup guide](engine/docs/FLATPAK-GUIDE.md) |
| gamescope (Steam) | `gamescope -- ~/.local/bin/fgvk %command%` |
| A desktop program | `~/.local/bin/fgvk /path/to/program` |

You can shorten `~/.local/bin/fgvk` to `fgvk` when `~/.local/bin` is on the `PATH` of the shell or launcher that starts the game.

`fgvk` uses the matching game profile or the default profile, marked `(default)` in the settings window. The layer stays inactive when neither applies.

For HDR in Proton on Wayland, add `PROTON_ENABLE_WAYLAND=1 DXVK_HDR=1` to the game’s launch options. To disable frame generation inside gamescope, set `FGVK_GAMESCOPE=0`.

## Documentation

- [Configuration](engine/docs/CONFIGURATION.md) and [all settings](engine/docs/CONFIGURATION-REFERENCE.md)
- [Troubleshooting](engine/docs/TROUBLESHOOTING.md) and [collecting diagnostics](engine/docs/COLLECT_DIAGNOSTICS.md)
- [Building from source](engine/docs/BUILDING-FROM-SOURCE.md) for SteamOS, 32-bit layers, Flatpak and Arch packages
- [Renderer specification](engine/docs/spec/README.md) and [code map](engine/docs/RENDERER-ARCHITECTURE.md)

## Credits

The built-in optical flow derives from [AMD FidelityFX](https://github.com/GPUOpen-LibrariesAndSDKs/FidelityFX-SDK) Optical Flow (MIT). The original project was **lsfg-vk**. **MAKO** forked its GPL-licensed v2 development tree, and **framegen-vulkan** forked MAKO. Each project has since taken its own direction. [lsfg-vk archive](https://git.lsfg-vk.dev/lsfg-vk-archive) · [MAKO](https://github.com/eugeniosegala/MAKO)

[Contributors](CONTRIBUTORS.md)

## Licence

framegen-vulkan is free software under the GNU General Public License version 3 or later. The exception is the Rust renderer in `engine/rust`, which every release contains and which is under version 3 only, with no later version. [Licence text](LICENSE)

The copyright and third-party notices document the copyright holders and the lsfg-vk lineage. [Copyright](COPYRIGHT.md) · [Third-party notices](THIRD_PARTY_NOTICES.md)

framegen-vulkan and its maintainer have no affiliation with Lossless Scaling.
