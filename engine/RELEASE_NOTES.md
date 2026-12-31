## What's new in framegen-vulkan v2.7.0

- **Direct generation.** The built-in renderer can now draw the first generated frame straight into a screen image, saving a full-frame copy. Direct is the default and falls back to copying when needed. It can use up to three extra screen images. You can choose **Copy** under **Global settings**.
- **Separate copy queues.** For compute output, Auto prefers a spare video encode queue on supported NVIDIA drivers and a dedicated transfer queue on supported Mesa drivers. The encode queue only copies pixels. It does not record video.
- **Frame pacing.** At fixed 2× through 5×, the renderer uses GPU timestamps when available to measure when the first generated frame finishes. With multiple generated frames, it can present each one as it becomes due while the GPU finishes the rest, including with VSync.
- **Target FPS.** Set the FPS you want on screen. The renderer can generate up to four extra frames per game frame as the workload changes. Without exact simulation timing, Auto can raise the game cap again after as few as 16 consecutive frames with enough spare time. The manual game FPS limit now applies only to fixed multipliers. Target FPS can still add latency compared with a fixed multiplier.
- **Reflex and variable refresh rate.** In eligible Target FPS games with VSync off, FGVK can time the game's wake-up using its own GPU prediction. You can leave sleep timing to NVIDIA in **Global settings**. On Wayland, a missing refresh interval under VRR no longer switches off optimized waits when the display rate is already known.
- **HDR10.** On supported GPUs, the built-in renderer keeps HDR10 source images in their packed 10-bit format and can write compatible outputs directly, reducing memory traffic.
- **Settings for each GPU.** The new sidebar separates game profiles, global settings, the log analyzer and themes. Output, copy and pacing settings apply to all profiles on the selected GPU. The game still chooses its GPU. If you restrict a profile to a different GPU, frame generation stays off and the profile shows a warning.
- **Live readings and saved logs.** Enable **Live readings** in a game profile before launch. Open the log analyzer to compare the session with the last five seconds, check frame spacing, latency and copy times, or inspect a saved pacing log.
- **Upgrades.** The native installer keeps locally modified files beside their replacements under names such as `fgvk.saved-1`.

### Tested hardware

Development builds ran in Cyberpunk 2077 on an NVIDIA RTX 4060 Laptop GPU. AMD testing used test programs on a Radeon 780M. HDR on a physical display remains unverified.

### Install

Download `framegen-vulkan-v2.7.0.zip` from this release and extract it.

For native Steam and other Linux apps, run these commands to install or upgrade.

```bash
cd framegen-vulkan-v2.7.0/native
./install
```

For Flatpak apps, run the extension installer from the `flatpak` folder, then configure each app using the [Flatpak setup guide](https://github.com/Vyrolian/framegen-vulkan/blob/v2.7.0/engine/docs/FLATPAK-GUIDE.md).

```bash
cd framegen-vulkan-v2.7.0/flatpak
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

Repeat for each installed runtime branch. App overrides and profiles remain. [Flatpak removal and override cleanup](https://github.com/Vyrolian/framegen-vulkan/blob/v2.7.0/engine/docs/FLATPAK-GUIDE.md#uninstall-the-flatpak-extension)
