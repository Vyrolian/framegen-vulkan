## What's new in framegen-vulkan v2.1.0

- **Cheaper optical flow:** ordinary scenes at 2560×1440 SDR need about 0.25 ms less GPU time for each real frame than in 2.0.0, at 2× on an RTX 4060 Laptop GPU: 1.26 to 1.00 ms in the Cyberpunk 2077 benchmark, 1.68 to 1.50 ms in a fast camera turn. The pictures are the same except for at most 7 pixels of a frame by one brightness level.
- **One optical flow for everything:** the better model of 2.0.0 ran only at 2560×1440 without HDR. It now runs at every resolution and in HDR10, scRGB and 10-bit SDR, and the older, simpler models are gone. In recorded camera turns the generated frames are closer to the real ones than before. In very fast flicks at 1080p they can be less exact. On an RTX 4060 Laptop GPU a real frame needs about 0.7 ms for 1080p SDR (1.0 before), 1.5 ms for 1440p HDR10 (2.1 before), 1.9 ms for 4K SDR (4.0 before) and 2.9 ms for 4K HDR10 (4.3 before) of GPU time at 2×. GPUs without subgroups of 32, such as AMD cards before the RX 5000 series, can only use Lossless Scaling.
- **Optical flow beyond NVIDIA:** the same model now runs on AMD too, as accurately as on the RTX 4060 in tests on a Radeon 780M. It needs Vulkan 1.3. At 1080p on that chip it takes about as long as the old model, 2.2 instead of 2.1 ms.
- **D3D11 games without generated frames:** newer DXVK versions create a swapchain with a mutable format, which 2.0.0 refused. Those games, Genshin Impact among them, ran without frame generation.
- **Path of Exile 2 without generated frames:** in Vulkan mode the game also reads the images it shows, and 2.0.0 refused such games. They now get generated frames.
- **Dark tones in games with an sRGB swapchain**, Path of Exile 2 among them: generated frames now keep every colour value. In 2.0.0 they were rounded, by up to 7 of 255 steps in dark areas.
- **HDR and more games on AMD:** with a single graphics queue, only two image formats got generated frames. Now all supported ones do, HDR10 and scRGB included.
- **Switch the model in a running game:** a change between optical flow and Lossless Scaling, or of the `Lossless.dll` path, no longer needs a restart. FP16 still does.
- **DMA-BUF output:** it now also works on AMD and for X11 windows. X11 needs Xwayland 24.1 or later and uses it only when it is chosen in **Compatibility**. In-game VSync has to be off.
- **Higher multiplier while playing:** with graphics queue output, raising the multiplier in a running game sometimes did nothing until a restart or a resolution change. It now applies right away.

### Tested hardware

Games were tested on one NVIDIA RTX 4060 Laptop GPU only. On AMD, only test programs ran, on a Radeon 780M, and no game. The AMD Anti-Lag support from 1.6.0 is not in the Rust renderer yet. DMA-BUF output on AMD and X11 has not been tried in a game. The swapchain fixes for D3D11 games and Path of Exile 2 were checked with test programs that create the same kinds of swapchain. On Intel, games run without generated frames. HDR on a real display is untested. The settings window's **Capture analyzer** cannot read the renderer's pacing logs yet.

### Install

Download `framegen-vulkan-v2.1.0.zip` from this release and extract it.

For native Steam and other Linux apps, install or upgrade from the `native` folder:

```bash
cd framegen-vulkan-v2.1.0/native
./install
```

For Flatpak apps, run the extension installer from the `flatpak` folder, then configure each app using the [Flatpak setup guide](https://github.com/Vyrolian/framegen-vulkan/blob/v2.1.0/engine/docs/FLATPAK-GUIDE.md):

```bash
cd framegen-vulkan-v2.1.0/flatpak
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

Repeat for each installed runtime branch. App overrides and profiles remain. [Flatpak removal and override cleanup](https://github.com/Vyrolian/framegen-vulkan/blob/v2.1.0/engine/docs/FLATPAK-GUIDE.md#uninstall-the-flatpak-extension)
