## What's new in framegen-vulkan v1.5.0

framegen-vulkan now generates frames with its own optical flow and no longer needs Lossless Scaling. Lossless Scaling frame generation stays available as an option.

- **Built-in optical flow:** frame generation works without Lossless Scaling and is the default. On an RTX 4060 Laptop GPU at 1440p and 2×, it costs less GPU time than Lossless Scaling in Performance mode at 80% flow scale.
- **Steady HUDs and overlays:** the built-in optical flow detects static game overlays and never warps pixels across them.
- **Lossless Scaling is opt-in:** check **Use Lossless Scaling** in the settings window to use it. Its Flow scale, Performance mode and Lossless.dll settings appear under the checkbox and stay saved when it is turned off. Upgrading switches to the built-in optical flow; check **Use Lossless Scaling** to keep using Lossless.
- **Every frame shown with VSync:** in FIFO, every generated and real frame is shown in order instead of being skipped when the screen is busy.
- **No lingering backlog with VSync off:** after a hitch, a queued batch drops its unsent generated frames instead of staying behind for seconds.
- **Clean first frames:** a game that starts with frame generation on no longer shows generated frames built from empty history.
- **Low latency is always on:** just-in-time release at a cap is permanent and the **Low latency** checkbox is removed; existing `low_latency` keys are ignored.
- **Wayland swapchain recovery:** replacing a Wayland swapchain and recovering from rejected presents no longer waits on retired fences.

### Install

Download `framegen-vulkan-v1.5.0.zip` from this release and extract it.

For native Steam and other Linux apps, install or upgrade from the `native` folder:

```bash
cd framegen-vulkan-v1.5.0/native
./install
```

For Flatpak apps, run the extension installer from the `flatpak` folder, then configure each app using the [Flatpak setup guide](https://github.com/Vyrolian/framegen-vulkan/blob/v1.5.0/engine/docs/FLATPAK-GUIDE.md):

```bash
cd framegen-vulkan-v1.5.0/flatpak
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

Repeat for each installed runtime branch. App overrides and profiles remain. [Flatpak removal and override cleanup](https://github.com/Vyrolian/framegen-vulkan/blob/v1.5.0/engine/docs/FLATPAK-GUIDE.md#uninstall-the-flatpak-extension)
