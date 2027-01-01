# Advanced configuration reference

For normal setup, use the [configuration guide](CONFIGURATION.md). This page covers every `conf.toml` field and environment variable. The file is `~/.config/framegen-vulkan/conf.toml`.

## Format compatibility

Only `version = 2` is supported. Unknown keys are ignored. Launcher compatibility options belong in `launcher.conf`.

## Profiles

`active_in` matches executable names, process names, or executable-path suffixes. `FGVK_PROFILE` selects an exact profile and overrides automatic matching. An unmatched game launched through `fgvk` uses the configured default profile, if any. A minimal example:

```toml
version = 2

[[profile]]
name = "My game"
active_in = ["Game.exe"]
frame_generation_provisioned = true
frame_generation_enabled = true
multiplier = 2
allow_fp16 = false
```

### Launcher exclusions

Known launchers and helpers stay inactive while their child games can match. The [shared registry](../rust/config/launcher_exclusions.json) owns the exact exclusions; generic `Launcher.exe` is not globally excluded. If only a launcher is detected, wait for gameplay and match the game executable instead. Maintainers can find registry changes in [the compatibility ledger](../../CLEANUPS.md).

## Global settings

| Setting | Default | Meaning |
| --- | --- | --- |
| `default_profile` | Unset | Exact profile name to use for unmatched games started through `fgvk`. The settings window updates this name on rename and clears it on deletion. |

## Profile settings

If an older file has `dll`, `optical_flow` or `allow_fp16` under `[global]`, those values supply settings omitted by a profile. The launcher saves edits on the selected profile. Use `dll = ""` to clear an inherited DLL path.

### Frame Generation

| Setting | Default | Meaning |
| --- | --- | --- |
| `frame_generation_provisioned` | `true` | Prepares Frame Generation at process start. Set `false` to skip Frame Generation interop. Requires restart. |
| `frame_generation_enabled` | `true` | Live execution state. `false` pauses generation. |
| `multiplier` | `2` | Fixed total output multiplier, from 2–5. |
| `target_output_fps` | `0` | Choose 30 to 1000 outputs per second. Zero uses the fixed multiplier. Target FPS favors a whole multiplier up to 5× and ignores the saved `base_fps_cap`. This can add latency. `FGVK_TARGET_GRID=1` samples an even grid and shows real frames only where they fit. Turn off in-game VSync. Applies live. |
| `real_present_lead` | `false` | Retired in v2.0.0. Accepted and ignored. |
| `dll` | Unset | Absolute path to `Lossless.dll`. Required for Lossless Scaling. Applies to a running game. |
| `optical_flow` | `true` | Built-in optical flow with fixed 100% Flow Scale. `false` selects Lossless Scaling and uses the profile's Lossless settings. Applies to a running game. |
| `allow_fp16` | `false` | Defaults to FP32. Set `true` to request FP16 for the optical-flow coarse search and compatible LSFG models. The renderer uses FP32 when the GPU lacks the feature or the `Lossless.dll` has no FP16 models. Requires restart. |
| `live_readings` | `false` for new profiles | Enables **Log analyzer → Live readings** for this game at startup. An omitted key inherits the legacy launcher setting. An explicit `FGVK_LIVE_READINGS=0` or `1` overrides both. |
| `base_fps_cap` | `0` | Manual real-frame cap for fixed multipliers. Zero disables it. The launcher retains this value in Target FPS, where it has no effect on rate selection, Reflex or Anti-Lag. |

HDR10/PQ swapchains (`A2B10G10R10_UNORM_PACK32` or `A2R10G10B10_UNORM_PACK32` with `HDR10_ST2084_EXT`) and linear scRGB swapchains (`R16G16B16A16_SFLOAT` with `EXTENDED_SRGB_LINEAR_EXT`) get frame generation in linear light, with no setting to choose it. Other HDR colour spaces (HLG, Dolby Vision, extended sRGB nonlinear) pass through without frame generation. Under Wine on native Wayland, the same two HDR pairs arrive as `PASS_THROUGH` and get frame generation too.

See [Fixed pacing](WSI-ISOLATION.md#fixed-pacing-paths) for pacing details.

### Swapchain

| Setting | Default | Meaning |
| --- | --- | --- |
| `swapchain_image_count_compatibility` | `false` | Leaves the application the driver's own swapchain with its requested minimum. There are no generated frames then. Requires restart. |

### Retired keys

The settings window writes `last_target_output_fps` when a multiplier replaces a target, so that Target FPS returns to that rate. The renderers ignore it.

The renderer ignores the retired `batch_hold` key and omits it from configuration exports. The settings window preserves unknown keys when editing existing profiles.

The `pacing_correction` key is accepted and ignored. Its `FGVK_REAL_OFFSET_US` and `FGVK_ONSCREEN_CORRECTION` overrides are retired.

The spatial scaler was removed. `scaling_enabled`, `scaling_method`, `scaling_factor`, `scaling_supersampling`, and `scaling_sharpness` (and their `FGVK_SCALING_*` environment variables) are retired. They are accepted and ignored, so old files still load, and framegen-vulkan does not write them.

The `gamescope_vrr_mode` and `frame_generation_refresh_threshold` keys and the `FGVK_GAMESCOPE_VRR_MODE` and `FGVK_FRAME_GENERATION_REFRESH_THRESHOLD` overrides are retired. Gamescope WSI works without these settings. Existing files still load and the next write omits those keys.

`[profile.handheld]` and `[profile.docked]` tables in old files are accepted and ignored.

The `low_latency` profile key is retired and ignored. Use the global [Optimize game waits](#game-waits) switch instead.

`gpu_headroom_percent` and its `FGVK_GPU_HEADROOM_PERCENT` override were removed with GPU Headroom. Old files still load; the key is accepted and ignored, and framegen-vulkan does not write it.

The Adaptive keys `adaptive`, `adaptive_max_multiplier`, `adaptive_auto_base_fps_cap`, `adaptive_fractional_real_frame_priority`, `adaptive_target_refresh_rate`, `target_fps`, `dynamic_cadence_recovery`, and `dynamic_cadence_probe_interval_seconds` were removed with Adaptive generation. Old files still load; these keys are accepted with any value and ignored, a profile with `adaptive = true` runs Fixed with its `multiplier`, and framegen-vulkan does not write them. Their `FGVK_ADAPTIVE*`, `FGVK_TARGET_FPS`, and `FGVK_DYNAMIC_CADENCE_*` overrides are no longer read.

### Performance and device selection

| Setting | Default | Meaning |
| --- | --- | --- |
| `flow_scale` | `0.8` | LSFG motion-estimation resolution from 0.25–1.0. Lower values reduce GPU cost and may reduce quality. |
| `performance_mode` | `false` | Uses the lighter LSFG model. |
| `gpu` | Automatic | Require the exact Vulkan GPU name for frame generation. Empty or omitted allows any GPU. A mismatch keeps the game on native presentation and shows a warning in the profile. This setting cannot change the game’s device. |
| `pacing` | `none` | Compatibility field; `none` is the only supported value. |

## Global renderer settings

For example, the following configuration lets most GPUs use automatic copies and gives one GPU its own output and copy settings. Use the exact name from the GPU menu.

```toml
[global]
copy_queue = "auto"

[gpu_settings."NVIDIA GeForce RTX 4060 Laptop GPU"]
output_route = "compute"
copy_queue = "encode"
```

Output, frame copies and manual pacing apply to every profile on a GPU. The settings window saves each GPU’s choices under `[gpu_settings."Exact Vulkan device name"]`. For GPUs without their own settings, `[global]` supplies the initial values. The first edit copies those values to the selected GPU’s table. Once a GPU table has any recognized renderer setting, its omitted settings use factory defaults. GPUs with identical names share a set.

If an older file has no global settings for these controls, the default profile supplies the initial values for all games. If the default is missing, the first profile supplies them. The settings window saves that choice under `[global]` on the next edit to `conf.toml` and keeps the old entries for reference. Once any of these keys is global, missing keys use their factory defaults.

| Setting | Default | Meaning |
| --- | --- | --- |
| `output_route` | `auto` | How finished frames reach the window system. `auto` tries the compute queue, then DMA-BUF, then the graphics queue. `compute` skips DMA-BUF. `dmabuf` skips compute presentation. `graphics` skips both when a private graphics queue is available. Requires restart. `FGVK_COMPUTE_PRESENT` and `FGVK_DMABUF` override it. See [Wayland output selection](#wayland-output-selection). |
| `compatibility` | `false` | The default is **Generated frames → Direct**. Set `true` for **Copy**. With Direct the first generated frame of each real one is [drawn straight into a screen image](spec/output.md#acquiring-a-display-image-for-direct-generation) where the system allows it, and the driver's swapchain gets up to three more images for that. All other generated frames are always copied, and so are real frames. Requires restart. |
| `copy_queue` | `"auto"` | Select `"auto"`, `"encode"` (proprietary NVIDIA), `"transfer"`, `"compute"` or `"graphics"` for frame copies with compute presentation. Restart the game to apply. Older profiles with `nvidia_transfer_queue = true` use `"transfer"` when the new key is absent. |
| `isolate_output` | omitted | Auto and `true` allow a [separate presentation device](spec/swapchain.md#separate-presentation-device) on the same GPU for RADV compute output on Wayland, XWayland and Gamescope with Auto, Compute or Transfer copies. Set `false` to use the game's device. Restart the game to apply. |
| `isolated_overlap` | `true` | Allow one new generation submission between two presentations on the separate device. Applies at startup. |
| `prefer_mailbox` | `false` | On RADV Wayland, use [MAILBOX for IMMEDIATE requests](spec/swapchain.md#mesa-present-mode-overrides) when supported. Disables tearing even with direct scanout. Preserves FIFO and explicit Mesa overrides. Requires restart. |
| `anti_lag_target` | `true` | Align Anti-Lag input calls with Target FPS when optimized waits are on. Without paired IDs the game’s present times still determine interpolation. Fixed multipliers keep their usual waits. Applies at startup. |
| `buffer_copy` | omitted | Auto uses an intermediate GPU buffer on proprietary NVIDIA for compute worker copies only. `true` and `false` select buffered and image copies for the worker, including separate copy queues. Requires restart. |
| `cadence_history` | `4` | Number of recent [frame intervals](spec/rate.md#usual-gap-between-frames) used at fixed 2× to 5×, from 1 to 32. Zero disables estimation. The effective cap still applies. Requires restart. |
| `midpoint_history` | `4` | Number of recent [presentation durations](spec/output.md#slots) per frame type used for fixed multiplier midpoint correction, from 1 to 32. Zero disables the correction. Requires restart. |
| `target_early_wake` | `true` | Allow a small [advance after a long wait](spec/rate.md) in non-FIFO Target FPS with simulation markers. Requires restart. |
| `target_late_grace` | `true` | Allow the adaptive extension to the ordinary one-sixteenth-slot cutoff under the same conditions. Requires restart. |
| `target_wake_history` | `8` | Number of recent handoffs used for both wake adjustments, from 1 to 8. Requires restart. |
| `target_reflex_headroom` | `8` | Extra percent for the driver's cap when Target FPS uses exact simulation timing, from 0 to 20. Requires restart. |

## Manual pacing

**Copy from another GPU** applies the source GPU’s effective pacing values to the selected GPU. This includes fixed spacing, game waits, Target FPS timing, Reflex options and all history lengths. It leaves `output_route`, `copy_queue`, `compatibility`, `buffer_copy` and the profile tables unchanged. Later edits apply separately to each GPU.

Use **Global settings → Manual pacing** to tune the selected GPU. These keys belong in the same table as the output settings. All keys below are integers. The window shows times, percentages and fractions in their usual units. An absent, invalid or out-of-range value uses the factory setting for that key. The changes take effect at the next launch. A single Reset restores one value. **Reset pacing to defaults** also restores the frame and wake histories, wake switches and driver headroom, leaving rendering and queue choices alone. Target FPS has separate groups for simulation, rate selection, source timing and output timing. A manual divisor disables confirmation. Cap tolerance remains available for source timing.

The timing controls preserve image ownership, synchronization waits, application timeouts, pause handling and the bounds on delay and correction. The documented pacing algorithms describe the default values.

### Display images

Select **Direct** under **Generated frames** to edit display images. **Copy** keeps these values saved for Direct and ignores them when creating the swapchain.

Type a **Total** of 2–64 display images for each copy queue. Transfer, Compute and Encode default to 7, Graphics to 8. Clearing a field restores its numeric default. **Reserved** sets how many of that total are for Direct generation, from 0 to 6, with a default of 3. For example, 8 total and 3 reserved leaves 5 for everything else. Zero disables Direct on that queue and ignores its total.

The game's own image count stays unchanged. The renderer respects the game and surface minimums and the lowest advertised maximum across presentation modes. A zero maximum leaves the renderer's 64-image limit in effect. The driver may supply more than requested. Reservations shrink if necessary to leave room for presentation. Real frames on the game's graphics queue use separate slots from the remaining capacity. More images consume memory and can increase latency.

The queue selected at swapchain creation determines the pair, including after a route fallback. Native presentation and DMA-BUF are unaffected. **Copy from another GPU** and **Reset pacing to defaults** include these counts only when the destination GPU uses Direct.

| Copy queue | Total | Reserved for generated frames |
| --- | --- | --- |
| Transfer | `pacing_display_images_transfer` | `pacing_generated_images_transfer` |
| Compute | `pacing_display_images_compute` | `pacing_generated_images_compute` |
| Graphics | `pacing_display_images_graphics` | `pacing_generated_images_graphics` |
| Encode (supported NVIDIA GPUs) | `pacing_display_images_encode` | `pacing_generated_images_encode` |

### Fixed spacing

| Profile key | Default | Range | Meaning |
| --- | ---: | --- | --- |
| `pacing_interval_source` | 0 | 0–1 | **Frame interval source**. Fixed 2×–5× uses GPU timestamps for G1 (0) or the real source copy (1) with interval history on IMMEDIATE, MAILBOX, FIFO and FIFO_RELAXED. The worker falls back to its normal observations if GPU timing is unavailable. |
| `pacing_hitch_filter` | 2 | 0–8 | **Outlier threshold** (times the median, 0 to include all). Ignore intervals and present times above this multiple of the median. Off includes every sample. |
| `pacing_smoothing` | 10 | 0–10 | **Early frame smoothing** (units of 10%). Hold early frames to absorb small timing changes. Off uses even spacing across the available time. |
| `pacing_image_wait` | 10 | 0–10 | **Later image allowance** (units of 10%). Leave part of the time saved by an early first image for later images in the same batch. |
| `pacing_midpoint_strength` | 10 | 0–20 | **Midpoint strength** (units of 10%). Scale the measured difference between real and generated presentation times. The correction stays within its limit. |
| `pacing_midpoint_limit` | 16 | 1–16 | **Midpoint limit** (units of 1/256 of the output interval). Maximum shift of a generated frame as a fraction of the output interval. The default is 1/16. |

### Game waits

| Profile key | Default | Range | Meaning |
| --- | ---: | --- | --- |
| `pacing_optimize_waits` | 1 | 0–1 | **Optimize game waits**. Zero leaves input timing to the game and driver. FGVK applies the effective cap at present and skips release prediction, wait extensions, Anti-Lag takeover and Reflex sleep adjustments. Target FPS uses present timing. Output pacing and required Vulkan waits still apply. |
| `pacing_release_response` | 8 | 0–32 | **Release adjustment** (denominator of the adjustment fraction, 0 to disable). Correct this fraction of the timing error per frame. Off keeps the cap and skips the adaptive delay. |
| `pacing_release_margin` | 10 | 0–50 | **Release margin** (units of 0.1 ms). How far ahead of the cap deadline the game should reach present, before the jitter allowance. |
| `pacing_release_jitter` | 3 | 0–8 | **Jitter allowance** (multiplier, 0 to disable). Add this many times the measured frame-to-frame change to the margin. |
| `pacing_jitter_history` | 16 | 1–32 | **Jitter response** (denominator of the adjustment fraction). Weight of the newest change in the release margin estimate. |
| `pacing_gpu_prediction` | 1 | 0–3 | **GPU prediction** (0 off, 1 auto, 2 latest, 3 moving average). Use GPU completion times to hold the game longer when needed. Auto selects the more accurate of the latest duration and the moving average. |
| `pacing_gpu_history` | 16 | 1–32 | **GPU response** (denominator of the adjustment fraction). Weight of each new GPU duration and its prediction error in the moving averages. |
| `pacing_idle_share` | 12 | 2–32 | **GPU idle target** (one idle event per N frames). Aim for one GPU starvation event in this many frames. A larger denominator favors keeping the GPU busy. |
| `pacing_spread_floor` | 2 | 0–20 | **Minimum variation** (units of 50 µs). Minimum variation used when adjusting the GPU prediction margin. |
| `pacing_learn_game_wait` | 1 | 0–1 | **Learn game waits** (0 off, 1 on). Adapt to games that wait for GPU work before handing over a frame. |

### Target FPS · simulation

| Profile key | Default | Range | Meaning |
| --- | ---: | --- | --- |
| `pacing_reflex_predict` | 1 | 0–1 | **FGVK controls Reflex sleep**. Use FGVK prediction when eligible (1) or keep NVIDIA sleep timing (0). The game must request Reflex. |
| `pacing_reflex_limit` | 1 | 0–1 | **FGVK driver cap** (0 off, 1 on). Apply FGVK’s additional Reflex cap when the driver controls sleep with exact game markers. Off preserves the game’s own request. Output timing still follows the target. |
| `pacing_wake_cutoff` | 16 | 0–16 | **Normal wake cutoff** (units of 1/256 of the output interval). How late a game can wake and still use the current slot, before any adaptive allowance. Off requires an on-time wake. |
| `pacing_wake_advance` | 10 | 0–10 | **Early release strength** (units of 10%). Use this share of the measured simulation delay when shortening a long hold. |
| `pacing_wake_allowance` | 10 | 0–10 | **Late wake allowance** (units of 10%). Use this share of the extra time left for a slightly late wake. |
| `pacing_even_samples` | 1 | 0–1 | **Even interpolation** (0 off, 1 on). When simulation follows the target clock, evenly space the motion between two real frames. Off uses measured sample positions. |

### Target FPS · rate selection

| Profile key | Default | Range | Meaning |
| --- | ---: | --- | --- |
| `pacing_target_ratio` | 0 | 0–4 | **Game rate divisor** (0 auto, 1–4 select 2×–5×). Without exact simulation markers, Auto adjusts the game cap to the measured load. A fixed choice sets the desired game cap to target divided by that number. Slow frames can use all available generated images regardless of the divisor. |
| `pacing_raise_windows` | 5 | 1–16 | **Confirm rate change** (groups of 16 game frames, shown as 16–256 frames). How many group averages must agree on the direction. Auto can raise game FPS earlier if 16 consecutive frames had measured spare time and even the slowest fits the faster rate. |
| `pacing_cap_tolerance` | 20 | 0–50 | **Cap tolerance** (units of 0.1%). Allow this much extra game time when keeping the current cap. An early increase needs this much spare time. A confirmed increase must fit the nominal budget. Also used to recognize a steady game cap. |

The old keys `pacing_probe_seconds`, `pacing_slow_intervals` and `pacing_raise_gain` have no effect. Existing profile files can keep them.

### Target FPS · source timing

| Profile key | Default | Range | Meaning |
| --- | ---: | --- | --- |
| `pacing_recent_history` | 8 | 0–32 | **Recent intervals** (intervals, 0 to disable). Estimate the current sustainable rate over this many source intervals. Off skips the short average. |
| `pacing_source_history` | 32 | 0–32 | **Stable intervals** (intervals, 0 to disable). Estimate a steady game rate over this many source intervals. Off disables matching the measured rate to the cap. |
| `pacing_ratio_lock` | 16 | 0–32 | **Grid lock** (intervals, 0 to disable). On the optional free grid, require this many close intervals before following a whole ratio. Off disables locking. |
| `pacing_carry_decay` | 8 | 0–32 | **Rounding error decay** (denominator of the adjustment fraction, 0 to disable). Remove this share of accumulated fractional spacing error at a steady cap. Below the cap, keep the remainder toward the next output. Off always keeps it. |
| `pacing_admission_correction` | 1 | 0–1 | **Account for blocked presents** (0 off, 1 on). Avoid counting time blocked behind the previous batch as extra game motion. |
| `pacing_hitch_threshold` | 3 | 0–8 | **Hitch threshold** (multiplier, 0 to disable). Restart the target clock after an interval this many times longer than usual, with a 50 ms minimum. Off retains the 250 ms pause safeguard. |

### Target FPS · output timing

| Profile key | Default | Range | Meaning |
| --- | ---: | --- | --- |
| `pacing_delay_memory` | 3 | 0–3 | **Maximum delay history** (doublings of 16 batches). With exact markers, lengthen the delay measurement window after stable periods. The shortest window is 16 batches. |
| `pacing_delay_reserve` | 4 | 0–32 | **Delay reserve** (units of 1/64 of the output interval). By default, recovery keeps up to 1/16 of a slot from the spare time measured across the window. |
| `pacing_recovery_limit` | 10 | 0–50 | **Recovery limit** (units of 0.1%). Maximum temporary output speedup for all Target FPS modes. Zero disables recovery. At the FIFO refresh limit, queued delay can persist. |

## Explicit launch selection

```text
FGVK_CONFIG="$HOME/.config/framegen-vulkan/conf.toml" FGVK_PROFILE="My game" ~/.local/bin/fgvk %command%
```

`DISABLE_FGVK=1` bypasses framegen-vulkan. Ordinary game launchers use normal matching.

## Launcher settings

These keys live in `${XDG_CONFIG_HOME:-$HOME/.config}/framegen-vulkan/launcher.conf`, or in `FGVK_LAUNCH_CONFIG` when that is set. The `fgvk` launcher reads them before the game starts. Boolean keys take only `0` or `1`. A duplicate or unknown key makes the whole file invalid, and the launcher then applies no settings from it.

| Setting | Default | Meaning |
| --- | --- | --- |
| `version` | required | Must be `1`. |
| `disable_steam_overlay` | `1` | Turns off Steam's in-game overlay and FPS counter before the game starts, which may reduce stutter and may affect Steam Input. |
| `enable_zink` | `0` | Runs OpenGL through Vulkan. |
| `force_alsa_audio` | `0` | Changes the audio path for compatibility problems. |
| `disable_hdr_exposure` | Not written | Retired. `0` or `1` is still accepted and ignored. |
| `live_readings` | `0` | Legacy default used when the selected profile has no `live_readings` key. |
| `log_pacing` | `0` | Enables the [Rust pacing trace](spec/diagnostics.md#trace) with `FGVK_PACING_PROFILE=1`. |
| `log_trace` | `0` | Legacy alias for `log_pacing`. Also exports `FGVK_PACING_PROFILE_TRACE=1` for older renderers. |
| `log_wayland` | `0` | Enables tracing and requests compositor feedback with `FGVK_PACING_PROFILE_WAYLAND=1`. |
| `log_gpu_cost` | `0` | Enables tracing and records GPU timestamps for the source copy, first generated image and output copies with `FGVK_PACING_PROFILE_GPU_SPLIT=1`. |
| `log_present` | Not written | Retired. `0` or `1` is still accepted and ignored. |

Explicit launch options take priority over the launcher defaults, including `=0`. **Log analyzer → Logging** controls `log_pacing`, `log_wayland` and `log_gpu_cost`. Changing **Pacing log** clears an enabled `log_trace` in the same edit.

## Environment-only configuration

Set `FGVK_ENV=1` to build one profile from environment variables instead of TOML:

- backend: `FGVK_DLL_PATH`, `FGVK_NO_FP16` (`0` requests FP16, `1` or unset uses FP32);
- Fixed and identity: `FGVK_GPU`, `FGVK_MULTIPLIER`, `FGVK_FRAME_GENERATION_PROVISIONED`, `FGVK_FRAME_GENERATION_ENABLED`, `FGVK_BASE_FPS_CAP`;
- Compatibility: `FGVK_COMPATIBILITY`, `FGVK_SWAPCHAIN_IMAGE_COUNT_COMPATIBILITY` (anything but `0` turns them on); and
- resources: `FGVK_FLOW_SCALE`, `FGVK_PERFORMANCE_MODE`, `FGVK_PACING`.

The worker presents each output at its scheduled slot. In every present mode and on every GPU, an output is either [drawn straight into its screen image](spec/output.md#acquiring-a-display-image-for-direct-generation) or [copied into it before that slot](spec/output.md#copy-and-present). An output that is finished too late for that is copied as soon as it is finished. The Vulkan driver chooses the image index. With IMMEDIATE, MAILBOX or FIFO_LATEST_READY, the worker checks once at the start of each batch whether the next batch on that swapchain is already ready. If so, it skips the stale batch’s generated frames and releases its private real image without waiting for any output slots. A batch that has started presenting runs to completion. If the real already owns a lower image or requires driver delivery, it takes the first freed slot.

Presentation is true FIFO. In FIFO present mode every generated and real output is shown in order, and none is skipped for being late. Only a GPU that does not finish a generated image within two seconds ends that wait. Outputs that queue up during a hitch are shown too. The queue empties while the outputs together stay below the refresh rate. At the refresh rate it stays, and each queued output adds one refresh of latency. On a compositor with commit timing, FIFO outputs of D3D12 games are also [assigned to whole refreshes](RUST-RENDERER.md#commit-timing-in-fifo) while VRR is off, which costs up to three refreshes of latency. `FGVK_VRR_DISPLAY_TIMES=1` is a test option that also gives outputs a display time with VRR, which costs up to one output step. A game that waits for its frame to be shown, as D3D12 games do with VSync on, continues when the first output of that frame's batch is shown, so the hold of the real output does not slow it.

## Wayland output selection

[Overlapping generation on a separate RADV device](spec/swapchain.md#separate-presentation-device) is on by default. It supports Direct and Copy, fixed 2×–5× and Target FPS, with or without a cap, in IMMEDIATE, MAILBOX, FIFO and FIFO_RELAXED. When the game is ready, the next generation can start between two outputs of the current batch. This can improve throughput under load and increase latency in lighter scenes. A compositor can still replace pending frames in MAILBOX. Optimized game waits remain independently configurable. `FGVK_ISOLATED_OVERLAP=0` disables overlap for one launch and `1` enables it. Unset the variable to use the selected GPU’s `isolated_overlap` setting.

NVIDIA Kepler and Maxwell cards, including the GTX 900 series, always use graphics output. This takes precedence over output route and copy queue settings. If a private graphics queue is unavailable, the game keeps its own presentation path.

On newer cards with the proprietary NVIDIA driver, `compute-wsi` normally copies images on a spare queue that supports transfers and video encoding. FGVK keeps video encoding visible to the game and reserves the queue against ordinary transfer searches where possible. The layer sends only transfer commands there. Select **Transfer** under **Frame copy queue** to use a dedicated transfer queue. If the requested queue is unavailable, the compute queue handles copies too. The presentation queue, pacing and image count stay the same. Graphics and DMA-BUF output use their usual queues.

Set **Frame copy queue** to **Compute** to copy on the presentation queue. This leaves the dedicated queues available to the game. Set it to **Graphics** to copy real frames on the [game's graphics queue](spec/output.md#real-frames-on-the-games-queue), right behind each frame. The game's own rendering cannot delay them there, but heavy async compute work still can on AMD. The game's next frame waits for the copy, so it can cost some FPS on a full GPU. The driver's swapchain then has up to eight images, or three more than the game asked for together with **Generated frames → Copy**. Generated frames that are not drawn straight into a screen image are copied on compute. So are real frames if the driver does not synchronize explicitly, if no image is free, or with DMA-BUF output. The start log says `real_on_graphics=true`.

On NVIDIA with the unadvertised compute presentation path, **Graphics** lets the worker copy the first real frames while the model builds its history. Graphics copies start with the first batch that generates a frame.

`FGVK_COPY_QUEUE=encode`, `transfer`, `compute` or `graphics` overrides the shared queue choice at startup, including with `FGVK_ENV=1`. The encode override is specific to proprietary NVIDIA and uses compute on Mesa. An unrecognized value leaves the shared setting in effect. Check `copy_family` and `present_family` in the output route log to see which queues were used.

On Mesa RADV, Intel ANV and NVIDIA NVK, **Auto** and **Transfer** prefer a dedicated transfer family when the driver exposes one and the layer can reserve a private queue. On RADV the native launcher appends `transfer_queue` to `RADV_EXPERIMENTAL` for eligible profiles before Vulkan starts. [Mesa marks this support experimental](https://docs.mesa3d.org/envvars.html#envvar-RADV_EXPERIMENTAL). The setting only applies to the launched process and its children. **Compute** and **Graphics** skip this addition and preserve any flags you set yourself.

The [reservation](spec/layer.md#queues) can move game uploads to another queue. A RADV transfer queue that the launcher turned on stays hidden from the game. On RADV up to RX 7000 and its integrated relatives the layer requests uncompressed display images, which can increase memory traffic. RX 9000 needs Mesa 26 or newer and no such request. Missing features, an unavailable transfer queue or conflicting compression settings leave copies on compute. When launching without native profile detection, including Flatpak, the renderer can use only queues the driver already exposes.

For eligible 2× through 5× profiles on Wayland or X11, the layer keeps interpolation on graphics and prefers a private compute queue for Vulkan presentation. On native Wayland or Gamescope WSI with the proprietary NVIDIA driver and queue families 0 and 2, the default also attempts presentation when the driver reports no support. This violates Vulkan valid usage and risks device loss or a GPU reset. Set `FGVK_COMPUTE_PRESENT=0` to avoid unsupported presentation. The fallback at swapchain creation is [DMA-BUF output](WSI-ISOLATION.md#wayland-dma-buf-output) on Wayland and X11 with in-game VSync off, and after that the graphics queue for everything. A failed live present cannot switch transports. Other cases keep ordinary Vulkan presentation. Inside Gamescope, set `FGVK_GAMESCOPE_NV_COMPUTE=0` to disable only the NVIDIA exception. Gamescope skips direct DMA-BUF output. The renderer log identifies the selected route with `output route=compute-wsi`, `output route=dmabuf` or `output route=graphics-wsi`.

The GPU’s effective `output_route` sets the default of two switches. `compute` turns DMA-BUF off, `dmabuf` turns compute presentation off, and `graphics` turns compute presentation and DMA-BUF off. If the game then leaves no graphics queue free, as on AMD and Intel, compute presentation is still used where the driver advertises it, because the game would get no generated frames otherwise. When `FGVK_COMPUTE_PRESENT` or `FGVK_DMABUF` is set, it decides its own switch: `0` is off and any other value is on.

Set `FGVK_COMPUTE_PRESENT=0` to skip Vulkan compute presentation. To skip both output paths, set `FGVK_COMPUTE_PRESENT=0 FGVK_DMABUF=0`. Launch with `FGVK_DMABUF=0 fgvk COMMAND` to use Vulkan presentation for that process. For Proton, `PROTON_USE_WAYLAND=1` requests native Wayland on compatible versions. Keep a 2× through 5× profile active, and select SDR for this experiment. With pacing capture enabled, look for `operation=dmabuf-output` and `active=1` on the measured swapchain. A reserved compute queue alone does not establish that DMA-BUF was used.

## Pacing profiler

`FGVK_BENCH_METERING=0 fgvk COMMAND` runs the CPU-paced control. Use `1` for the same deadlines with a provisional NVIDIA present metering request on the generated frame of each eligible 2× IMMEDIATE pair on native Wayland. Use `2` to let the driver space the two presents. After a successful metered generated present, the worker starts the private real output as soon as its dependencies allow. It keeps batch readiness, synchronization and the source cap. The driver may present the frames unevenly or the compositor may discard generated frames.

The deferred worker needs a device with present metering enabled. Application metering and explicit timing targets take precedence. All three modes enable CPU, GPU split and Wayland capture and disable real present lead unless explicitly overridden. An active real present lead keeps CPU pacing. Restart the game between runs and omit `FGVK_BENCH_COPY_PHASE`. The two benchmark switches are mutually exclusive.

The session header records `bench_metering`. Check for `metering_frames=2` and the raw driver value `metering_feedback` on generated output records. In mode `2`, `metering_no_wait=1` on the following real confirms the worker skipped its CPU pacing wait. Verify spacing and discards with Wayland feedback. Remove the switch for normal play.

Run `FGVK_BENCH_COPY_PHASE=0 fgvk COMMAND` for the Cyberpunk copy scheduling control. Restart the game with `1` for marker-based scheduling or `2` for a fixed advance. All three settings enable CPU, GPU split and Wayland capture and disable real present lead unless explicitly overridden. Leave the variable unset for normal play. The launcher leaves the saved profile alone.

Both experiments target 2× IMMEDIATE with private real images, real present lead off, and no application metering or explicit present timing request. Mode `1` tries to acquire and submit the real copy 160–340 µs before its slot when the preceding real's GPU marker suggests a long wait. It needs a calibrated marker and matching Wayland feedback ID. Mode `2` targets 300 µs before each eligible real slot, even without a marker. The worker makes one nonblocking attempt while time remains. A busy image falls back to the usual acquisition at the deadline. The present keeps its original target.

The session header records `bench_copy_phase`. Real outputs with an early attempt record the requested advance in `copy_phase_ns` and whether preparation succeeded in `copy_phase_prepared`. Compare displayed intervals and discards using Wayland feedback.

`FGVK_PACING_PROFILE_TRACE=1` was used by older builds for the [detailed game frame trace](COLLECT_DIAGNOSTICS.md#detailed-game-frame-trace). The Rust renderer uses `FGVK_PACING_PROFILE=1` for its [pacing trace](spec/diagnostics.md#trace). The legacy variable adds no events.

`FGVK_PACING_PROFILE=1` enables independent process-start CPU pacing/phase summaries and application acquire/present observations without broad presentation diagnostics. The default is a private, bounded timing-only capture under `~/fgvk-logs`, or `${TMPDIR:-/tmp}` if the home directory is unavailable or the log directory cannot be used. `FGVK_PACING_PROFILE_LOG` selects a new absolute file or `stderr` for console-only output. See the [pacing capture guide](COLLECT_DIAGNOSTICS.md#lightweight-minecraft-pacing-capture). `FGVK_PACING_PROFILE_GPU=1` additionally enables backend GPU timestamp collection and implies the CPU capture. To read completed queries the backend waits for every in-flight batch on each source, on the application's present thread, so the game's present can be held for most of a GPU frame and its frame rate drops. Use this switch to measure GPU work. That measurement excludes game rendering, application-device copies and scanout. Profiling changes no saved profile or pacing policy.

`FGVK_PACING_PROFILE_GPU_SPLIT=1` with `FGVK_PACING_PROFILE=1` enables [GPU trace records](spec/diagnostics.md#trace). The renderer reads timestamp queries after the existing completion checks without adding a wait. Unavailable samples are omitted. The following format applies to archived C++ captures.

The C++ renderer adds non-draining GPU boundaries to a `FGVK_PACING_PROFILE=1` capture. It has no effect without that switch and does not imply `FGVK_PACING_PROFILE_GPU=1`. It never drains or waits on in-flight work, changes no wait, path or schedule, and does not make the drained GPU profile active. The backend reads each batch's boundaries only after the existing completion fence has signalled, and a query that is not ready yet is skipped. Each completed generated backend batch emits one `pacing-profile-gpu-split` version 1 record, correlated to its source with `source`, `backend_frame`, the application copy's `game_done_ns` and `source_copy_end_ns`, and the backend's `fg_start_ns`, `prepass_end_ns`, `generated_end_ns` and `batch_end_ns`. Every time is CLOCK_MONOTONIC nanoseconds, the same base as `started_ns`; zero means unknown. The render half stays zero unless the application device enabled calibrated timestamps. The backend half needs VK_KHR_calibrated_timestamps (or its EXT form) with the device and CLOCK_MONOTONIC domains; without it the backend logs `framegen-vulkan: GPU split profile unavailable; reason=calibration` once and stays off. The first deferred generated output per source has a `pacing-profile-output-gpu` version 1 record with `source` and `available`. On the game queue, `staging_start_ns` and `staging_end_ns` bracket the game-queue ordering marker and diagnostic query reset. On the worker queue, `copy_start_ns` and `copy_end_ns` bracket the copy into the acquired lower image. Older captures omit the staging fields. It is read after the render slot's fence, so it can appear a few batches after its output, and a skipped output reports `available=0`. The boundaries are GPU ordering points, so bottom-of-pipe timestamps can still cost some overlap on some drivers. Compare with the switch off before reading small differences as pacing.

`FGVK_HOST_ACQUIRE` (default on, needs a game restart to change) lets the layer signal "image ready" to the application from the CPU when the image is already free. `FGVK_HOST_ACQUIRE=0` sends every such signal through the private Vulkan queue instead, which costs one extra submit per application frame. It is a test switch for freezes: the CPU signal is the only one the [GPU stall recovery](RENDERER-ARCHITECTURE.md) can send again, so the switch also turns that recovery off. The device log prints `host_acquire=0 stall_recovery=0`.

`FGVK_HOLD=acquire` (needs a game restart to change) moves the wait of native Vulkan games that have no wait of their own back from the end of the present call into the next image request, where it was up to 2.3.0. CPU stutters then show less, but the input of many games gets older by the length of the wait. D3D games through Proton and games that NVIDIA Reflex holds do not use this wait. Unset and every other value keep the default. See [waits and latency](spec/waits.md#when-the-game-is-held-by-its-own-wait).

`FGVK_PACING_PROFILE_WAYLAND=1` implies CPU capture and adds native Wayland `wp_presentation` feedback on the application's borrowed surface. It records compositor-reported presentation timestamps/discards separately from lower-call timing, without GPU queries, commits or target-time changes. It uses a private event queue, read by the layer's socket reader thread on that display (see [WSI isolation](WSI-ISOLATION.md)) and by the application's own reader. The [capture guide](COLLECT_DIAGNOSTICS.md#lightweight-minecraft-pacing-capture) describes clock domains, bounded storage, protocol/callback gaps and ambiguous commit association. This process-start observer adds protocol and dispatch overhead; remove it after the capture.

With **Optimize game waits** enabled, Target FPS can use the GPU predictor to time a Reflex-enabled game's wake on IMMEDIATE or MAILBOX. This needs simulation markers. FGVK temporarily suspends the driver's low latency and boost settings during takeover. Turn off **FGVK controls Reflex sleep** under **Target FPS · simulation**, disable **GPU prediction** or set `FGVK_REFLEX_PREDICT=0` to let NVIDIA handle its sleep. FGVK can still apply the additional driver cap, headroom and output grid to that wake. Turn off **Optimize game waits** to leave the entire wake to NVIDIA. The explicit override `FGVK_REFLEX=0` still disables driver low latency. See [Reflex timing](spec/waits.md#reflex-limiter).

The renderer marks its private present queue as the Reflex out-of-band present queue (`vkQueueNotifyOutOfBandNV`), on a device whose application enabled `VK_NV_low_latency2`. It never marks the application's own queues. `FGVK_REFLEX_OUT_OF_BAND=off` leaves the mark out, any other value changes nothing. It is read once.
