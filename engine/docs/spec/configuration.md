# Configuration and live changes

This chapter defines how the renderer finds its profile, which settings it fixes when the process starts, and how an edited profile reaches a running game. Names, defaults and meanings of all settings are in the [configuration reference](../CONFIGURATION-REFERENCE.md). The code is the `fgvk-config` crate, `fgvk_policy::profile`, `layer/settings.rs` and `direct/generation/live.rs`.

## Reading the file

The path is `FGVK_CONFIG`, or `framegen-vulkan/conf.toml` under the first of `XDG_CONFIG_HOME`, `HOME/.config` and `/etc`. Empty variables count as unset. If `FGVK_ENV` is set, even to nothing, one profile is built from environment variables instead and no file is read.

- `version` must be 2. Unknown keys are ignored. If present, `global` must be a table and `profile` an array of tables. Empty executable suffixes in `active_in` are ignored. An unknown `output_route` counts as `auto`.
- `dll`, `optical_flow` and `allow_fp16` fall back to the `[global]` table, then to their defaults.
- A value of a wrong type is an error for numbers and falls back to the default for switches and strings. The optional [pacing keys](../CONFIGURATION-REFERENCE.md#profile-settings) and [manual controls](../CONFIGURATION-REFERENCE.md#manual-pacing) each fall back to their own default on a wrong type or an out-of-range value.
- The default for every profile is Direct. Only `compatibility = true` selects Copy. A missing or non-boolean `buffer_copy` means Auto. The output choices are `auto`, `compute`, `dmabuf` and `graphics`. Copy queue choices are `auto`, `encode`, `transfer`, `compute` and `graphics`.
- Accepted ranges: `multiplier` 2 to 5, `base_fps_cap` 0 to 1000, `target_output_fps` 0 or 30 to 1000, `flow_scale` 0.25 to 1, `pacing` only `none`. Anything else rejects the whole file.
- With a target rate the multiplier counts as 5, which is the most that the models can make. The renderer uses only what the target needs. `base_fps_cap` remains saved for fixed multipliers. Its effective value is zero during Target FPS, so edits to it cannot reset the target clock or multiplier search.

## Global settings

`config/src/advanced.rs` selects the shared defaults for the settings window, CLI and renderer. It covers `output_route`, `compatibility`, `copy_queue`, the legacy `nvidia_transfer_queue`, `buffer_copy`, `isolate_output` (Auto when omitted), `isolated_overlap` and `anti_lag_target` (both on), `prefer_mailbox` (off), [interval and wake settings](../CONFIGURATION-REFERENCE.md#global-renderer-settings) and all [manual pacing rules](../CONFIGURATION-REFERENCE.md#manual-pacing). If any of these keys occurs in `[global]`, that table supplies them all. An absent key takes the factory default. Otherwise the configured default profile supplies the whole set, or the first profile when no default matches. This choice is independent of the selected game or the profile open in the editor.

The settings window stores On and Off as booleans and removes the key for Auto for both `isolate_output` and `buffer_copy`. Auto and On both allow the [separate device](swapchain.md#separate-presentation-device) when supported. The window disables the separate device controls for GPU names without RADV, Graphics or DMA-BUF output, and Graphics or Encode copies. It keeps the saved value. An unavailable Encode queue stays visible and disabled. The per-GPU overlap switch is available with compatible queue choices and the separate device set to Auto or On. AMD Anti-Lag input timing requires optimized waits. Both switches keep their saved values while disabled and take effect on the next launch.

On the first edit of an older file containing profile-specific choices, the window copies the chosen settings into `[global]` before applying the edit, including a change of default. If only other profiles had choices it records automatic output. Legacy entries remain in place. Restoring Auto for buffer copies cannot reactivate a profile override. An environment-only configuration still uses its own settings.

A table named `[gpu_settings."Exact Vulkan device name"]` with at least one recognized global renderer key supplies the entire set for that device. Missing keys in the table have factory defaults. The global settings editor requires a GPU name for every edit. It initially selects the GPU from the live report when detected, otherwise the first available GPU. On the first edit for a GPU, the UI copies the effective shared renderer keys into its table. Switching GPUs in the editor makes no file changes. The profile’s GPU restriction, FP16, frame generation mode and Live readings stay independent of these settings.

**Copy from another GPU** writes the source GPU’s effective `Tuning` to the selected GPU through the usual pacing edit. Source and destination remain independent. The menu excludes the destination and includes saved devices even when disconnected. With no source it reads **No other GPU to copy from**. Choosing an identical source shows why Copy is disabled.

After a successful GPU scan, an absent GPU with saved settings or profile assignments can be migrated or forgotten. A device reported in use by live readings or a mismatch report is excluded. Both actions require confirmation and save the changed renderer keys and exact matching profile assignments together. A change to the settings on disk invalidates the confirmation. Forgetting a GPU clears its profile restrictions. Migration retargets those restrictions and moves any saved renderer settings, requiring explicit replacement if both GPUs have saved settings. Unknown keys stay in their original tables.

## Choosing the profile

The process is identified once by its executable path, by its process name and, for Wine and Proton, by the first mapped file whose name ends in `.exe`. A process whose executable is in the [launcher exclusions](../../rust/config/launcher_exclusions.json) gets no profile. Otherwise the first rule that finds one wins:

1. The name in `FGVK_PROFILE`.
2. An `active_in` entry that the executable path ends with.
3. An `active_in` entry that the Windows executable path ends with.
4. An `active_in` entry equal to the process name.
5. The name in `FGVK_PROFILE_FALLBACK`, or the default profile if `FGVK_USE_DEFAULT_PROFILE` is 1.

The launcher looks for a neighbouring executable in a Steam game directory only when the command names an excluded launcher. Profiles that request native image count compatibility skip DLL preflight. For an eligible native profile the same preflight reports `radv-transfer` when compute presentation is selected and [Mesa transfer copies](layer.md#queues) are preferred. Before starting the command the launcher adds `transfer_queue` to the comma-separated `RADV_EXPERIMENTAL` list once. If it was not there already, the launcher also sets `FGVK_RADV_TRANSFER=1`, which makes the layer [hide the queue](layer.md#queues) from the game. A failed or missing helper, an unmatched profile, disabled provisioning, recording alone, native image counts and Flatpak launches skip the addition. A pinned profile uses only its selected device’s settings for preflight. With Auto, preflight allows transfer support if any named set or the shared defaults could use it, since the game has yet to select a device. The actual renderer rechecks the profile, GPU and driver capabilities.

The layer stays native, which means that it forwards everything unchanged, if there is no profile, if the profile is not provisioned or asks for image count compatibility, or if it selects Lossless Scaling without a DLL. [Recording alone](diagnostics.md#only-watching) needs no DLL, so the launcher skips its check and the layer accepts a missing DLL in that case.

## Fixed at the start

| Setting | Why it cannot change |
| --- | --- |
| Provisioning | The private queues and extensions are requested when the device is created |
| Image count compatibility | It selects the native path |
| FP16 | The device enables the feature at creation |
| GPU | A profile’s `gpu` must match the game’s Vulkan device name exactly. Empty or omitted accepts any GPU |
| Output route | Every swapchain of the device follows its initial choice |
| Generated frames (`compatibility`) | Every swapchain of the device follows its initial choice, because it decides the number of lower images |
| Frame copy queue (`copy_queue`) | The layer reserves the copy queue when creating the device, and Graphics decides the number of lower images |
| Buffer copies (`buffer_copy`) | The output worker allocates scratch storage and records the corresponding commands when creating the swapchain |
| Pacing tuning | Each device uses its initial frame interval and midpoint histories, wake settings, Reflex headroom and manual pacing rules |
| Live readings | The instance uses the selected profile to enable live capture and request GPU timing support before device creation |

An edit to one of the first four is reported as pending in the log. It does not hold back other changes of the same edit.

The built-in models always run at full flow scale and without performance mode, whatever the profile says.

## Live changes

The file's modification time is checked at most every 250 ms, on the presenting thread. A changed file is parsed. If that fails, the old configuration stays, and the same file is tried again after 50 ms. A new swapchain checks at once.

A change is applied at the start of the next present:

1. A profile that no longer exists turns generation off and keeps the rest.
2. The DLL path gets a number: paths are kept in a list in the order in which they appeared, so that the policy compares numbers only. If the profile asks for Lossless Scaling and has no DLL, the current model stays and the log says so.
3. The settings of the table above are taken from the start of the process.
4. The rest is split into what applies at once and what needs a new generator.

### What needs a new generator

A generator is built for a *shape*: the model (built-in, or the number of the DLL), the flow scale, performance mode, and whether there is a target rate. A different shape needs a new one. So does a profile whose generated outputs exceed the images of the running generator.

Until the new generator takes over, the fields that need it keep their old values. Entering or leaving Target FPS keeps the target and multiplier together so the active generator retains its capacity. Otherwise on and off, the cap and a multiplier that fits the images apply at once.

An applied change has these effects:

| Change | Effect |
| --- | --- |
| Cap, on, or off | The [pacer](rate.md#output-times-of-a-fixed-multiplier) is cleared |
| Multiplier, cap, or on | [Recovery](lifetime.md#recovery) ends |
| On | Three sources only feed the history |
| Off | Warm-up and recovery end |

### Replacing the generator

At most one replacement exists. Every present that generates polls it:

1. **Waiting.** A new shape waits 500 ms, so that a moving slider does not build a generator for each step. An edit back to the running shape drops it. A further edit to the same shape updates it, a different shape starts again.
2. **Building.** The new generator is built on the presenting thread, next to the old one. If that fails, the old one goes on, and the next try is after 5 s.
3. **Draining.** From here on frames are shown without generated outputs until the worker has no outstanding batch, both the copy and private timelines have passed their last releases, all submitted source fences have signaled and the old generator's own work is complete. Poll source fences even when a rejected generation left no backend batch.
4. **Taking over.** The old generator is freed, the held back fields apply, the epoch counts up, the set index starts at zero, the pacer is cleared and three sources feed the new history.

The worker drops its recorded copy commands when it sees a new epoch.

A new swapchain, for example after a resolution change, uses the latest profile. If its model does not start, try the model from the start of the process. Device loss during creation, replacement or draining ends the operation immediately.
