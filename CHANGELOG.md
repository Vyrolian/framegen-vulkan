# Changelog

Each release of framegen-vulkan, newest first. The full notes of each release are on its GitHub release page; [`engine/RELEASE_NOTES.md`](engine/RELEASE_NOTES.md) holds the notes of the current release.

## 2.8.0

- **AMD presentation.** On supported RADV setups, a second Vulkan device on the same GPU handles presentation and can start the next generation between presentations. Both settings are configurable per GPU.
- **AMD Anti-Lag.** Target FPS can align the game's input timing with the output schedule while respecting the game's Anti-Lag FPS limit.
- **Pacing and Direct generation.** Fixed 3× and 5× avoid an extra wait at full FIFO refresh. Direct supports compatible Lossless Scaling HDR10 output and per-queue display image counts and reservations.
- **Diagnostics.** Live readings separate schedule accuracy, driver submissions and on-screen timing. Anti-Lag latency estimates clear when the game disables Anti-Lag.
- **Compatibility.** Fixed queue ownership and duplicate presentation fence submissions, and added support for Zink color attachment feedback.

## 2.7.0

- **Direct generation and frame copies.** The built-in renderer can skip the first generated frame's copy. Compute output can use a separate copy queue on NVIDIA and Mesa. Supported HDR10 paths keep images in their packed format.
- **Pacing and VRR.** Fixed multipliers use GPU completion timestamps when available. Generated frames can go out individually, including with VSync. A missing Wayland refresh interval no longer interrupts optimized waits when a usable rate is known.
- **Target FPS.** Output scheduling adapts to changes in game speed independently of the fixed-mode FPS limit. Eligible Reflex games can use FGVK's GPU prediction to schedule simulation starts.
- **Settings.** The sidebar separates profiles, global settings, log analysis and themes. Choose output and pacing settings per GPU, copy pacing settings between GPUs or restrict a profile to a particular GPU.
- **Diagnostics.** Live readings compare the session with the last five seconds. The log analyzer also opens saved pacing logs. Traces identify slow presentation steps and long waits for swapchain locks.
- **Upgrades.** The native installer preserves locally modified files beside their replacements.

## 2.6.0

- **Frames reach the screen sooner:** without VSync, the renderer now copies each finished frame into its screen image before the time at which it is due, and only presents it at that time. The copy used to start at that time, so every frame came later by its length, and on AMD the game's next work could get in front of it. This was only so for an FPS target on AMD, now it is for every multiplier, on NVIDIA too. In a test program on a Radeon 780M at 85 FPS and 2× with a full GPU, 6 instead of 118 of 1,176 frames are lost and a real frame is ready after 16.7 instead of 20.0 ms. On an RTX 4060 Laptop GPU it is ready 0.5 to 1.4 ms sooner at 2× to 5×. On the screen, the difference was about 0.13 ms in Cyberpunk 2077, because the desktop needs most of that time anyway. With VSync, and on AMD without explicit synchronization (X11, older desktops or a Mesa older than 25), nothing changes.
- **Generated frames in the middle with copies ahead:** the driver takes longer to present some frames than others. The renderer measures that and moves generated frames by the difference. In Cyberpunk 2077 on an RTX 4060 Laptop GPU at 85 FPS and 2×, they are typically 75 to 80 µs off the middle, 84 to 89 µs without this rule. In 2.5.0 it was 50 to 53 µs: a generated frame that is finished only just in time has no time left for its copy, and the real one after it now has. This is most visible with an FPS cap or at low frame rates on NVIDIA, where a test program shows generated frames up to 0.5 ms further off the middle.
- **Without Reflex, no more lost speed in games with their own FPS limiter:** the renderer tries how late a frame can start in games that wait for the graphics card themselves. In a game that keeps a fixed pace instead, it judged this by the end of the graphics card's work, which moves with the load. It could then hold the game too long and slow it down, or let the input lag grow. It now compares with the pace of the game. Of 1,500 simulated games with a limiter, 0.3 instead of 3.8 % lose more than 1 % of their speed, and with a jumping load 0.1 instead of 5.8 %, with 26 instead of 35 ms of delay.
- **Even output with an FPS target:** the renderer now counts the time between frames from when the game hands them over, not from when it had room for them. A steady game could look uneven, and then got three outputs for one frame and one for the next instead of two each.
- **Mesa's present mode setting is followed:** if `MESA_VK_WSI_PRESENT_MODE` forces a present mode, the renderer paces its frames for that mode. Before, it could treat forced VSync as if there were none. The live view and the pacing log show both modes.
- **Faster window changes:** the built-in frame generation is now set up with the first frame, not when the game creates its swapchain. Games that replace it several times during a resize no longer set it up each time.
- **For development:** `pacing-sim` replays a pacing log against a simulated display with a fixed or a variable refresh rate ([how](engine/rust/dispatch/examples/pacing-sim/README.md)).

## 2.5.0

- **Optical flow.** The HUD follows the selected original frame at cuts and reveals. Partial tiles at the edge of an image are handled safely, HDR motion tracking uses consistent colours and tied matches keep their preference for the centre.
- **Swapchain replacement.** Old waits are retired even when part of the old swapchain stays alive. Reflex markers are consumed once per present with logging on or off. If the desktop loses its timing support, the renderer still honours the game's earliest presentation time.
- **Settings, upgrades and diagnostics.** The settings window checks numeric edits and handles changes to game profiles while open. A 64-bit-only upgrade keeps the installed 32-bit layer and its manifests. Live latency readings follow the busiest window.
- **VSync no longer keeps a game slow after a slow stretch:** with VSync, a fixed refresh rate and a desktop with commit timing, the renderer missed when the graphics card finished a frame while it waited for a free image. After loading or another slow stretch it kept showing frames at the old, slow pace, and the game could not get faster again. In a test at 240 Hz and 2× the game stayed at 89 FPS with 46 ms of delay. Now it reaches 110 FPS with 19 ms at once.
- **Less delay with VSync and commit timing:** each frame now gets one screen refresh for its way to the screen instead of a whole step between two frames. Games that wait until their own frame is shown no longer slow themselves down as much, in the test from 30 to 48 FPS. A slower game that waits three frames back had 6 ms less delay there at the same FPS.
- **Generated frames closer to the middle with VSync and commit timing:** when a frame stays on screen one refresh longer than usual, its generated frames are now spread over all of that time. They used to come as if the frame had its usual length. In the test at 77 FPS and 240 Hz they are 1.8 instead of 2.35 ms off the middle, with the same FPS and delay.
- **AMD Anti-Lag 2 together with frame generation:** the driver counts every image that is shown as a frame, so with generated frames its Anti-Lag hardly works. The renderer now answers that call of the game itself and lets it go on when its next frame should start. Native games use `VK_AMD_anti_lag` for it, and D3D12 games Anti-Lag 2 through vkd3d-proton. In a test program with two threads on a Radeon 780M at 1440p with a full GPU, a frame goes to the screen 37 ms after it starts. It is 95 ms without Anti-Lag and 85 ms with the driver's, and the program runs at 52 instead of 48 FPS. A program that does everything on one thread gains nothing, because the renderer already held it well. Not yet tried in a game.
- **Even frames on AMD:** without VSync, many frames on a Radeon were sent up to 2 ms too late, generated and real ones alike. The renderer watched the next frame until just before it had to send the current one, and on AMD the graphics driver ends such a wait up to 3 ms late. The renderer now leaves room for that and looks at the graphics card itself in the last moments. In a test program on a Radeon 780M at 1440p and 64 FPS with a full GPU, generated frames are 0.02 instead of 0.53 ms off the middle (worst 5 %: 0.15 instead of 1.4 ms), the time between two real frames changes by 0.05 instead of 1.0 ms from one to the next (worst 5 %: 0.7 instead of 3.0 ms), and a frame goes to the screen 1.1 ms sooner. Other Mesa drivers, such as those for Intel, use the same kernel function and get the same treatment, but were not tested. NVIDIA was not affected.
- **Every frame is sent 0.05 ms earlier:** Linux ends each sleep of a program about that much late to save power. The thread that sends the frames no longer allows that for itself.
- **No growing input lag when a game stops waiting for the graphics card:** some games wait for their last frame themselves, for example only with some settings. Once a game had done that, the renderer never held it again with its own wait, so with a full GPU frames queued up after the change. It now takes over again after six frames.
- **Without Reflex, a change of the load no longer spoils the wait:** for games that wait for the graphics card themselves, the renderer tries how late a frame can start. There were three bugs in what it did when the load changed. It could begin with a time from the older load, and keep a time that no longer fitted: after a jump from 20 to 10 ms of work per frame, a simulated game ran at 63 instead of 88 FPS for several seconds. And after a longer time in which the game itself was the limit, for example in a menu, it did not try again for up to three minutes. In such a game the input lag was then twice as high, 60 instead of 31 ms.
- **Without Reflex, uneven games are held too:** the renderer tries how late a frame can start in games that wait for the graphics card themselves. It went in small steps and gave up when the work after that wait took a different time in each frame, or when a single frame was slow, and then did not hold the game at all. It now lets a few frames start clearly later from time to time, measures how much later they arrive, and knows from that how much room there is. In a test program on an RTX 4060 Laptop GPU whose work varies by 0.6 ms, a frame goes to the screen 36 instead of 52 ms after it starts, at the same FPS. If the load of such a game jumps every few seconds, the search has to begin again and again. In a simulation this costs 0.5 % of the FPS on average, 0.3 % without the search.
- **NVIDIA's presentation layer works with `fgvk`:** `fgvk` used to hide this layer of the driver. If you switch it on, framegen-vulkan now changes nothing and only writes its usual log ([how](engine/docs/LAYER-CHAINING.md)). `FGVK_REFLEX=0` keeps Reflex off for a comparison without it.
- **Less input lag without Reflex when the GPU is much slower than the FPS limit:** games that wait for an older frame themselves, such as Cyberpunk 2077, were released too early below about two thirds of the limit, and frames queued up. The limit is the FPS cap, or the refresh rate divided by the multiplier. In a test program on an RTX 4060 Laptop GPU with a limit of 120, a frame goes to the screen 27 instead of 32 ms after it starts at 65 FPS, and 32 instead of 43 ms at 54 FPS. This costs about 1 % FPS. With Reflex nothing changes.
- **Less input lag without Reflex in games that wait for the graphics card themselves:** a game that waits for the card and then still has some work to do before it hands its frame over always leaves the card idle for that long. The renderer took this for a frame that started too late, started the next ones earlier and earlier, and in the end did not hold the game at all. It now tries how late a frame can start without arriving any later. In a test program on an RTX 4060 Laptop GPU that works on for 1 ms, a frame goes to the screen 33 instead of 52 ms after it starts at about 67 FPS. In simulations this costs such games 0.7 % of the frame rate. Other games are held as before.
- **No growing input lag when the graphics driver is full:** without Reflex, a driver with a full queue makes the game wait while it hands over its work. The renderer took that for a slow game, started it even earlier, and made the queue longer. In Cyberpunk 2077 the delay rose to over 50 ms for up to a second this way. The renderer now leaves that wait out. In one run of its benchmark at 2× on an RTX 4060 Laptop GPU, 13 instead of 156 and 183 of about 5,480 real frames now go to the screen more than 48 ms after they start, and the worst second has 44 instead of 51 and 52 ms, at the same FPS. The typical frame stays at 36 ms.
- **The release time is learned anew for each game:** without Reflex, the renderer now sees when the game's work reaches the graphics card and whether the card had to wait for it, also when the work comes in pieces. From that it learns how early a frame has to start so that the card rarely runs dry, and it corrects that time while the game is still waiting. In a test program on an RTX 4060 Laptop GPU, a frame of a game that hands over its work in pieces goes to the screen 25 instead of 29 ms after it starts, and with several frames in the queue 42 instead of 46 ms. When the load rises and falls all the time, the worst 5 % have 38 instead of 44 ms, at 75 instead of 72 FPS. This costs one very small submission more for each one of the game, about 0.8 µs.
- **No missing generated frames after a jump in load:** without VSync, a frame that waited in a long queue lost its generated frame, although that was finished right behind it. After a sudden jump in load this could take away up to 30 generated frames in a row. The time limit for a generated frame now starts when its real frame is drawn, and in a long queue it is shown in the middle again.
- **No skipped frames when a game suddenly gets faster:** without VSync, a frame that was already finished was dropped together with its generated frame if the next one was finished too. Now every finished frame is shown. In a test program on an RTX 4060 Laptop GPU whose load jumps every 40 frames, four frames were skipped in 330 before and none now. The delay after such a jump is about 10 ms higher for around six frames.
- **Smoother frames at a fixed multiplier:** the time between two real frames now follows the last four frames that the GPU finished, instead of blocks of eight. A real frame that is finished a little early waits for almost all of the rest of its time, and one that waits in a queue does not. The next frames are counted from the time at which the last one was due, not from the slightly later one at which it was sent, so that this does not add up. A generated frame is sent slightly later or earlier if real frames take longer or shorter to send, so that it is in the middle on the screen too. Replayed on 53 recorded game sessions at 2×, the time between real frames changes by 0.62 instead of 0.84 ms from one to the next, and generated frames are 0.13 instead of 0.22 ms off the middle. After a sudden jump in load the new pace is known after four frames, not after one or two such blocks. A frame reaches the screen about 0.3 ms later on average. An FPS target is not affected.
- **Uninstalling and keeping your files.** If you choose to remove settings, the uninstaller removes its own files by name. Your own themes and files of other programs in that folder stay. If the configuration directory is a symbolic link, the uninstaller leaves the link and its target untouched and reports that it skipped settings removal. The installer also clears its temporary files by name now.
- **The old C++ renderer is gone from the source code:** packages have not contained it since 2.0.0. The renderer and its frame generation are unchanged.

## 2.4.0

- **Less input lag in native Vulkan games without Reflex:** the renderer now waits before the game reads its input, not after. This works on Wayland and X11, and for games that do not wait for anything themselves. In a test program on an RTX 4060 Laptop GPU a frame goes to the screen 35 instead of 52 ms after it starts at about 50 FPS with a full GPU, 19 instead of 26 ms at about 95, and 11 instead of 15 ms at a limit of 120 with an idle GPU. Stutters caused by the CPU show more than before, as they do with Reflex. It needs an FPS cap or a known refresh rate. `FGVK_HOLD=acquire` brings the old behaviour back. D3D games and games that Reflex holds are not affected.
- **Games that switch NVIDIA Reflex on but do not use it:** the renderer left the timing to Reflex as soon as a game switched it on, even if the game never waited for it. Path of Exile 2 does that while its window has no focus. With a full GPU nothing then held the game, and frames queued up. The renderer now takes over until the game uses Reflex again. In a test program on an RTX 4060 Laptop GPU a frame goes to the screen 18 instead of 30 ms after it starts at about 103 FPS, and 35 instead of 82 ms at about 50.
- **Faster clears on NVIDIA:** the images that a game draws into now get the kind of memory that the driver asks for. Clearing them takes about 30 % less time, and a test program that clears them thousands of times per frame runs at 133 instead of 100 FPS. Games clear them once at most and draw into them as fast as before, except in scRGB HDR, where a last pass with an interface over it takes 0.15 instead of 0.22 ms at 2560×1440 on an RTX 4060 Laptop GPU.
- **No crash when a game closes:** a program that quit without destroying its Vulkan swapchain could crash while it ended, because the renderer's output thread was still using the graphics driver. The thread now finishes first, for at most 2 seconds. In test programs that quit with a full GPU, 10 of 40 runs crashed before and none of 88 now, with OpenGL through Zink on Wayland and X11, native Vulkan, VSync and Reflex. A program that still draws on another thread while it quits crashes as it does without the renderer.
- **Older Vulkan games:** a native game that asks for Vulkan 1.0 or 1.1 got no generated frames at all. Only 1.2 and later worked. Now every version does, on a GPU and driver with Vulkan 1.3.
- **FPS cap in native Vulkan games with NVIDIA Reflex:** games such as Path of Exile 2 were held twice, by Reflex and by the renderer. The renderer's wait came after the game had read its input. In a test program that works like such a game, a frame now goes to the screen 23 instead of 64 ms after it starts at a cap of 30, and 13 instead of 27 ms at 65. D3D12 games such as Cyberpunk 2077 were not affected.
- **Missing generated frames at a full GPU:** a native Vulkan game that handed over a frame early while the GPU was full lost the generated frame, and could then stay in a rhythm where every second real frame had none. In a test program 12 to 75 % of the real frames had no generated one, depending on the load, and now all have. In Path of Exile 2 it was about a quarter in one session. In such moments a frame reaches the screen up to 9 ms later than before, because the generated one is shown first. Games with room on the GPU, D3D12 games and VSync are unchanged.
- **Reflex after a change of the window:** the renderer forgot the Reflex setting when a game recreated its swapchain, for example right after starting. In Path of Exile 2 that cost about 4 ms without a cap.

## 2.3.0

- **Clearer moving text, thin objects and interface:** the optical flow now checks each fitted motion in finer pictures and takes over a better one from its neighbours. In 441 of 473 recorded test frames the generated picture looks closer to the real one, measured as LPIPS, in one nearly still picture clearly worse. At 1440p and 2× it costs 0.07 to 0.13 ms for each real frame on an RTX 4060 Laptop GPU, and 0.3 to 0.7 ms on a Radeon 780M. Large tears in fast turns remain. Besides the test programs it has run in one short session of Genshin Impact so far, at 2× and 4×.
- **Crosshairs:** a lone, thin crosshair could vanish from generated frames in fast turns, most of all when the game draws it as the inverse of the scene. The optical flow now remembers strokes that stay in place while the scene moves. In a Minecraft recording 49 of 55 generated frames keep the crosshair (19 before). Ordinary scenes cost the same, very fast turns up to 0.1 ms more on an RTX 4060 Laptop GPU.
- **Steadier frames in BGRA and HDR10 games:** the Rust renderer sent only two image formats over its faster output, RGBA8 and 16-bit float. All others, among them OpenGL games through Zink such as Minecraft, and HDR10, used an older path that generates on a separate compute queue. With a busy GPU those frames were ready up to 2 ms late. All formats now use the faster output.
- **32-bit games on NVIDIA:** they now use the faster output too, and DMA-BUF where it is needed. Both were limited to 64-bit games.
- **Better fallback:** if the faster output is not possible, the renderer now tries DMA-BUF, on Wayland and X11, and then the graphics queue alone. Before, the last fallback generated on a separate compute queue. With a busy GPU its frames were 1 to 2 ms late, and with a full one 7 to 10 ms. On the graphics queue it is 0.1 to 1.2 ms.
- **DMA-BUF with VSync:** DMA-BUF output now also works with in-game VSync on, on Wayland and X11. Before, those games went back to the driver. It uses commit timing where the desktop has it, and it does not need the `fifo-v1` protocol.
- **Laptops with two GPUs:** if the desktop draws on another GPU than the game, DMA-BUF output lost about half of the frames. Those games now go back to the driver, which loses none.
- **DMA-BUF output on Wayland:** a game could rarely freeze while starting with it.
- **Target output rate with VSync:** after a long stall of the GPU, a frame could be planned ahead of the one before it. A formal proof found this, it was never seen in a game.

## 2.2.0

- **Cheaper optical flow outside 1440p:** 2.1.0 stretched every other resolution to 2560×1440 and back. The optical flow now draws at the game's own size. At 2× a real frame needs about 0.7 ms of GPU time at 1080p SDR on an RTX 4060 Laptop GPU (1.2 in 2.1.0) and 1.9 ms at 4K SDR (2.1). On a Radeon 780M it is 2.2 ms at 1080p (4.1) and 5.2 ms at 4K (5.9). The pictures are about as good as before. In very fast camera turns at 1080p, the strip that the turn uncovers at the edge of the screen can wobble a little more.
- **HDR:** the optical flow now also works on the full-size HDR picture. At 1440p that costs about the same as before. At 4K it costs more than in 2.1.0: 3.2 instead of 2.5 ms on the RTX 4060 Laptop GPU and 10.8 instead of 7.8 ms on the Radeon 780M.
- **Nothing changes at 1440p SDR:** the generated frames are the same, bit for bit.

## 2.1.0

- **Cheaper optical flow:** ordinary scenes at 2560×1440 SDR need about 0.25 ms less GPU time for each real frame than in 2.0.0, at 2× on an RTX 4060 Laptop GPU: 1.26 to 1.00 ms in the Cyberpunk 2077 benchmark, 1.68 to 1.50 ms in a fast camera turn. The pictures are the same except for at most 7 pixels of a frame by one brightness level.
- **One optical flow for everything:** the better model of 2.0.0 ran only at 2560×1440 without HDR. It now runs at every resolution and in HDR10, scRGB and 10-bit SDR, and the older, simpler models are gone. In recorded camera turns the generated frames are closer to the real ones than before. In very fast flicks at 1080p they can be less exact. On an RTX 4060 Laptop GPU a real frame needs about 1.6 ms for 1440p HDR10 (2.1 before), 2.1 ms for 4K SDR (4.0 before), 2.6 ms for 4K HDR10 (4.3 before) and 1.2 ms for 1080p SDR (1.0 before) of GPU time at 2×. GPUs without subgroups of 32, such as AMD cards before the RX 5000 series, can only use Lossless Scaling.
- **Optical flow beyond NVIDIA:** the same model now runs on AMD too, as accurately as on the RTX 4060 in tests on a Radeon 780M. It needs Vulkan 1.3. At 1080p on that chip it takes longer than the old model, 4.2 instead of 2.1 ms.
- **D3D11 games without generated frames:** newer DXVK versions create a swapchain with a mutable format, which 2.0.0 refused. Those games, Genshin Impact among them, ran without frame generation.
- **Path of Exile 2 without generated frames:** in Vulkan mode the game also reads the images it shows, and 2.0.0 refused such games. They now get generated frames.
- **Dark tones in games with an sRGB swapchain**, Path of Exile 2 among them: generated frames now keep every colour value. In 2.0.0 they were rounded, by up to 7 of 255 steps in dark areas.
- **HDR and more games on AMD:** with a single graphics queue, only two image formats got generated frames. Now all supported ones do, HDR10 and scRGB included.
- **Switch the model in a running game:** a change between optical flow and Lossless Scaling, or of the `Lossless.dll` path, no longer needs a restart. FP16 still does.
- **DMA-BUF output:** it now also works on AMD and for X11 windows. X11 needs Xwayland 24.1 or later and uses it only when it is chosen in **Compatibility**. In-game VSync has to be off.
- **Higher multiplier while playing:** with graphics queue output, raising the multiplier in a running game sometimes did nothing until a restart or a resolution change. It now applies right away.
- **Tested hardware:** games on one NVIDIA RTX 4060 Laptop GPU, test programs on a Radeon 780M. Intel gets no generated frames, HDR on a real display is untested, and AMD Anti-Lag support is not in the Rust renderer yet.

## 2.0.0

- **New renderer in Rust:** it replaces the C++ renderer for 64-bit games, 32-bit games and Flatpak apps. The launch option, profiles and install location stay the same. The C++ code remains in the source tree but is no longer shipped.
- **Target FPS:** set the frame rate you want, and the renderer generates only as many frames as it needs to hold it. Even pacing comes first, then as many real frames as possible. With NVIDIA Reflex on in the game, each real frame starts when it is due on screen.
- **New optical flow at 1440p:** on supported NVIDIA cards, 2560×1440 SDR games use a new model with neural HUD separation, from 2× to 5×. `FGVK_SLEET_FAST=0` selects its slower full quality.
- **Lossless Scaling:** select its `lsfg-vk` branch in Steam (**Properties** > **Betas**). It has the Vulkan models, the default branch only DirectX ones. The settings window refuses a DLL that is missing or lacks them, and `fgvk` shows an error window instead of starting a game with one.
- **VSync:** no generated frame is skipped. A D3D12 game no longer loses speed because it waits for the real frame that frame generation holds back. On a compositor with commit timing and a fixed refresh rate, each frame of a D3D12 game is also assigned to its own screen refresh, and the display times that the game asks for are followed, such as VSync at a fraction of the refresh rate.
- **Output route:** the **Compatibility** section, formerly Experimental, can force DMA-BUF or graphics queue output.
- **Reproducible builds:** two machines build every native package, and a release needs both files to be identical. [Build it yourself](https://github.com/Vyrolian/framegen-vulkan/blob/v2.0.0/README.md#reproducible-builds) and compare the checksum.
- **Removed:** Batch hold and Pacing correction. Old profiles still load and ignore them.
- **Licence:** the Rust renderer is GPL version 3 only. The rest stays version 3 or later.
- **Tested hardware:** one NVIDIA RTX 4060 Laptop GPU. AMD and HDR on a real display are untested, AMD Anti-Lag support is not in the Rust renderer yet, and Intel gets no generated frames.
- **Known limit:** The settings window's **Capture analyzer** cannot read the new renderer's pacing logs yet.

## 1.6.0

- **Per-game settings:** choose the frame generation backend, Lossless Scaling DLL and precision for each profile. Existing global values still apply when a profile has no override. FP32 is the factory default. New profiles carry over the selected profile's FP16 setting and use factory settings for everything else.
- **Pacing:** Batch hold and Pacing correction are in the profile's Experimental section and default to Off. With Batch hold off, early generated frames are spread between real frames. When an output batch joins one already in progress, it preserves the scheduled slots.
- **Live readings:** the settings window can show FPS, skipped frames, presentation modes and latency without a pacing capture. On native Wayland, latency starts at the game's simulation marker when available and falls back to its Vulkan present call.

## 1.5.2

- **Batch hold on by default:** each output batch starts about 2 ms after its frames are ready, phase-locked to the batch cadence, so generated frames stay evenly spaced (at 4×, 99% of frames on screen for exactly one refresh). New installs and profiles without a saved `batch_hold` use it; a saved value is kept.
- **No lingering backlog with VSync off, without dropping on-time frames:** generated frames are dropped only when a batch is already stale when it starts, so IMMEDIATE and MAILBOX show every on-time frame.

## 1.5.1

- **Cheaper frame generation:** generated frames are written straight into per-slot output images, removing one full-frame GPU copy per generated frame (about 75 µs at 1440p), and unchanged HUD regions are no longer recomputed. Output is identical.
- **Larger settings window:** `fgvk` opens at 540×760 instead of 460×660.
- **Blue by default:** a fresh settings window uses Catppuccin Mocha with the Blue accent instead of Mauve. A saved accent is kept.

## 1.5.0

- **Built-in optical flow:** frame generation works without Lossless Scaling and is the default. On an RTX 4060 Laptop GPU at 1440p and 2×, it costs less GPU time than Lossless Scaling in Performance mode at 80% flow scale.
- **Steady HUDs and overlays:** the built-in optical flow detects static game overlays and never warps pixels across them.
- **Lossless Scaling is opt-in:** check **Use Lossless Scaling** in the settings window to use it. Its Flow scale, Performance mode and Lossless.dll settings appear under the checkbox and stay saved when it is turned off. Upgrading switches to the built-in optical flow; check **Use Lossless Scaling** to keep using Lossless.
- **Every frame shown with VSync:** in FIFO, every generated and real frame is shown in order instead of being skipped when the screen is busy.
- **No lingering backlog with VSync off:** after a hitch, a queued batch drops its unsent generated frames instead of staying behind for seconds.
- **Clean first frames:** a game that starts with frame generation on no longer shows generated frames built from empty history.
- **Low latency is always on:** just-in-time release at a cap is permanent and the **Low latency** checkbox is removed; existing `low_latency` keys are ignored.
- **Wayland swapchain recovery:** replacing a Wayland swapchain and recovering from rejected presents no longer waits on retired fences.

## 1.4.0

- **Lossless.dll is chosen, not searched:** games use only the configured `dll` path; without one, frame generation stays off and the log says that no path is set.
- **Browse and Auto-locate:** the settings window can pick the DLL with the desktop file picker or search the Steam libraries once, including libraries listed in `libraryfolders.vdf`.
- **System clipboard:** copy and paste in the settings window use the desktop clipboard.
- **Always one default profile:** a new configuration starts with **Main profile** as the default; **Set as default** moves it, and the default profile cannot be deleted.

## 1.3.0 (2026-11-22)

- **Even generated frames under partial VSync:** frame generation follows the game's own present timing (`VK_EXT_present_timing`), so VSync at a fraction of the refresh rate (for example VSync 60 on 240 Hz) splits each frame's time across the generated frames.
- **Present timing feedback with frame generation:** vkd3d-proton's timing feedback keeps working with frame generation on.
- **Pacing captures:** captures record each frame's timing target and the driver's reported presentation times.

## 1.2.1 (2026-11-22)

- **No hang when closing a game:** games that close their window while the compositor holds frames (for example Minecraft on Zink) no longer hang at exit.

## 1.2.0 (2026-11-22)

- **One download:** each release is a single zip with a `native` and a `flatpak` folder, each with its own installer.
- **Higher base frame rate:** frame generation runs on the game's own GPU queue and presents inside the game's present call; the worker-thread path is a rare fallback.
- **X11 FIFO black screen fixed:** a refused swapchain request is retried with simpler requests.
- **Reflex and AMD Anti-Lag:** Reflex sleep-mode resets are honored and the real frame's present lead is on by default; Anti-Lag is limited to the frame-generation cap.
- **Lower latency by default:** batch hold is off by default.
- **Pacing correction and captures:** pacing correction is its own setting and applies live; `fgvk` saves pacing captures and prints their timings as tables.

## 1.1.0 (2026-11-19)

- **One `fgvk` command:** `fgvk` opens Settings, launches games and runs the diagnostic commands through `fgvk cli`. Upgrading removes the old `fgvk-cli` and `fgvk-installer` commands.

## 1.0.0 (2026-11-18)

- **First framegen-vulkan release:** Fixed frame generation only; spatial scaling, Adaptive frame generation, GPU Headroom and the AC/battery profile tables are removed, and their old `conf.toml` keys are accepted and ignored.
- **Pacing:** generated frames are paced at every multiplier from 2× to 5× and moved onto their ideal points by the on-screen correction; batches start just in time after their frames are ready, and `low_latency` holds the game until the GPU is about to finish when the GPU is the limit.
- **Reflex:** with the game's Reflex on, framegen-vulkan leaves its own latency holds off so Reflex holds the game.
- **Displays and colour:** native Wayland, Xwayland, X11 and experimental Gamescope sessions; HDR10/PQ and scRGB, including Wine's HDR on native Wayland, get frame generation in linear light; Zink is supported.
- **Settings window:** an Appearance section with built-in and custom themes.
- **Builds:** release archives are built natively on Ubuntu 22.04 and are reproducible from one commit.
