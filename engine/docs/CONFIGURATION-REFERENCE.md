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

Known launchers and helpers stay inactive while their child games can match. The [shared registry](../fgvk-common/launcher_exclusions.json) owns the exact exclusions; generic `Launcher.exe` is not globally excluded. If only a launcher is detected, wait for gameplay and match the game executable instead. Maintainers can find registry changes in [the compatibility ledger](../../CLEANUPS.md).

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
| `target_output_fps` | `0` | Outputs per second, from 30 to 1000. `0` keeps the fixed multiplier. With a target, `multiplier` is ignored. With Reflex on in the game, each of its frames starts on an output time and is shown there. Other games are capped at the target divided by the lowest whole multiplier from 2 to 5 that they can keep up with. While such a game misses its cap, some of its frames get one more generated frame, so the output stays at the target. Needs in-game VSync off. A lower `base_fps_cap` wins. `FGVK_TARGET_GRID=1` leaves the game uncapped and shows real frames only where they fall on the even spacing. The settings window offers it as Target FPS. Applies live. |
| `real_present_lead` | `false` | Retired in v2.0.0. Accepted and ignored. |
| `output_route` | `auto` | How finished frames reach the window system. `auto` tries the compute queue, then DMA-BUF, then the graphics queue. `dmabuf` skips the compute queue. `graphics` skips both. The Compatibility section has a checkbox for each of the last two. Requires restart. `FGVK_COMPUTE_PRESENT` and `FGVK_DMABUF` override it. See [Wayland output selection](#wayland-output-selection). |
| `dll` | Unset | Absolute path to `Lossless.dll`. Required for Lossless Scaling. Applies to a running game. |
| `optical_flow` | `true` | Built-in optical flow with fixed 100% Flow Scale. `false` selects Lossless Scaling and uses the profile's Lossless settings. Applies to a running game. |
| `allow_fp16` | `false` | Defaults to FP32. Set `true` to request FP16 for the optical-flow coarse search and compatible LSFG models. The renderer uses FP32 when the GPU lacks the feature or the `Lossless.dll` has no FP16 models. Requires restart. [Experimental source builds](BUILDING-FROM-SOURCE.md#experimental-forced-lsfg-fp16) have separate limits. |
| `base_fps_cap` | `0` | Real-frame cap; `0` disables it. With Frame Generation on, the minimum frame interval a Reflex-enabled game requests is raised to this cap's interval, so the game holds the cap itself. With Frame Generation on, an AMD anti-lag `maxFPS` the game sets is limited to this cap, rounded up. |

HDR10/PQ swapchains (`A2B10G10R10_UNORM_PACK32` or `A2R10G10B10_UNORM_PACK32` with `HDR10_ST2084_EXT`) and linear scRGB swapchains (`R16G16B16A16_SFLOAT` with `EXTENDED_SRGB_LINEAR_EXT`) get frame generation in linear light, with no setting to choose it. Other HDR colour spaces (HLG, Dolby Vision, extended sRGB nonlinear) pass through without frame generation. Under Wine on native Wayland, the same two HDR pairs arrive as `PASS_THROUGH` and get frame generation too.

See [Fixed pacing](WSI-ISOLATION.md#fixed-pacing-paths) for pacing details.

### Swapchain

| Setting | Default | Meaning |
| --- | --- | --- |
| `swapchain_image_count_compatibility` | `false` | Preserves the application's requested minimum for the driver swapchain. The private game image count is independent of this setting. Requires restart. |

### Retired keys

The settings window writes `last_target_output_fps` when a multiplier replaces a target, so that Target FPS returns to that rate. The renderers ignore it.

The renderer ignores the retired `batch_hold` key and omits it from configuration exports. The settings window preserves unknown keys when editing existing profiles.

The `pacing_correction` key is accepted and ignored. Its `FGVK_REAL_OFFSET_US` and `FGVK_ONSCREEN_CORRECTION` overrides are retired.

The spatial scaler was removed. `scaling_enabled`, `scaling_method`, `scaling_factor`, `scaling_supersampling`, and `scaling_sharpness` (and their `FGVK_SCALING_*` environment variables) are retired. They are accepted and ignored, so old files still load, and framegen-vulkan does not write them.

The `gamescope_vrr_mode` and `frame_generation_refresh_threshold` keys and the `FGVK_GAMESCOPE_VRR_MODE` and `FGVK_FRAME_GENERATION_REFRESH_THRESHOLD` overrides were removed with Gamescope support. Existing files still load; the keys and overrides are ignored, and the keys are omitted when the file is next written.

`[profile.handheld]` and `[profile.docked]` tables in old files are accepted and ignored.

The `low_latency` profile key is retired: it is accepted and ignored and never written, because just-in-time release is always on with Frame Generation at a cap.

`gpu_headroom_percent` and its `FGVK_GPU_HEADROOM_PERCENT` override were removed with GPU Headroom. Old files still load; the key is accepted and ignored, and framegen-vulkan does not write it.

The Adaptive keys `adaptive`, `adaptive_max_multiplier`, `adaptive_auto_base_fps_cap`, `adaptive_fractional_real_frame_priority`, `adaptive_target_refresh_rate`, `target_fps`, `dynamic_cadence_recovery`, and `dynamic_cadence_probe_interval_seconds` were removed with Adaptive generation. Old files still load; these keys are accepted with any value and ignored, a profile with `adaptive = true` runs Fixed with its `multiplier`, and framegen-vulkan does not write them. Their `FGVK_ADAPTIVE*`, `FGVK_TARGET_FPS`, and `FGVK_DYNAMIC_CADENCE_*` overrides are no longer read.

### Performance and device selection

| Setting | Default | Meaning |
| --- | --- | --- |
| `flow_scale` | `0.8` | LSFG motion-estimation resolution from 0.25–1.0. Lower values reduce GPU cost and may reduce quality. |
| `performance_mode` | `false` | Uses the lighter LSFG model. |
| `gpu` | Automatic | Optional GPU name, vendor/device ID, or PCI bus ID. Cross-GPU Frame Generation is unsupported. |
| `pacing` | `none` | Compatibility field; `none` is the only supported value. |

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
| `live_readings` | `0` | Exports `FGVK_LIVE_READINGS=1` for the Live panel. |
| `log_pacing` | `0` | Exports `FGVK_PACING_PROFILE=1`: light pacing summaries. |
| `log_trace` | `0` | Exports `FGVK_PACING_PROFILE_TRACE=1`: every present, acquire and wait. Larger file. |
| `log_wayland` | `0` | Exports `FGVK_PACING_PROFILE_WAYLAND=1`: compositor presentation feedback. |
| `log_gpu_cost` | `0` | Exports `FGVK_PACING_PROFILE_GPU_SPLIT=1` and `FGVK_PACING_PROFILE=1`: frame-generation GPU time. Does not change pacing. |
| `log_present` | Not written | Retired. `0` or `1` is still accepted and ignored. |

A live readings or logging key exports its variable only when the caller has not already set that variable, so a value in the launch options always wins, including `=0`. The Logging section of the `fgvk` settings window writes the four `log_*` keys.

## Environment-only configuration

Set `FGVK_ENV=1` to build one profile from environment variables instead of TOML:

- backend: `FGVK_DLL_PATH`, `FGVK_NO_FP16` (`0` requests FP16, `1` or unset uses FP32);
- Fixed and identity: `FGVK_GPU`, `FGVK_MULTIPLIER`, `FGVK_FRAME_GENERATION_PROVISIONED`, `FGVK_FRAME_GENERATION_ENABLED`, `FGVK_BASE_FPS_CAP`;
- Compatibility: `FGVK_SWAPCHAIN_IMAGE_COUNT_COMPATIBILITY`; and
- resources: `FGVK_FLOW_SCALE`, `FGVK_PERFORMANCE_MODE`, `FGVK_PACING`.


The worker acquires the lower swapchain image at delivery time for paced output across present modes and window systems: it acquires, queues the final copy and presents each generated or real output at its scheduled slot. Frame generation can still run on the game queue into internal images. The Vulkan driver chooses the image index. Direct frame generation can request a third lower image for a two-image game swapchain. With IMMEDIATE, MAILBOX or FIFO_LATEST_READY, the worker checks once at the start of each batch whether the next batch on that swapchain is already ready. If so, it skips the stale batch’s generated frames and releases its private real image without waiting for any output slots. A batch that has started presenting runs to completion. If the real already owns a lower image or requires driver delivery, it takes the first freed slot.

Presentation is true FIFO. In FIFO present mode every generated and real output is shown in order, and none is skipped for being late. Only a GPU that does not finish a generated image within two seconds ends that wait. Outputs that queue up during a hitch are shown too. The queue empties while the outputs together stay below the refresh rate. At the refresh rate it stays, and each queued output adds one refresh of latency. On a compositor with commit timing, FIFO outputs of D3D12 games are also [assigned to whole refreshes](RUST-RENDERER.md#commit-timing-in-fifo) while VRR is off, which costs up to one output step plus two refreshes of latency. `FGVK_VRR_DISPLAY_TIMES=1` is a test option that also gives outputs a display time with VRR, which costs up to one output step. A game that waits for its frame to be shown, as D3D12 games do with VSync on, continues when the first output of that frame's batch is shown, so the hold of the real output does not slow it.

## Wayland output selection

For eligible 2× through 5× profiles on Wayland or X11, the layer keeps interpolation on graphics and prefers a private compute queue for Vulkan presentation. On native Wayland or Gamescope WSI with the proprietary NVIDIA driver and queue families 0 and 2, the default also attempts presentation when the driver reports no support. This violates Vulkan valid usage and risks device loss or a GPU reset. Set `FGVK_COMPUTE_PRESENT=0` to avoid unsupported presentation. The fallback at swapchain creation is [DMA-BUF output](WSI-ISOLATION.md#wayland-dma-buf-output) on Wayland and X11 with in-game VSync off, and after that the graphics queue for everything. A failed live present cannot switch transports. Other cases keep ordinary Vulkan presentation. Inside Gamescope, set `FGVK_GAMESCOPE_NV_COMPUTE=0` to disable only the NVIDIA exception. Gamescope skips direct DMA-BUF output. The renderer log identifies the selected route with `output route=compute-wsi`, `output route=dmabuf` or `output route=graphics-wsi`.

The profile's `output_route` sets the default of two switches. `dmabuf` turns compute presentation off, and `graphics` turns compute presentation and DMA-BUF off. If the game then leaves no graphics queue free, as on AMD, compute presentation is still used where the driver advertises it, because the game would get no generated frames otherwise. When `FGVK_COMPUTE_PRESENT` or `FGVK_DMABUF` is set, it decides its own switch: `0` is off and any other value is on.

Set `FGVK_COMPUTE_PRESENT=0` to skip Vulkan compute presentation. To skip both output paths, set `FGVK_COMPUTE_PRESENT=0 FGVK_DMABUF=0`. Launch with `FGVK_DMABUF=0 fgvk COMMAND` to use Vulkan presentation for that process. For Proton, `PROTON_USE_WAYLAND=1` requests native Wayland on compatible versions. Keep a 2× through 5× profile active, and select SDR for this experiment. With pacing capture enabled, look for `operation=dmabuf-output` and `active=1` on the measured swapchain. A reserved compute queue alone does not establish that DMA-BUF was used.

For a compositor advertising `wp_commit_timing_manager_v1` and a monotonic presentation clock, `FGVK_DMABUF_COMMIT_LEAD_US=1000` lets the deferred worker send a buffer up to 1 ms early with the original presentation deadline. The default is off. Values from 1 through 2000 are in microseconds, limited to a quarter of the output interval. Invalid values turn the experiment off. Check for `DMA-BUF commit timing active=1` and the stamped count at shutdown. A missing protocol or unsupported clock keeps the original CPU wait. This experiment supplies Wayland commit timestamps only. It does not expose Vulkan presentation timing reports.

## Pacing profiler

`FGVK_BENCH_METERING=0 fgvk COMMAND` runs the CPU-paced control. Use `1` for the same deadlines with a provisional NVIDIA present metering request on the generated frame of each eligible 2× IMMEDIATE pair on native Wayland. Use `2` to let the driver space the two presents. After a successful metered generated present, the worker starts the private real output as soon as its dependencies allow. It keeps batch readiness, synchronization and the source cap. The driver may present the frames unevenly or the compositor may discard generated frames.

The deferred worker needs a device with present metering enabled. Application metering and explicit timing targets take precedence. All three modes enable CPU, GPU split and Wayland capture and disable real present lead unless explicitly overridden. An active real present lead keeps CPU pacing. Restart the game between runs and omit `FGVK_BENCH_COPY_PHASE`. The two benchmark switches are mutually exclusive.

The session header records `bench_metering`. Check for `metering_frames=2` and the raw driver value `metering_feedback` on generated output records. In mode `2`, `metering_no_wait=1` on the following real confirms the worker skipped its CPU pacing wait. Verify spacing and discards with Wayland feedback. Remove the switch for normal play.

Run `FGVK_BENCH_COPY_PHASE=0 fgvk COMMAND` for the Cyberpunk copy scheduling control. Restart the game with `1` for marker-based scheduling or `2` for a fixed advance. All three settings enable CPU, GPU split and Wayland capture and disable real present lead unless explicitly overridden. Leave the variable unset for normal play. The launcher leaves the saved profile alone.

Both experiments target 2× IMMEDIATE with private real images, real present lead off, and no application metering or explicit present timing request. Mode `1` tries to acquire and submit the real copy 160–340 µs before its slot when the preceding real's GPU marker suggests a long wait. It needs a calibrated marker and matching Wayland feedback ID. Mode `2` targets 300 µs before each eligible real slot, even without a marker. The worker makes one nonblocking attempt while time remains. A busy image falls back to the usual acquisition at the deadline. The present keeps its original target.

The session header records `bench_copy_phase`. Real outputs with an early attempt record the requested advance in `copy_phase_ns` and whether preparation succeeded in `copy_phase_prepared`. Compare displayed intervals and discards using Wayland feedback.

`FGVK_PACING_PROFILE_TRACE=1` enables per-source CPU phases/settings, individual outer present/acquire/wait calls, worker readiness/queue-lock timing, and native Wayland feedback. It implies CPU and Wayland profiling, but not backend GPU timing (add `FGVK_PACING_PROFILE_GPU=1` for source-tagged GPU batches, which changes pacing as described below), retains mapped ELF build and process/profile identity, and preserves the beginning of a private 512 MiB capture in the capture directory before stopping explicitly. It adds per-call file publication and observer overhead without changing saved settings, introducing host GPU waits or querying fences before presentation. The trace does not select a different presentation path; generated copies stay on the deferred worker. Its observers still add CPU and logging cost. See the [detailed frame trace](COLLECT_DIAGNOSTICS.md#detailed-game-frame-trace) for raw capture retention, exact/missing joins, private JSON export and the optional protocol companion.

`FGVK_PACING_PROFILE=1` enables independent process-start CPU pacing/phase summaries and application acquire/present observations without broad presentation diagnostics. The default is a private, bounded timing-only capture under `~/fgvk-logs`, or `${TMPDIR:-/tmp}` if the home directory is unavailable or the log directory cannot be used. `FGVK_PACING_PROFILE_LOG` selects a new absolute file or `stderr` for console-only output. See the [pacing capture guide](COLLECT_DIAGNOSTICS.md#lightweight-minecraft-pacing-capture). `FGVK_PACING_PROFILE_GPU=1` additionally enables backend GPU timestamp collection and implies the CPU capture. To read completed queries the backend waits for every in-flight batch on each source, on the application's present thread, so the game's present can be held for most of a GPU frame and its frame rate drops. Use this switch to measure GPU work. That measurement excludes game rendering, application-device copies and scanout. Profiling changes no saved profile or pacing policy.

`FGVK_PACING_PROFILE_GPU_SPLIT=1` adds non-draining GPU boundaries to a `FGVK_PACING_PROFILE=1` capture. It has no effect without that switch and does not imply `FGVK_PACING_PROFILE_GPU=1`. It never drains or waits on in-flight work, changes no wait, path or schedule, and does not make the drained GPU profile active. The backend reads each batch's boundaries only after the existing completion fence has signalled, and a query that is not ready yet is skipped. Each completed generated backend batch emits one `pacing-profile-gpu-split` version 1 record, correlated to its source with `source`, `backend_frame`, the application copy's `game_done_ns` and `source_copy_end_ns`, and the backend's `fg_start_ns`, `prepass_end_ns`, `generated_end_ns` and `batch_end_ns`. Every time is CLOCK_MONOTONIC nanoseconds, the same base as `started_ns`; zero means unknown. The render half stays zero unless the application device enabled calibrated timestamps. The backend half needs VK_KHR_calibrated_timestamps (or its EXT form) with the device and CLOCK_MONOTONIC domains; without it the backend logs `framegen-vulkan: GPU split profile unavailable; reason=calibration` once and stays off. The first deferred generated output per source has a `pacing-profile-output-gpu` version 1 record with `source` and `available`. On the game queue, `staging_start_ns` and `staging_end_ns` bracket the game-queue ordering marker and diagnostic query reset. On the worker queue, `copy_start_ns` and `copy_end_ns` bracket the copy into the acquired lower image. Older captures omit the staging fields. It is read after the render slot's fence, so it can appear a few batches after its output, and a skipped output reports `available=0`. The boundaries are GPU ordering points, so bottom-of-pipe timestamps can still cost some overlap on some drivers. Compare with the switch off before reading small differences as pacing.

`FGVK_PACING_PROFILE_GPU_PASSES=1` adds per-step GPU timestamps to a capture that already has `FGVK_PACING_PROFILE=1` and `FGVK_PACING_PROFILE_GPU_SPLIT=1`; without both it has no effect. The backend writes one timestamp after each serial step of a batch (prepass: `mipmaps`, `alpha0.s0` to `alpha0.s2`, `alpha1`, `beta0`, `beta1.0` to `beta1.3`; first generated output: `gamma0.j`, `gamma1.j`, `delta0.k`, `delta1.k` and `generate`), reads them only after the batch fence has signalled, and aggregates each step over 240 generated batches into the p50 and p95 of its duration. Each step emits one `pacing-profile-gpu-pass` version 1 record with `step`, `name`, `batches`, `p50_ns` and `p95_ns`. The timestamps are bottom-of-pipe boundaries and cost some overlap; compare with the switch off before reading small differences as pacing.

`FGVK_FG_INLINE` (default on, needs a game restart to change) attaches frame generation to the application's own Vulkan device and queue. `FGVK_FG_INLINE=0` uses the separate private device instead. The backend records prepass and generation on the game's graphics queue inside its present call; the source copy is submitted first, and the generated and real presents keep their existing path. Device creation also enables `shaderFloat16` (when FP16 is configured and supported), `shaderStorageImageExtendedFormats` (when supported) and the calibrated-timestamps extension (when supported), keeping every feature the application already enabled. The device log prints `framegen-vulkan: inline frame generation: device attached, queue_family=<n>` once a device attaches, or `framegen-vulkan: inline frame generation unavailable: <reason>` and uses the separate device for that device. The presentation worker still acquires lower images at delivery time for paced real and generated outputs. The per-second `pacing-profile` line prints `fg_inline=1` for an attached context. Only the exact value `0` is off; unset, empty and other values attach. Read once per process.

`FGVK_HOST_ACQUIRE` (default on, needs a game restart to change) lets the layer signal "image ready" to the application from the CPU when the image is already free. `FGVK_HOST_ACQUIRE=0` sends every such signal through the private Vulkan queue instead, which costs one extra submit per application frame. It is a test switch for freezes: the CPU signal is the only one the [GPU stall recovery](RENDERER-ARCHITECTURE.md) can send again, so the switch also turns that recovery off. The device log prints `host_acquire=0 stall_recovery=0`.

`FGVK_HOLD=acquire` (needs a game restart to change) moves the wait of native Vulkan games that have no wait of their own back from the end of the present call into the next image request, where it was up to 2.3.0. CPU stutters then show less, but the input of many games gets older by the length of the wait. D3D games through Proton and games that NVIDIA Reflex holds do not use this wait. Unset and every other value keep the default. See [waits and latency](spec/waits.md#when-the-game-is-held-by-its-own-wait).

`FGVK_PACING_PROFILE_WAYLAND=1` implies CPU capture and adds native Wayland `wp_presentation` feedback on the application's borrowed surface. It records compositor-reported presentation timestamps/discards separately from lower-call timing, without GPU queries, commits or target-time changes. It uses a private event queue, read by the layer's socket reader thread on that display (see [WSI isolation](WSI-ISOLATION.md)) and by the application's own reader. The [capture guide](COLLECT_DIAGNOSTICS.md#lightweight-minecraft-pacing-capture) describes clock domains, bounded storage, protocol/callback gaps and ambiguous commit association. This process-start observer adds protocol and dispatch overhead; remove it after the capture.

`FGVK_REFLEX_BACKLOG=1` enables an extra wait when the game repeatedly runs ahead of the GPU with Reflex and frame generation active. Recovery is off by default. Leave the variable unset or set it to `0` for normal Reflex behavior. Restart the game after changing this switch. A recorded `wait-semaphores` call can include `reflex_backlog_ns`, the time fgvk added after the driver wait succeeded.

`FGVK_REFLEX_CAP=0` is a process-start diagnostic switch that forwards the application's Reflex minimum interval unchanged. The configured fgvk cap continues to apply through the layer's existing limiter. Reflex sleep mode, Boost and frame attribution retain their usual behavior. Leave the variable unset for the baseline, where fgvk can raise the forwarded interval to match its effective base cap.

Unset marks fgvk's private present queue as the Reflex out-of-band present queue (`vkQueueNotifyOutOfBandNV`), and so does `FGVK_REFLEX_OUT_OF_BAND=present` or any other value that is not listed here. `FGVK_REFLEX_OUT_OF_BAND=render` marks the render queue, and `FGVK_REFLEX_OUT_OF_BAND=off` marks nothing. Read once. It applies only to a device whose application enabled `VK_NV_low_latency2`, and never to the application's own queues. The per-second pacing summary prints `reflex_oob=` (0 none, 1 present, 2 render).

## Presentation acquisition timeout

`FGVK_PRESENT_ACQUIRE_TIMEOUT_MS` limits how long framegen-vulkan waits for generated-image availability before native recovery. Constrained Fixed image pools enforce a 50 ms limit when no explicit value is set. For a focused stall reproduction, try `25` and include the log. See [presentation recovery](LIFECYCLE.md) for deadline and fallback rules.
