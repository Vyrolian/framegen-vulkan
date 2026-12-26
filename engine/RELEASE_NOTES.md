## What's new in framegen-vulkan v2.5.0

- **Steadier frame generation at a fixed multiplier.** The renderer follows the last four frames the GPU finished. If several frames finish close together after a slowdown, it keeps the finished frames and their generated partners in order.
- **Faster recovery with VSync.** On desktops that support commit timing, a game could stay at its loading-screen frame rate long after the GPU caught up. The renderer now checks for finished frames while it waits for a free image. It also spreads generated frames across the extra refresh when a real frame stays on screen longer.
- **Less input lag without Reflex.** Some games wait for the GPU themselves and still have work to do before sending the next frame. The renderer measures how late those games can start a frame, adjusts when the load changes and takes over again if the game stops waiting. In a test program on an RTX 4060 Laptop GPU with varying work each frame, the delay from frame start to display fell from 52 to 36 ms at the same frame rate. Finding the right time can cost a little FPS.
- **AMD Anti-Lag 2 with frame generation.** The renderer can now hold the game just before it reads input through `VK_AMD_anti_lag`, including in D3D12 games that use Anti-Lag 2 through vkd3d-proton. It also allows for late driver wakeups on AMD when VSync is off.
- **NVIDIA Smooth Motion recording.** On native and Proton launches, `fgvk` can now [record the NVIDIA presentation layer](https://github.com/Vyrolian/framegen-vulkan/blob/v2.5.0/engine/docs/LAYER-CHAINING.md#nvidia-presentation-layer) while the driver generates the frames. Use `FGVK_REFLEX=0` to compare with Reflex disabled.
- **Optical flow and the HUD.** At a scene cut the HUD follows the selected frame, so a disappearing mark no longer fades back in. We also fixed reads past the edges of partial tiles and corrected how the motion search handles HDR colours and tied matches.
- **Window changes and game exit.** Replacing a swapchain releases waits that belonged to the old one. The renderer also handles stale Reflex markers and limits how long it waits for GPU work during shutdown.
- **Settings and upgrades.** The settings window checks numeric edits and handles profile changes while the window is open. A 64-bit-only upgrade preserves an existing 32-bit installation.

### Tested hardware

Game testing during development included Cyberpunk 2077 on an NVIDIA RTX 4060 Laptop GPU. AMD testing used test programs on a Radeon 780M. Anti-Lag 2 still needs testing in games. The final optical flow changes have had shader and software checks only. HDR on a physical display remains untested. Built-in frame generation needs 32-lane subgroups. On Intel, games run without generated frames.

### Install

Download `framegen-vulkan-v2.5.0.zip` from this release and extract it.

For native Steam and other Linux apps, run these commands to install or upgrade.

```bash
cd framegen-vulkan-v2.5.0/native
./install
```

For Flatpak apps, run the extension installer from the `flatpak` folder, then configure each app using the [Flatpak setup guide](https://github.com/Vyrolian/framegen-vulkan/blob/v2.5.0/engine/docs/FLATPAK-GUIDE.md).

```bash
cd framegen-vulkan-v2.5.0/flatpak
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

Repeat for each installed runtime branch. App overrides and profiles remain. [Flatpak removal and override cleanup](https://github.com/Vyrolian/framegen-vulkan/blob/v2.5.0/engine/docs/FLATPAK-GUIDE.md#uninstall-the-flatpak-extension)
