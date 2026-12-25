## What's new in framegen-vulkan v2.4.0

- **Less input lag in native Vulkan games without NVIDIA Reflex:** the renderer now waits before the game reads your input, not after. In a test program with a full GPU, a frame goes to the screen 19 instead of 26 ms after it starts at about 95 FPS, and 35 instead of 52 ms at about 50 FPS. With an idle GPU and a limit of 120 it is 11 instead of 15 ms. This needs an FPS cap or a known refresh rate. Stutters caused by the CPU show more than before, as they do with Reflex. `FGVK_HOLD=acquire` brings the old behaviour back. D3D games are not affected.
- **No more missing generated frames at a full GPU:** a native Vulkan game could get into a rhythm where every second real frame had no generated one. In one Path of Exile 2 session about a quarter was missing. In a later session of 8.5 minutes none was. In such moments a frame can reach the screen up to 9 ms later than before, because the generated one is shown first.
- **FPS cap with NVIDIA Reflex in native Vulkan games:** games such as Path of Exile 2 were held twice, by Reflex and by the renderer. In a test program a frame now goes to the screen 13 instead of 27 ms after it starts at a cap of 65, and 23 instead of 64 ms at a cap of 30.
- **Games that switch Reflex on but do not use it:** nothing held such a game, and frames queued up at a full GPU. Path of Exile 2 does this while its window has no focus. The renderer now takes over until the game uses Reflex again. In a test program it is 18 instead of 30 ms at about 103 FPS.
- **Reflex after a change of the window:** the renderer forgot the Reflex setting when a game recreated its swapchain, for example right after starting.
- **Older Vulkan games:** native games that ask for Vulkan 1.0 or 1.1 got no generated frames at all. Now they do, on a GPU and driver with Vulkan 1.3.
- **No crash when a game closes:** a game that quit without cleaning up its Vulkan swapchain could crash while it ended, most often OpenGL games through Zink. In test programs 10 of 40 runs crashed before, and none of 88 now.
- **Faster clears on NVIDIA:** clearing the images that a game draws into takes about 30 % less time. Most games clear them once per frame at most and will not notice.

### Tested hardware

On an NVIDIA RTX 4060 Laptop GPU this version ran for 8.5 minutes in Path of Exile 2 and for over 20 minutes in Minecraft through Zink, before the fix for closing games. That fix and a tidy-up of the code after it ran in test programs only. The changes since 2.3.0 have not been tried on AMD. GPUs without subgroups of 32, such as AMD cards before the RX 5000 series, can only use Lossless Scaling. The AMD Anti-Lag support from 1.6.0 is not in the Rust renderer yet. DMA-BUF output on AMD and X11, and with VSync, has not been tried in a game. On Intel, games run without generated frames. HDR on a real display is untested. The settings window's **Capture analyzer** cannot read the renderer's pacing logs yet.

### Install

Download `framegen-vulkan-v2.4.0.zip` from this release and extract it.

For native Steam and other Linux apps, install or upgrade from the `native` folder:

```bash
cd framegen-vulkan-v2.4.0/native
./install
```

For Flatpak apps, run the extension installer from the `flatpak` folder, then configure each app using the [Flatpak setup guide](https://github.com/Vyrolian/framegen-vulkan/blob/v2.4.0/engine/docs/FLATPAK-GUIDE.md):

```bash
cd framegen-vulkan-v2.4.0/flatpak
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

Repeat for each installed runtime branch. App overrides and profiles remain. [Flatpak removal and override cleanup](https://github.com/Vyrolian/framegen-vulkan/blob/v2.4.0/engine/docs/FLATPAK-GUIDE.md#uninstall-the-flatpak-extension)
