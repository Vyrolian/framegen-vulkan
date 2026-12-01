## What's new in framegen-vulkan v1.5.2

framegen-vulkan v1.5.2 turns batch hold on by default and keeps on-time frames with VSync off.

- **Batch hold on by default:** each output batch starts about 2 ms after its frames are ready, phase-locked to the batch cadence, so generated frames stay evenly spaced (at 4×, 99% of frames on screen for exactly one refresh). New installs and profiles without a saved `batch_hold` use it; a saved value is kept.
- **No lingering backlog with VSync off, without dropping on-time frames:** generated frames are dropped only when a batch is already stale when it starts, so IMMEDIATE and MAILBOX show every on-time frame.

### Install

Download `framegen-vulkan-v1.5.2.zip` from this release and extract it.

For native Steam and other Linux apps, install or upgrade from the `native` folder:

```bash
cd framegen-vulkan-v1.5.2/native
./install
```

For Flatpak apps, run the extension installer from the `flatpak` folder, then configure each app using the [Flatpak setup guide](https://github.com/Vyrolian/framegen-vulkan/blob/v1.5.2/engine/docs/FLATPAK-GUIDE.md):

```bash
cd framegen-vulkan-v1.5.2/flatpak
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

Repeat for each installed runtime branch. App overrides and profiles remain. [Flatpak removal and override cleanup](https://github.com/Vyrolian/framegen-vulkan/blob/v1.5.2/engine/docs/FLATPAK-GUIDE.md#uninstall-the-flatpak-extension)
