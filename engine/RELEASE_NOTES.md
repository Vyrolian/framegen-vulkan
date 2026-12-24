## What's new in framegen-vulkan v2.3.0

- **Clearer moving text, thin objects and interface:** the optical flow now checks each fitted motion in finer pictures and takes over a better one from its neighbours. In 441 of 473 recorded test frames the generated picture looks closer to the real one, measured as LPIPS, in one nearly still picture clearly worse. At 1440p and 2× it costs 0.07 to 0.13 ms for each real frame on an RTX 4060 Laptop GPU, and 0.3 to 0.7 ms on a Radeon 780M. Large tears in fast turns remain. Besides the test programs it has run in one short session of Genshin Impact so far, at 2× and 4×.
- **Crosshairs:** a lone, thin crosshair could vanish from generated frames in fast turns, most of all when the game draws it as the inverse of the scene. The optical flow now remembers strokes that stay in place while the scene moves. In a Minecraft recording 49 of 55 generated frames keep the crosshair (19 before). Ordinary scenes cost the same, very fast turns up to 0.1 ms more on an RTX 4060 Laptop GPU.
- **Steadier frames in BGRA and HDR10 games:** the Rust renderer sent only two image formats over its faster output, RGBA8 and 16-bit float. All others, among them OpenGL games through Zink such as Minecraft, and HDR10, used an older path that generates on a separate compute queue. With a busy GPU those frames were ready up to 2 ms late. All formats now use the faster output.
- **32-bit games on NVIDIA:** they now use the faster output too, and DMA-BUF where it is needed. Both were limited to 64-bit games.
- **Better fallback:** if the faster output is not possible, the renderer now tries DMA-BUF, on Wayland and X11, and then the graphics queue alone. Before, the last fallback generated on a separate compute queue. With a busy GPU its frames were 1 to 2 ms late, and with a full one 7 to 10 ms. On the graphics queue it is 0.1 to 1.2 ms.
- **DMA-BUF with VSync:** DMA-BUF output now also works with in-game VSync on, on Wayland and X11. Before, those games went back to the driver. It uses commit timing where the desktop has it, and it does not need the `fifo-v1` protocol.
- **Laptops with two GPUs:** if the desktop draws on another GPU than the game, DMA-BUF output lost about half of the frames. Those games now go back to the driver, which loses none.
- **DMA-BUF output on Wayland:** a game could rarely freeze while starting with it.
- **Target output rate with VSync:** after a long stall of the GPU, a frame could be planned ahead of the one before it. A formal proof found this, it was never seen in a game.

### Tested hardware

This version ran for about three minutes in Genshin Impact, at 2× and 4×, and before its last optical flow change also in Minecraft, both on an NVIDIA RTX 4060 Laptop GPU. On a Radeon 780M it ran in test programs only. The new output for 32-bit games and DMA-BUF with VSync have not been tried in a game. GPUs without subgroups of 32, such as AMD cards before the RX 5000 series, can only use Lossless Scaling. The AMD Anti-Lag support from 1.6.0 is not in the Rust renderer yet. DMA-BUF output on AMD and X11 has not been tried in a game. On Intel, games run without generated frames. HDR on a real display is untested. The settings window's **Capture analyzer** cannot read the renderer's pacing logs yet.

### Install

Download `framegen-vulkan-v2.3.0.zip` from this release and extract it.

For native Steam and other Linux apps, install or upgrade from the `native` folder:

```bash
cd framegen-vulkan-v2.3.0/native
./install
```

For Flatpak apps, run the extension installer from the `flatpak` folder, then configure each app using the [Flatpak setup guide](https://github.com/Vyrolian/framegen-vulkan/blob/v2.3.0/engine/docs/FLATPAK-GUIDE.md):

```bash
cd framegen-vulkan-v2.3.0/flatpak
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

Repeat for each installed runtime branch. App overrides and profiles remain. [Flatpak removal and override cleanup](https://github.com/Vyrolian/framegen-vulkan/blob/v2.3.0/engine/docs/FLATPAK-GUIDE.md#uninstall-the-flatpak-extension)
