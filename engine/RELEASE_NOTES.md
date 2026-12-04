## What's new in framegen-vulkan v1.6.0

- **Per-game settings:** choose the frame generation backend, Lossless Scaling DLL and precision for each profile. Existing global values still apply when a profile has no override. FP32 is the factory default. New profiles carry over the selected profile's FP16 setting and use factory settings for everything else.
- **Pacing:** Batch hold and Pacing correction are in the profile's Experimental section and default to Off. With Batch hold off, early generated frames are spread between real frames. When an output batch joins one already in progress, it preserves the scheduled slots.
- **Live readings:** the settings window can show FPS, skipped frames, presentation modes and latency without a pacing capture. On native Wayland, latency starts at the game's simulation marker when available and falls back to its Vulkan present call.

### Install

Download `framegen-vulkan-v1.6.0.zip` from this release and extract it.

For native Steam and other Linux apps, install or upgrade from the `native` folder:

```bash
cd framegen-vulkan-v1.6.0/native
./install
```

For Flatpak apps, run the extension installer from the `flatpak` folder, then configure each app using the [Flatpak setup guide](https://github.com/Vyrolian/framegen-vulkan/blob/v1.6.0/engine/docs/FLATPAK-GUIDE.md):

```bash
cd framegen-vulkan-v1.6.0/flatpak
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

Repeat for each installed runtime branch. App overrides and profiles remain. [Flatpak removal and override cleanup](https://github.com/Vyrolian/framegen-vulkan/blob/v1.6.0/engine/docs/FLATPAK-GUIDE.md#uninstall-the-flatpak-extension)
