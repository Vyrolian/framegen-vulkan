# Configuration

framegen-vulkan reads its profiles from `~/.config/framegen-vulkan/conf.toml`. Edit the file in any text editor. framegen-vulkan reads it when a game starts, so most changes apply to the next launch; settings marked live in [Applying changes](#applying-changes) can change while the game runs. Check each edit with `~/.local/bin/fgvk cli validate`. The [configuration reference](CONFIGURATION-REFERENCE.md) lists every field, default, and environment variable.

## Quick start

1. Create `~/.config/framegen-vulkan/conf.toml` from the example below.
2. Set `active_in` to the game's executable name, such as `Game.exe`. Match the game's process, not its launcher, Steam title, or ROM filename.
3. Enable Frame Generation for that profile.
4. Add `~/.local/bin/fgvk %command%` to the game's Steam launch options, then start the game.
5. Run `~/.local/bin/fgvk cli validate` after each change.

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

framegen-vulkan activates on the next launch of a matched process. Games without a match use the default profile: a new configuration starts with **Main profile** as the default, and **Set as default** in the settings window moves it to the selected profile. There is always one default profile. Set the game's Steam launch options to `fgvk %command%`. Per-game matches take priority over the default. `FGVK_PROFILE` selects an exact profile and takes priority over both.

### Frame generation backend

The Lossless backend (`optical_flow = false`) requires Lossless Scaling's `Lossless.dll`, from its `lsfg-vk` branch in Steam (**Properties** > **Betas**). Turning on **Use Lossless Scaling** checks the configured DLL, looks in the Steam libraries if that one does not work, and stays off if none has the Vulkan models. The settings window also shows a message when the DLL of a profile has gone missing or changed to another branch. If the DLL of a game's profile is missing or has no Vulkan models at launch, `fgvk` does not start the game. It opens a window with the reason and a button to the settings. Flatpak launches are not checked. The Renderer never searches for the DLL on its own.

The built-in optical-flow interpolator is the default. It uses the same Frame generation multiplier, runs without `Lossless.dll`, and fixes Flow Scale at 100%. Check **Use Lossless Scaling** to select it for the current profile. A running game changes over about half a second after the save, with a short hitch while the other model is built. If that model cannot be built, the game keeps the current one. The profile keeps its Flow scale, Performance mode and Lossless.dll path when you switch back to the built-in interpolator.

There is one built-in model, Sleet. It runs at every resolution, in SDR and HDR, from 2× through 5×, on NVIDIA, AMD and other devices with Vulkan 1.3 that can run compute shaders in subgroups of 32. On other GPUs, such as AMD cards before the RX 5000 series, the game runs without generated frames and the log says so. Lossless Scaling may still work there.

Sleet works at every resolution and in HDR, directly on the game's own pictures. Fast mode is the default. It keeps neural HUD separation and simplifies motion tracking and reconstruction to reduce GPU time. Fast camera turns can leave trails around characters, moving labels and translucent details. Set `FGVK_SLEET_FAST=0` before launching the game to select full quality, and unset it to return to Fast. Check for `model=sleet` and `fast=1` or `fast=0` in the renderer log. The setting has no effect on Lossless Scaling.

If the compositor misses refreshes during 2× generation, try `FGVK_SLEET_SPLIT=1` for one launch. When the renderer log says `model=sleet` and `split=1`, Sleet divides its work into three ordered pieces on the same queue. This can let the compositor run sooner on a busy GPU. It can also increase generation time. Compare displayed FPS, discarded frames and game FPS in the same scene. Unset the variable to restore normal scheduling. The experiment only applies when Sleet is set up for one generated image per source.

## Settings window

Run `~/.local/bin/fgvk` with no arguments to open the settings window. A second settings invocation exits if the window is already open. You can still launch games with `fgvk <command>`. The window edits `~/.config/framegen-vulkan/conf.toml`, keeps its comments, and writes the file atomically. If the file is invalid, the window shows the problem and leaves the file unchanged. Changes made in a text editor appear in the window while it is open.

The sidebar opens **Game profiles**, **Global settings**, **Log analyzer** and **Themes**. Use **Game profiles** to assign games and set frame generation, the game FPS limit, Lossless Scaling and precision. One profile can cover several games.

| Control | What it sets |
| --- | --- |
| Profile | Chooses the profile to edit. New carries over the selected profile's FP16 choice and starts with factory settings for everything else and an empty Games list. With no profile selected, New uses FP32. Rename and Delete manage profiles. |
| Set as default | Makes the selected profile the default for games launched through `fgvk` that have no per-game match. The button is disabled on the default profile, and the default profile cannot be deleted until another profile is set as the default. |
| GPU | **Auto (game GPU)** uses the settings for the GPU chosen by the game. If you select a GPU, the profile runs only on that GPU. Restart the game to apply. |
| Games | Lists the `active_in` entries. Type an executable name and press Add, or choose Pick running… to add a program that is running now. The × button removes an entry. |
| Frame generation | `Off`, a fixed `2x` to `5x` multiplier or `Target FPS`. |
| Flow scale | `flow_scale` from 25% to 100%, shown while Use Lossless Scaling is checked. Higher values track motion more precisely and cost more GPU time. |
| FPS limit | Optional real-FPS cap for fixed multipliers, stored as `base_fps_cap`. Target FPS hides this control and ignores its value. Switching back restores it. |
| Performance mode | `performance_mode` for the selected profile, shown while Use Lossless Scaling is checked. |
| Use Lossless Scaling | `optical_flow = false` for the selected profile. Applies to a running game. |
| FP16 | `allow_fp16` for the selected profile. Off uses FP32. When enabled, the renderer checks whether the game's GPU supports FP16. Speed depends on the model and GPU. Restart the game to apply. |
| Live readings | Collect timing and GPU statistics for this profile on the next launch. Select **Open in Log analyzer** beside the checkbox to go straight to the **Live readings** tab. |
| Lossless.dll | The selected profile's `dll` path. Browse opens the desktop file picker. Auto-locate searches Steam libraries, including those in `libraryfolders.vdf`. The window saves only a DLL with the Vulkan models. |

Typed values apply when you press Enter or leave the field. Sliders apply when you release them, and buttons apply at once. Live settings change a running game; restart-only settings apply the next time the game starts. See [Applying changes](#applying-changes).

### Frame generation and pacing

**Target FPS** (`target_output_fps`) sets the requested output rate. Reflex games can start on the output grid. Other games use a source cap and adjust the multiplier as the load changes. Set the target at or below your display's refresh rate and turn off in-game VSync. Target FPS uses more GPU memory and can add delay compared with a fixed multiplier.

In **Target FPS**, set the FPS you want on screen. FGVK chooses how many frames to generate, up to 5×. The saved fixed-mode limit has no effect, even if you set it before switching modes. The display refresh rate and the game's own limits can still restrict output.

### Advanced options

Open **Global settings** and choose a GPU. Changes to output, copies and pacing apply to all profiles on that GPU. Switching GPUs in this menu only changes which settings you edit. Restart running games to apply changes.

If KWin drops frames with VSync off on AMD RADV, try **Frame output → Use MAILBOX instead of IMMEDIATE**. Restart the game and check **Live readings**. With the workaround active, a game requesting IMMEDIATE shows MAILBOX for real and generated output. It applies to Vulkan presentation on Wayland and disables tearing even during direct scanout. Turning VSync on in the game still selects FIFO.

To reuse your timing settings, select the destination GPU first. Under **Manual pacing**, open **Copy from another GPU**, choose the source GPU and click **Copy**. This copies all pacing controls once. Both GPUs keep their own frame output, copy queues and profile assignments. You can use either an installed GPU or a previously configured GPU as the source.

If you replace a GPU, its settings remain saved. Select the old GPU in **Global settings** to manage it when the launcher no longer detects it. **Migrate to…** moves its settings and assigned profiles to another GPU. Review the affected profiles and confirm before replacing existing settings. **Forget GPU…** removes the old GPU’s settings and returns those profiles to **Auto (game GPU)**. Use **Retry** if a GPU is missing temporarily.

The game chooses its own GPU. If you require a different GPU in **Game profiles**, the game runs with frame generation off. Open the affected profile to see both GPU names. This warning works with Live readings off. Select **Auto (game GPU)** or change the game’s GPU, then restart the game.

If the game sees a GPU the settings window cannot detect, enter the exact Vulkan GPU name at the bottom of either GPU menu and choose **Use**. The menus also list previously configured GPUs and GPUs reported by running games with a mismatch.

**Current auto** previews each automatic choice for the selected GPU, even if you have chosen a manual setting. Games may claim queues or use surfaces that require a fallback. Enable **Live readings** before launch to see the running profile's actual output, copy queue and buffer use. A live label marks automatic choices reported by the renderer.

**Generated frames** defaults to **Direct**. The built-in model draws the first generated frame straight into a free screen image when possible. This can require up to three extra images. Later generated frames and unsupported paths still use copies. Choose **Copy** to draw every generated frame into a separate image and then copy it to the screen. Existing saved choices stay in effect.

**Output** chooses how frames reach the screen. **Auto** tries Compute, DMA-BUF and Graphics in that order. **Compute** skips DMA-BUF. **DMA-BUF** prefers a direct connection to the compositor for SDR on the same GPU, on Wayland or Xwayland 24.1 and later outside Gamescope. **Graphics** prefers the graphics queue. The renderer can fall back to compute presentation when the game leaves no graphics queue free. Kepler and Maxwell GPUs always use graphics output or native presentation.

**Frame copy queue** applies to compute output. **Auto** prefers a dedicated transfer queue on supported Mesa drivers and a spare video encode queue on proprietary NVIDIA. **Encode** is greyed out unless the selected GPU has a supported NVIDIA encode queue. It copies pixels without recording video. **Transfer** asks for a dedicated transfer queue. Both choices fall back to **Compute** when unavailable. **Graphics** puts real copies on the game's own queue when possible. On AMD RADV the native launcher enables [experimental transfer support](CONFIGURATION-REFERENCE.md#wayland-output-selection) for eligible launches.

**Buffer copies** controls the intermediate GPU buffer for worker copies. **Auto** uses it on proprietary NVIDIA when the worker copies on compute, including DMA-BUF. Auto skips it on separate Encode and Transfer queues and on other drivers. **On** forces the extra step and **Off** copies directly between images. Graphics output, real copies on the game's queue and frames drawn directly into screen images bypass this setting.

**Separate presentation device** defaults to **Auto**. FGVK can use a second Vulkan device on the same GPU to keep unrelated game work from delaying the compositor. Auto and **On** currently try this on RADV with Compute output on Wayland, XWayland or Gamescope and Auto, Transfer or Compute copies. **Off** uses the game's device. Incompatible selections grey out the buttons and preserve the saved choice. Restart the game to apply changes. Live readings and Global settings show which device is running. The launch log says `separate presentation device active` when the second device is in use.

**Overlap frame generation** lets the separate device start the next batch between two presentations. It can help a busy GPU keep up but can add latency in lighter scenes. It defaults to on.

**AMD Anti-Lag → Align game input with Target FPS** is on by default. FGVK times the next Anti-Lag input read on the Target FPS clock. With matching input and present IDs, it also uses the input time to place generated frames. Without IDs, it uses the game’s present times for placement. The game’s own Anti-Lag FPS limit still applies. Turning this setting off keeps the ordinary Anti-Lag wait and uses present times for Target FPS. **Optimize game waits** controls whether FGVK takes over the wait at all.

Under **Global settings → Manual pacing**, expand a group to adjust its [individual controls](CONFIGURATION-REFERENCE.md#manual-pacing). Switches use checkboxes. A scrollbar appears when a dropdown has more choices than fit in the menu. Switching modes keeps each mode’s values. Hover over a control to see its effect. A changed group shows a count. Each changed control has its own Reset button.

**Game waits → Optimize game waits** is on by default. Turn it off to let the game and driver decide when to sample input. FGVK leaves Reflex and Anti-Lag timing alone and stops extending the game’s waits. It still enforces the applicable source cap at present, spaces the output frames and waits for images to be safe to use. Target FPS uses the ordinary game rate divisor and presentation times. This can change game FPS and input latency. The disabled controls keep their saved values. Restart the game to apply.

**Fixed spacing** applies to fixed 2× through 5×. **Frame interval history** sets how many recent frame intervals to use when estimating the next one. **Midpoint correction** uses recent presentation durations for real and generated frames separately to center generated frames. Choose **Off** to disable that adjustment. Each history accepts Off or 1 to 32 samples and defaults to four. One uses the latest measurement without averaging. With frame interval history off, only the effective game or display cap provides spacing. With no cap, outputs may arrive together. A long history smooths noise but can lag behind changes in the game.

**Frame interval source** defaults to **G1**, which measures when the GPU finishes the first generated frame. **Real** measures when the GPU finishes the source copy. Both apply at fixed 2×–5× with frame interval history enabled and generation on the game queue, including FIFO and FIFO_RELAXED. FGVK still waits for each generated frame before showing it. If GPU timestamps are unavailable it uses the worker's observations.

Under **Target FPS · rate selection**, **Game rate divisor** applies when exact simulation timing is missing. A manual divisor of 2× at 170 FPS aims for 85 game FPS. If a heavy scene reduces the game to 34 FPS, each frame can immediately use four generated images to keep the 170 FPS target. Below 34 game FPS even five outputs per game frame cannot sustain 170 FPS. A slower display, late images or a blocked present can also reduce the displayed rate.

Auto uses the time the game and GPU need. **Confirm rate change** defaults to 80 game frames for decisions based on average load. Auto starts counting immediately after a cap change. It can raise the game cap after 16 consecutive frames with measured spare time if even the slowest fits the faster rate. There are no scheduled attempts to run faster.

**Cap tolerance** applies to game frame time. At the default 2%, Auto can keep the 85 FPS game cap when the game fluctuates between 84 and 86 FPS. After a heavier scene, a confirmed increase requires the workload to fit the 85 FPS budget. A faster decision after just 16 intervals requires 2% headroom on every frame. Explicitly saved tolerances still apply.

Under **Target FPS · output timing**, **Recovery limit** controls how quickly the renderer removes delay above the measured reserve, with or without Reflex. The default 1% allows a temporary speedup to 161.6 FPS at a 160 FPS target. That saves up to 62 µs per output. Set 0% to disable recovery. At the FIFO refresh limit, the display cannot run faster, so queued delay may persist. Recovery leaves the game clock alone. The older `pacing_delay_decay` setting is ignored.

If timing goes missing for a full confirmation period, Auto releases the cap it inferred from a heavy scene. The game can return to half the target. The renderer fills the gaps with up to four generated frames. Real frames can be less evenly spaced during this fallback. Manual divisors and exact Reflex timing keep their usual behavior. **Target FPS · source timing** and **Target FPS · output timing** control frame measurements and the output schedule separately.

With VSync enabled, the requested target still applies up to the detected refresh rate. On a fixed 240 Hz display, 120 FPS can use every second refresh. At 160 FPS the requested 6.25 ms interval spans one and a half refreshes, so the display may alternate between one and two refreshes per frame.

Under **Target FPS · simulation**, **Compensate for simulation start delay** shortens a long wait after missing a slot to allow time for the game to begin simulation. **Allow extra time for late wakes** lets the game continue immediately just past the normal cutoff when recent simulation starts leave enough room. Both use **Wake history** and require exact simulation markers and a non-FIFO output.

**FGVK controls Reflex sleep** defaults to On. With GPU prediction enabled, eligible Target FPS sessions use FGVK’s predicted wake time. Turn it off to leave the sleep to NVIDIA. The panel dims **FGVK driver cap** and **Reflex headroom** when both FGVK sleep control and GPU prediction are enabled, regardless of individual profile limits. Turning off the driver cap also dims headroom. Games that fall back to NVIDIA timing still use the saved driver settings. Headroom raises the driver cap by the selected percentage while the display target stays the same.

**Reset pacing to defaults** restores the manual controls, both four-sample histories, both wake switches, eight frames of wake history and 8% headroom for the selected GPU. It leaves all output and copy choices intact.

## Themes

Choose colours on the **Themes** page. A change applies at once and is saved to `~/.config/framegen-vulkan/ui.toml` as `theme = "…"` and `catppuccin_accent = "…"`. That file is separate from `conf.toml`, which the layer reads, so the theme choice never reaches the layer. Built-in themes are the four Catppuccin flavours (Mocha is the default; Latte, Frappé and Macchiato are the others), Dracula, Nord, Gruvbox Dark, Tokyo Night, Solarized Dark and Solarized Light. The built-in palettes follow each theme's public colour specification.

The Accent list appears while a Catppuccin theme is selected and its file does not set an accent. It offers the fourteen Catppuccin accents, and the default is Blue. A theme file's `catppuccin_accent` or `accent` key takes precedence over the list. Error and success colours stay red and green whatever accent is chosen.

Custom themes are `*.toml` files in `~/.config/framegen-vulkan/themes/`, or in `$XDG_CONFIG_HOME/framegen-vulkan/themes/` when that variable is set. Press Reload themes after adding or editing one. The example in `~/.local/share/doc/framegen-vulkan/themes/example.toml` (or `/usr/share/doc/framegen-vulkan-bin/themes/example.toml` from the Arch package) lists every key. `name` is required. `base` names the built-in theme whose keys the file inherits, and defaults to Catppuccin Mocha. Colours are `"#rrggbb"` or `"#rrggbbaa"`. The key `background` sets the window background, which the palette calls `base`. A file that cannot be read or parsed is skipped, and the window shows a note that names the file and the line. An unknown key is ignored with a note.

## Profiles

Each `[[profile]]` has a unique `name`. `active_in` lists executable names, process names, or executable-path suffixes. A whole file name wins over the end of a longer one, so `Game.exe` does not take the profile of `XComGame.exe`. Copy a profile block to create a variant for another game.

### Launcher exclusions

Known launchers and helpers stay inactive while their child games can match. The [shared registry](../rust/config/launcher_exclusions.json) owns the exact exclusions; the generic `Launcher.exe` name is not excluded globally. If only a launcher is detected, wait for gameplay and try again.

## Frame Generation

Enable `frame_generation_provisioned` before launching to allow Frame Generation in that process. `frame_generation_enabled` is live: `false` pauses generation, and `true` resumes it.

| Setting | What it does |
| --- | --- |
| `multiplier` | Fixed output multiplier, 2–5. Start at 2. |
| `base_fps_cap` | Limits real FPS with a fixed multiplier. Target FPS ignores the saved value. |

Older files can still contain `adaptive`, `adaptive_max_multiplier`, `adaptive_auto_base_fps_cap`, `adaptive_fractional_real_frame_priority`, `adaptive_target_refresh_rate`, `target_fps`, `dynamic_cadence_recovery`, and `dynamic_cadence_probe_interval_seconds`. These keys are accepted and ignored: a profile with `adaptive = true` runs Fixed with its `multiplier`, and framegen-vulkan does not write them.

## Performance and device selection

| Setting | What it does |
| --- | --- |
| `flow_scale` | 25–100% motion-estimation resolution; lower saves GPU work at a quality cost. |
| `performance_mode = true` | Uses the lighter Frame Generation model, which reduces GPU work with potentially more artifacts. |
| `allow_fp16` (restart) | FP16 for supported Frame Generation models; `false` uses FP32. |
| `live_readings` (restart) | Enable the live panel for this profile. New profiles start with `false`. |
| `dll` | Path required by the Lossless backend, only with `optical_flow = false`. |
| `gpu` (restart) | Exact Vulkan GPU name required for frame generation. Empty or omitted allows any game GPU. |
| `swapchain_image_count_compatibility` (restart) | Leaves the game its own swapchain, so there are no generated frames. Only to find out whether a problem comes from the renderer's swapchain. |

## Global renderer settings

Output, frame copies and manual pacing apply to every profile on a GPU. The settings window saves each GPU’s choices under `[gpu_settings."Exact Vulkan device name"]`. For GPUs without their own settings, `[global]` supplies the initial values. The first edit copies those values to the selected GPU’s table. Once a GPU table has any recognized renderer setting, its omitted settings use factory defaults. GPUs with identical names share a set.

If an older file has no global settings for these controls, the default profile supplies the initial values for all games. If the default is missing, the first profile supplies them. The settings window saves that choice under `[global]` on the next edit to `conf.toml` and keeps the old entries for reference. Once any of these keys is global, missing keys use their factory defaults.

| Setting | What it does |
| --- | --- |
| `output_route` (restart) | `auto`, `compute`, `dmabuf` or `graphics`. See [Advanced options](#advanced-options). |
| `compatibility = true` (restart) | Copies every generated frame. Set to `false` for Direct. |
| `copy_queue` (restart) | `auto`, `encode`, `transfer`, `compute` or `graphics` for copies with compute presentation. |
| `buffer_copy` (restart) | Force worker buffering with `true`, bypass it with `false` or omit for Auto. |
| Manual pacing (restart) | See [global keys and ranges](CONFIGURATION-REFERENCE.md#manual-pacing). |
| `copy_queue = "graphics"` (restart) | Copies real frames on the game's graphics queue. The game's own rendering cannot delay them there, but they can cost some FPS. Uses up to 8 screen images. |

Keep the defaults unless a game needs a change.

HDR10/PQ swapchains (A2B10G10R10 or A2R10G10B10) and linear scRGB swapchains (R16G16B16A16_SFLOAT) get frame generation in linear light; other HDR transfer functions pass through without it. Under Wine on native Wayland, Wine reports the same HDR pairs as `PASS_THROUGH` and sets the HDR description on the surface itself, so those swapchains get the same frame generation. `disable_hdr_exposure` in old launcher files is ignored.

`[profile.handheld]` and `[profile.docked]` tables in old files are accepted and ignored.

`gpu_headroom_percent` in old files is accepted and ignored.

## Applying changes

| Timing | Common settings |
| --- | --- |
| Restart | Enabling `frame_generation_provisioned`; `allow_fp16`, `live_readings`, `gpu`, `output_route`; `compatibility`, `copy_queue`, `buffer_copy`, pacing tuning, `swapchain_image_count_compatibility`; launcher compatibility settings |
| Live | `target_output_fps`; `frame_generation_enabled`; most Frame Generation timing and cap settings; `flow_scale`; `performance_mode`; `optical_flow`; `dll` |
| May wait for resolution change or restart | Changes needing more Frame Generation capacity |

Some live changes rebuild resources and may briefly hitch. See [Runtime transitions](RUNTIME-TRANSITIONS.md) for details.

## Launch settings

For native Steam and Proton games, use the launch option below. Flatpak applications need [Flatpak preparation](FLATPAK-GUIDE.md). The Arch package uses `/usr/bin/fgvk`. For a terminal launch, replace `%command%` with the executable and arguments.

```text
~/.local/bin/fgvk %command%
```

Standalone launch compatibility settings live in `~/.config/framegen-vulkan/launcher.conf`, and apply to every `fgvk` game:

```ini
version = 1
disable_steam_overlay = 1
enable_zink = 0
force_alsa_audio = 0
log_pacing = 0
log_trace = 0
log_wayland = 0
log_gpu_cost = 0
```

- `disable_steam_overlay`: on by default; it may reduce stutter but disables Steam's in-game overlay and FPS counter and may affect Steam Input.
- `enable_zink`: runs OpenGL through Vulkan.
- `force_alsa_audio`: changes the audio path for compatibility problems.
- `log_pacing` enables the [Rust pacing trace](spec/diagnostics.md#trace) with `FGVK_PACING_PROFILE=1`.
- `log_trace` is a legacy alias for **Pacing log**. Changing **Pacing log** clears the old alias.
- `log_wayland` enables the trace with compositor presentation feedback through `FGVK_PACING_PROFILE_WAYLAND=1`.
- `log_gpu_cost` enables the trace with GPU timestamps for the source copy, first generated image and output copies through `FGVK_PACING_PROFILE_GPU_SPLIT=1`.

Select a profile in **Game profiles** and enable **Live readings** before starting the game. Open **Log analyzer → Live readings** to see the results. Profiles without a saved choice keep the old `live_readings` setting from `launcher.conf`. **Session** and **Last 5 s** compare game, submitted and displayed FPS, frame timing, real-frame latency, GPU copy time and lost frames. Above the table, Live shows the game's requested mode, the real and generated output modes, and current direct scanout and tearing indicators from compositor feedback. Pacing and real GPU copy show median, p95 and p99 together. Compare **Schedule accuracy**, **Sent to driver** and **Shown on screen** to separate timing against the plan from changes in actual spacing. Hover for definitions, sample counts and additional percentiles when available.

On native Wayland, a real frame's latency starts at its Reflex simulation marker when available or its Vulkan present call otherwise. A dash means no valid samples. GPU copy timings use supported output queues and do not require a saved log. A new swapchain or a change in frame-generation mode starts fresh readings. See [Collect diagnostics](COLLECT_DIAGNOSTICS.md#lightweight-minecraft-pacing-capture) for the measurement details.

The logging switches default to 0 and take only 0 or 1. Enable **Pacing log** under **Log analyzer → Logging** in `fgvk`, then restart the game. **Log analyzer → Saved logs** opens the most recent log on the first visit. Choose another log or enter a file path to inspect it. A chart shows FPS, latency, frame gaps, schedule errors, generated spacing or the Reflex hold over time. Drag in it to select a period, such as a benchmark, or enter its start and end. The table below has the rows of the live readings for the whole log and for the selection, and [some more](COLLECT_DIAGNOSTICS.md#log-analyzer). Logs from before 2.0.0 get a report for each stretch of matching settings instead. Logs are saved in `~/fgvk-logs`, with `${TMPDIR:-/tmp}` as the fallback. Values explicitly set in the game's launch options take priority over the corresponding switches.

The retired `log_present` key from earlier builds is still accepted (0 or 1, no duplicates) and ignored; framegen-vulkan does not write it.

The retired `low_latency` profile key is accepted and ignored. Use **Global settings → Manual pacing → Game waits → Optimize game waits** to control when FGVK holds the game.

Enable host MangoHud with `MANGOHUD=1` in the launch option after installing MangoHud and Python 3. MangoHud reads its own configuration. See [layer ordering](LAYER-CHAINING.md#standalone-framegen-vulkan-with-mangohud).

## Advanced configuration

For every TOML field, its default, and the environment variables, see the [configuration reference](CONFIGURATION-REFERENCE.md). For problems, see [troubleshooting](TROUBLESHOOTING.md) or [collect diagnostics](COLLECT_DIAGNOSTICS.md).
