## What's new in framegen-vulkan v2.8.0

- **AMD presentation.** On supported RADV systems, FGVK now uses a second Vulkan device on the same GPU. This keeps unrelated game work from delaying frames that are ready to display. Auto tries it with Compute output and Auto, Transfer or Compute copies on Wayland, XWayland and Gamescope. You can turn it off under **Global settings → Frame output**.
- **Overlapping frame generation.** The separate device can start generating the next set of frames between presentations, including with Target FPS and VSync. This can help a busy GPU keep up. If it adds latency in lighter scenes, turn off **Overlap frame generation**.
- **AMD Anti-Lag.** Games that use Anti-Lag can now align input sampling with Target FPS. The game's own Anti-Lag FPS limit still applies. Live readings show estimated latency from input to submission and to the screen, and clear those estimates when the game turns Anti-Lag off.
- **VSync.** At fixed 3× and 5×, FGVK now avoids an extra wait when the output rate matches the display's refresh rate. This brings them in line with 2× and 4×.
- **Direct generation.** Lossless Scaling can now write the first generated frame directly to a compatible HDR10 display image. In Direct mode, you can set the total number of display images and how many to reserve for generated frames separately for each copy queue.
- **Live readings.** The log analyzer separates scheduled times, calls to the driver and confirmed display times. Compare the session with the last five seconds side by side. When display timestamps are unreliable, you can still check submission timing and GPU copy cost.
- **Compatibility.** Fixed Vulkan queue ownership and duplicate presentation fence submissions. Added support for games using color attachment feedback through Zink.

### Tested hardware

Development builds ran in Cyberpunk 2077 and Hades on an AMD Radeon 780M. HDR on a physical display remains unverified.

### Install

Download `framegen-vulkan-v2.8.0.zip` from this release and extract it.

For native Steam and other Linux apps, run these commands to install or upgrade.

```bash
cd framegen-vulkan-v2.8.0/native
./install
```

For Flatpak apps, run the extension installer from the `flatpak` folder, then configure each app using the [Flatpak setup guide](https://github.com/Vyrolian/framegen-vulkan/blob/v2.8.0/engine/docs/FLATPAK-GUIDE.md).

```bash
cd framegen-vulkan-v2.8.0/flatpak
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

Repeat for each installed runtime branch. App overrides and profiles remain. [Flatpak removal and override cleanup](https://github.com/Vyrolian/framegen-vulkan/blob/v2.8.0/engine/docs/FLATPAK-GUIDE.md#uninstall-the-flatpak-extension)
