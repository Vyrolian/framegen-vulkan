# Optional graphics integrations

Use the launch options below. Restart the game after changing layer activation.

## vkBasalt

fgvk blocks a system vkBasalt in its launches.

## Standalone framegen-vulkan with MangoHud

Install host MangoHud and Python 3 first. For native or Proton activation, add `MANGOHUD=1` to the launch option:

```text
MANGOHUD=1 ~/.local/bin/fgvk %command%
```

The launcher places MangoHud above framegen-vulkan, so it sees only the application's own presents: its FPS counter and frame-time graph show source frames, not generated output, and its overlay is part of the image framegen-vulkan interpolates. Below framegen-vulkan, MangoHud drew on every output inside the private present queue lock, which delayed outputs by about 1.3 ms and lengthened the game's acquires on a busy GPU. Host MangoHud is not enabled inside Flatpak or for a direct `flatpak run` command.

Native launch checks only the named `MangoHud.x86_64.json` and `MangoHud.x86.json` manifests in the standard XDG configuration/data locations. It verifies each layer's identity, architecture, library path and activation gates, resolves relative library paths, and stages only validated manifests under `$XDG_CACHE_HOME/framegen-vulkan/mangohud` (normally `~/.cache/framegen-vulkan/mangohud`). The directory is private to the user; concurrent launches are serialized during staging and unchanged files are not rewritten. Missing or invalid installations leave the game running without MangoHud and produce a diagnostic. The launcher never adds the host's full implicit-layer directory.

MangoHud reads its own configuration, normally `~/.config/MangoHud/MangoHud.conf`. Inherited `MANGOHUD_CONFIGFILE` and `MANGOHUD_CONFIG` values pass through unchanged.

## Gamescope WSI layer

Gamescope sets `ENABLE_GAMESCOPE_WSI=1` for the programs it starts. In that session the launcher keeps gamescope's WSI layer (`VK_LAYER_FROG_gamescope_wsi_x86_64`, and `VK_LAYER_FROG_gamescope_wsi_x86` when a 32-bit manifest exists) directly below framegen-vulkan. It links the `VkLayer_FROG_gamescope_wsi*.json` manifests into `$XDG_DATA_HOME/framegen-vulkan/gamescope-wsi/explicit_layer.d`, prepends that directory to `VK_LAYER_PATH`, and names each layer in `VK_INSTANCE_LAYERS` right after `VK_LAYER_FGVK_render`; when framegen-vulkan stays implicit, the layer names go first. The layer is explicit because the loader places implicit layers above every explicit one. As an implicit layer it sat above an explicit framegen-vulkan, took the game's HDR10 swapchain request first, and gave framegen-vulkan a swapchain it classed as sRGB. The chain is application → framegen-vulkan → gamescope WSI layer → driver, with MangoHud above framegen-vulkan when requested and the Steam overlay layers below the gamescope layer. Steam's pressure-vessel imports only directory entries, so a manifest file named in a path variable does not load. The layer provides the Xwayland bypass and the HDR colour spaces the game asks for, so it has to stay in the chain. The launcher logs the directory and its linked targets, or that the layer was not found. `DISABLE_GAMESCOPE_WSI=1` skips the layer. `FGVK_GAMESCOPE=0` starts the game without any launcher change. HDR under gamescope is not yet confirmed by a user run.

## NVIDIA presentation layer

The NVIDIA driver brings a presentation layer of its own, `VK_LAYER_NV_present`. `fgvk` keeps it if the variable that switches it on is set, the one under `enable_environment` in the driver's `nvidia_layers.json`. framegen-vulkan then changes nothing, whatever the profile says. It only writes its log, with the usual fields. Turn on **Pacing log** and **On-screen times** in the settings window for that. This isn't available inside Flatpak or for a direct `flatpak run` launch.

The launcher links `nvidia_layers.json` into `$XDG_DATA_HOME/framegen-vulkan/nvidia-present/implicit_layer.d`, adds that directory to `VK_IMPLICIT_LAYER_PATH` and names `VK_LAYER_FGVK_render` in `VK_INSTANCE_LAYERS`, so framegen-vulkan loads below that layer.

Once the launcher has set up recording, it skips the check for `Lossless.dll`. Recording keeps the game's Vulkan version, instance extensions and all queue counts unchanged.

## Support boundaries

| Integration | Support |
| --- | --- |
| Steam Vulkan FPS overlay | Desktop Mode native/Proton launches with **Disable Steam Overlay** off |
| MangoHud | Host games |
| NVIDIA presentation layer | Native and Proton launches; framegen-vulkan only records |
| XR Gaming / Breezy | Compatibility unvalidated |
| ReShade / OptiScaler through Proton | Game-specific; disable their Frame Generation |
| RenderDoc | Developer diagnostics only |
| OBS Vulkan Capture / other Vulkan layers | Unsupported |
| Other Frame Generation layers | Do not combine with framegen-vulkan |

## XR Gaming / Breezy

Gamescope effects and Vulkan-only mode use different paths. framegen-vulkan runs in a Gamescope session by default as an experimental path, and `FGVK_GAMESCOPE=0` turns it off. Compatibility with glasses is unvalidated.

For Anchor/Follow lag, compare framegen-vulkan alone, XR alone, and both. Record the XR effect off for 30 seconds, on for 30 seconds, then off again, keeping the scene and settings unchanged. Send the actual Breezy runtime archive with [framegen-vulkan diagnostics](COLLECT_DIAGNOSTICS.md).

## Game-local Proton integrations

For Windows ReShade or OptiScaler, keep the integration's documented DLL overrides and use your normal framegen-vulkan launch command. Disable its Frame Generation while framegen-vulkan handles generation. Compatibility varies by game.

## Troubleshooting and rollback

Disable the optional integration and restart if startup, effects, or pacing worsen. If the problem remains, follow [troubleshooting](TROUBLESHOOTING.md).

For implementation details, see [WSI isolation](WSI-ISOLATION.md).
