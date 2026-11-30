## What's new in framegen-vulkan v1.5.1

framegen-vulkan v1.5.1 makes generated frames cheaper and opens a larger, blue settings window.

- **Cheaper frame generation:** generated frames are written straight into per-slot output images, removing one full-frame GPU copy per generated frame (about 75 µs at 1440p), and unchanged HUD regions are no longer recomputed. Output is identical.
- **Larger settings window:** `fgvk` opens at 540×760 instead of 460×660.
- **Blue by default:** a fresh settings window uses Catppuccin Mocha with the Blue accent instead of Mauve. A saved accent is kept.

### Install

Download `framegen-vulkan-v1.5.1.zip` from this release and extract it.

For native Steam and other Linux apps, install or upgrade from the `native` folder:

```bash
cd framegen-vulkan-v1.5.1/native
./install
```

For Flatpak apps, run the extension installer from the `flatpak` folder, then configure each app using the [Flatpak setup guide](https://github.com/Vyrolian/framegen-vulkan/blob/v1.5.1/engine/docs/FLATPAK-GUIDE.md):

```bash
cd framegen-vulkan-v1.5.1/flatpak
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

Repeat for each installed runtime branch. App overrides and profiles remain. [Flatpak removal and override cleanup](https://github.com/Vyrolian/framegen-vulkan/blob/v1.5.1/engine/docs/FLATPAK-GUIDE.md#uninstall-the-flatpak-extension)
