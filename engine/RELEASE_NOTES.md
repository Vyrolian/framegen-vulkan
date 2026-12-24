## What's new in framegen-vulkan v2.2.0

- **Cheaper optical flow outside 1440p:** 2.1.0 stretched every other resolution to 2560×1440 and back. The optical flow now draws at the game's own size. At 2× a real frame needs about 0.7 ms of GPU time at 1080p SDR on an RTX 4060 Laptop GPU (1.2 in 2.1.0) and 1.9 ms at 4K SDR (2.1). On a Radeon 780M it is 2.2 ms at 1080p (4.1) and 5.2 ms at 4K (5.9). The pictures are about as good as before. In very fast camera turns at 1080p, the strip that the turn uncovers at the edge of the screen can wobble a little more.
- **HDR:** the optical flow now also works on the full-size HDR picture. At 1440p that costs about the same as before. At 4K it costs more than in 2.1.0: 3.2 instead of 2.5 ms on the RTX 4060 Laptop GPU and 10.8 instead of 7.8 ms on the Radeon 780M.
- **Nothing changes at 1440p SDR:** the generated frames are the same, bit for bit.

### Tested hardware

This version ran in test programs only, on an NVIDIA RTX 4060 Laptop GPU and a Radeon 780M, and not yet in a game. Earlier versions were tested in games on the RTX 4060 Laptop GPU only. GPUs without subgroups of 32, such as AMD cards before the RX 5000 series, can only use Lossless Scaling. The AMD Anti-Lag support from 1.6.0 is not in the Rust renderer yet. DMA-BUF output on AMD and X11 has not been tried in a game. On Intel, games run without generated frames. HDR on a real display is untested. The settings window's **Capture analyzer** cannot read the renderer's pacing logs yet.

### Install

Download `framegen-vulkan-v2.2.0.zip` from this release and extract it.

For native Steam and other Linux apps, install or upgrade from the `native` folder:

```bash
cd framegen-vulkan-v2.2.0/native
./install
```

For Flatpak apps, run the extension installer from the `flatpak` folder, then configure each app using the [Flatpak setup guide](https://github.com/Vyrolian/framegen-vulkan/blob/v2.2.0/engine/docs/FLATPAK-GUIDE.md):

```bash
cd framegen-vulkan-v2.2.0/flatpak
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

Repeat for each installed runtime branch. App overrides and profiles remain. [Flatpak removal and override cleanup](https://github.com/Vyrolian/framegen-vulkan/blob/v2.2.0/engine/docs/FLATPAK-GUIDE.md#uninstall-the-flatpak-extension)
