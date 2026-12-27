## What's new in framegen-vulkan v2.6.0

- **Lower latency without VSync.** The renderer now copies finished frames into their screen images ahead of time and presents them when they are due. This works at every multiplier and with an FPS target, on NVIDIA and AMD. In a test program at 2× to 5×, real frames were ready 0.5 to 1.4 ms sooner on an RTX 4060 Laptop GPU. In Cyberpunk 2077 they reached the screen about 0.13 ms sooner.
- **Far fewer lost frames on a busy AMD GPU.** The game's next work can no longer get in front of a frame that is due. In a test program on a Radeon 780M at 85 FPS and 2× with a full GPU, 6 instead of 118 of 1,176 frames were lost, and real frames were ready 3.4 ms sooner. This needs Wayland with explicit synchronization and Mesa 25 or newer. Elsewhere on AMD nothing changes.
- **Pacing for frames copied ahead.** The renderer measures how long the driver takes to present real and generated frames and corrects for the difference. In Cyberpunk 2077 on the RTX 4060 Laptop GPU, generated frames were typically 75 to 80 µs off the exact middle. That is a little more than the 50 µs of 2.5.0, the price of the lower latency. With an FPS cap or at low frame rates the difference can be larger.
- **Games with their own FPS limiter.** Without Reflex, the renderer could misjudge when such a game should start its next frame, and slow it down or let input lag grow when the load changed. It now follows the pace of the game.
- **Steadier FPS targets.** A steady game could get three outputs for one frame and one for the next. The renderer now counts from the moment the game hands over a frame.
- **Mesa present mode setting.** If `MESA_VK_WSI_PRESENT_MODE` forces a present mode, the renderer now paces frames for it.
- **Window changes.** Built-in frame generation is set up with the first frame, so a resize that replaces the swapchain several times no longer sets it up each time.

### Tested hardware

The copies ahead of time were tested with test programs on an NVIDIA RTX 4060 Laptop GPU and a Radeon 780M, against a simulated display. Development builds with the same rules also ran in Cyberpunk 2077 on the RTX 4060. No game on AMD and nothing on X11 has been tested with this change yet. The change for games with their own FPS limiter was tested in simulations and against recorded game sessions. HDR on a physical display remains untested. Built-in frame generation needs 32-lane subgroups. On Intel, games run without generated frames.

### Install

Download `framegen-vulkan-v2.6.0.zip` from this release and extract it.

For native Steam and other Linux apps, run these commands to install or upgrade.

```bash
cd framegen-vulkan-v2.6.0/native
./install
```

For Flatpak apps, run the extension installer from the `flatpak` folder, then configure each app using the [Flatpak setup guide](https://github.com/Vyrolian/framegen-vulkan/blob/v2.6.0/engine/docs/FLATPAK-GUIDE.md).

```bash
cd framegen-vulkan-v2.6.0/flatpak
./install-flatpak
```

### Uninstall

Close games using framegen-vulkan before removing the native installation.

```bash
~/.local/bin/fgvk uninstall
```

The uninstaller asks separately whether to delete your profiles, settings, and diagnostics.

Close the Flatpak apps using the extension before removing it for runtime 26.08.

```bash
flatpak uninstall --user org.freedesktop.Platform.VulkanLayer.fgvkrender//26.08
```

Repeat for each installed runtime branch. App overrides and profiles remain. [Flatpak removal and override cleanup](https://github.com/Vyrolian/framegen-vulkan/blob/v2.6.0/engine/docs/FLATPAK-GUIDE.md#uninstall-the-flatpak-extension)
