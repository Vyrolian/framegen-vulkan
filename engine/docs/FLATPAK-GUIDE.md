# Flatpak guide

Complete the steps below for each app. Installing the native Renderer or creating a profile alone does not prepare a Flatpak.

## Prepare a Renderer profile

In `~/.config/framegen-vulkan/conf.toml`, set `active_in` to the game's executable, such as `Game.exe` or `dolphin-emu`, and enable the features you want. Match the executable, not the Flatpak application ID.

The default optical flow uses the shaders bundled with the Renderer and needs nothing else. For Lossless Scaling, set `optical_flow = false` and `dll` to the absolute path of `Lossless.dll` from the `lsfg-vk` branch of Lossless Scaling in Steam.

## Identify the application and runtime

List apps:

```bash
flatpak list --app --columns=application,name,runtime
```

Replace Dolphin's ID below with your app's ID. Keep this terminal open for the remaining commands:

```bash
appid=org.DolphinEmu.dolphin-emu
flatpak info --show-runtime "$appid"
```

framegen-vulkan provides a Freedesktop **26.08** extension on x86_64 with 64-bit and 32-bit game layers.

For KDE/GNOME runtimes, inspect the metadata:

```bash
fgvk_app_runtime=$(flatpak info --show-runtime "$appid")
flatpak info --show-metadata "$fgvk_app_runtime"
```

Check for `26.08` in the `version=` or `versions=` entry under `[Extension org.freedesktop.Platform.VulkanLayer]`.

## Packaged extensions

Download and extract `framegen-vulkan-v<version>.zip` from the matching release and open its `flatpak` folder (releases up to v1.1.0: `framegen-vulkan-v<version>-flatpak.tar.xz`). You can also [build the bundle locally](BUILDING-FROM-SOURCE.md#choose-the-right-build-path). Run the installer from the extracted folder, then prepare each app below.

```bash
./install-flatpak
```

The original v1.0.0 archive has the suffix `-flatpaks.tar.xz` and uses `"./Install framegen-vulkan Flatpak Extensions"`.

The installer pins the selected user extension so automatic cleanup keeps it even if Flatpak considers it unused. The pin still allows updates. To install and pin the 26.08 bundle manually, run both commands from the extracted folder. For an existing installation, run only the second command.

```bash
flatpak install --user ./org.freedesktop.Platform.VulkanLayer.fgvkrender-26.08.flatpak
flatpak pin --user runtime/org.freedesktop.Platform.VulkanLayer.fgvkrender/x86_64/26.08
```

## Manual application override

Fully close the app and its games. Grant configuration access:

```bash
flatpak override --user --filesystem="$HOME/.config/framegen-vulkan:rw" "$appid"
flatpak override --user --env=FGVK_CONFIG="$HOME/.config/framegen-vulkan/conf.toml" "$appid"
```

For Lossless Scaling, grant access to the folder containing your configured `Lossless.dll`. Skip this step for the default optical flow.

```bash
fgvk_dll_directory="/absolute/path/to/steamapps/common/Lossless Scaling"
flatpak override --user --filesystem="$fgvk_dll_directory:ro" "$appid"
```

## Launch and verify

For **Heroic or Lutris**, add `ENABLE_FGVK` with the value `1` to the environment settings of each game you want to enable. Leave it absent for other games. A launcher-wide override passes the flag to every game with a matching profile. To remove an earlier launcher-wide setting, run the following with the launcher's app ID and restart the launcher.

```bash
flatpak override --user --unset-env=ENABLE_FGVK "$appid"
```

For a **single game or emulator**, close the app first and enable the layer for one launch.

```bash
flatpak run --env=ENABLE_FGVK=1 "$appid"
```

For EmuDeck Flatpak shortcuts, add `--env=ENABLE_FGVK=1` before the app ID in the existing `flatpak run` command. Keep the ROM arguments. Native and AppImage emulators use [native launch setup](../../README.md#launch-a-game).

If another layer conflicts, set `DISABLE_LSFG=1`, `DISABLE_LSFGVK=1` or `DISABLE_VKBASALT=1` for the affected game. Leave `VK_IMPLICIT_LAYER_PATH` alone so the runtime can find the extension and the driver's own layers.

Use Vulkan, including DXVK/VKD3D for compatible Windows games.

If framegen-vulkan does not activate, inspect the overrides and sandbox access:

```bash
flatpak override --user --show "$appid"
```

```bash
flatpak run --command=sh "$appid" -c '
    ls /usr/lib/extensions/vulkan/fgvkrender/share/vulkan/implicit_layer.d &&
    test -r "$FGVK_CONFIG" && echo "framegen-vulkan configuration is readable"
'
```

Missing manifests usually mean the extension or runtime branch is wrong. An unreadable configuration needs its path or access grant corrected. Also check executable matching, enabled features, and DLL access. For a game report, [collect diagnostics](COLLECT_DIAGNOSTICS.md).

## Updates and disabling framegen-vulkan

Native Renderer updates do not update Flatpak extensions. Close apps and rerun the newer Flatpak archive's installer for each branch you use. Recheck the branch if an app changes runtime.

Bypass framegen-vulkan for one launch of a closed app:

```bash
flatpak run --env=DISABLE_FGVK=1 "$appid"
```

Keep framegen-vulkan disabled:

```bash
flatpak override --user --env=DISABLE_FGVK=1 "$appid"
```

Remove the block and restart with the per-game enable flag.

```bash
flatpak override --user --unset-env=DISABLE_FGVK "$appid"
```

Avoid `flatpak override --reset`: it also removes unrelated app settings.

## Uninstall the Flatpak extension

Close the Flatpak apps and games using framegen-vulkan. For each installed runtime branch, run the uninstall command and confirm removal. For branch 26.08, remove the pin if present and uninstall the extension.

```bash
flatpak pin --user --remove runtime/org.freedesktop.Platform.VulkanLayer.fgvkrender/x86_64/26.08
flatpak uninstall --user org.freedesktop.Platform.VulkanLayer.fgvkrender//26.08
```

Use `flatpak list --user --runtime --columns=application,branch` to find the installed branches. Removing the extension keeps your framegen-vulkan profiles and each app's overrides. Check `flatpak override --user --show "$appid"` and undo the settings you added for framegen-vulkan, including any variables that disabled other layers.

## Building extensions

See [Flatpak extension builds](BUILDING-FROM-SOURCE.md#flatpak-extension-builds) for source builds and runtime catalogue maintenance.
