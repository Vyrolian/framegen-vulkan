## What's new in framegen-vulkan v2.0.0

- **New renderer in Rust:** it replaces the C++ renderer for 64-bit games, 32-bit games and Flatpak apps. The launch option, profiles and install location stay the same. The C++ code remains in the source tree but is no longer shipped.
- **Target FPS:** set the frame rate you want, and the renderer generates only as many frames as it needs to hold it. Even pacing comes first, then as many real frames as possible. With NVIDIA Reflex on in the game, each real frame starts when it is due on screen.
- **New optical flow at 1440p:** on supported NVIDIA cards, 2560×1440 SDR games use a new model with neural HUD separation, from 2× to 5×. `FGVK_SLEET_FAST=0` selects its slower full quality.
- **Lossless Scaling:** select its `lsfg-vk` branch in Steam (**Properties** > **Betas**). It has the Vulkan models, the default branch only DirectX ones. The settings window refuses a DLL that is missing or lacks them, and `fgvk` shows an error window instead of starting a game with one.
- **VSync:** no generated frame is skipped. A D3D12 game no longer loses speed because it waits for the real frame that frame generation holds back. On a compositor with commit timing and a fixed refresh rate, each frame of a D3D12 game is also assigned to its own screen refresh, and the display times that the game asks for are followed, such as VSync at a fraction of the refresh rate.
- **Output route:** the **Compatibility** section, formerly Experimental, can force DMA-BUF or graphics queue output.
- **Reproducible builds:** two machines build every native package, and a release needs both files to be identical. [Build it yourself](https://github.com/Vyrolian/framegen-vulkan/blob/v2.0.0/README.md#reproducible-builds) and compare the checksum.
- **Removed:** Batch hold and Pacing correction. Old profiles still load and ignore them.
- **Licence:** the Rust renderer is GPL version 3 only. The rest stays version 3 or later.

### Tested hardware

All testing was on one NVIDIA RTX 4060 Laptop GPU. AMD is untested and may run some games without generated frames, and the AMD Anti-Lag support from 1.6.0 is not in the Rust renderer yet. On Intel, games run without generated frames. HDR on a real display is also untested. The settings window's **Capture analyzer** cannot read the new renderer's pacing logs yet. If 2.0.0 is worse for you, install v1.6.0 over it and please open an issue.

### Install

Download `framegen-vulkan-v2.0.0.zip` from this release and extract it.

For native Steam and other Linux apps, install or upgrade from the `native` folder:

```bash
cd framegen-vulkan-v2.0.0/native
./install
```

For Flatpak apps, run the extension installer from the `flatpak` folder, then configure each app using the [Flatpak setup guide](https://github.com/Vyrolian/framegen-vulkan/blob/v2.0.0/engine/docs/FLATPAK-GUIDE.md):

```bash
cd framegen-vulkan-v2.0.0/flatpak
./install-flatpak
```

### Uninstall

Native: close games using framegen-vulkan and run:

```bash
~/.local/bin/fgvk uninstall
```

The uninstaller asks separately whether to delete your profiles, settings, and diagnostics.

Flatpak: to uninstall the extension for runtime 26.08, close the apps using it and run:

```bash
flatpak uninstall --user org.freedesktop.Platform.VulkanLayer.fgvkrender//26.08
```

Repeat for each installed runtime branch. App overrides and profiles remain. [Flatpak removal and override cleanup](https://github.com/Vyrolian/framegen-vulkan/blob/v2.0.0/engine/docs/FLATPAK-GUIDE.md#uninstall-the-flatpak-extension)
