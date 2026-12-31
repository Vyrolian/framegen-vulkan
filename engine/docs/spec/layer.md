# Loading and device setup

This chapter defines how the library enters a process and what it changes when the game creates its instance and device. The rule for all of it: if something that the layer needs is missing, change nothing and forward every command. The code is `layer.rs`, `loader.rs`, `extensions.rs`, `physical.rs`, `queues.rs`, `features.rs` and `device.rs`.

## The library

`libfgvk-render.so` is an implicit Vulkan layer. It negotiates interface version 2 with the loader and returns its own `vkGetInstanceProcAddr` and `vkGetDeviceProcAddr`. Commands that the layer does not know go straight to the next layer, so they cost nothing.

The layer keeps one table of instances and one of devices, found by the loader's dispatch pointer. No lock is held while a lower command runs. A queue submission or semaphore wait obtained through the instance can also reach a device without swapchain support. In that case the layer forwards it using that device’s resolver, including the KHR aliases.

## Instance

When [only watching](diagnostics.md#only-watching), the layer keeps the game's requested API version, instance extensions and queue family counts. It observes surfaces and presents without reserving any queues.

The layer works for an instance that asks for `VK_KHR_surface`, in a process [with a profile](configuration.md#choosing-the-profile), whatever Vulkan version it asks for. If that is below 1.3, or the instance names no version, which means 1.0, the layer asks for 1.3 in its place, because the built-in model needs that of the device. For others, creation is forwarded unchanged.

It adds these extensions to the request, unless the game named them:

- `VK_KHR_get_physical_device_properties2`, `VK_KHR_external_memory_capabilities` and `VK_KHR_external_semaphore_capabilities`,
- `VK_KHR_get_surface_capabilities2` with the KHR and EXT versions of surface maintenance 1, as far as the loader lists them.

Surface creation for Wayland, XCB and Xlib is watched, to know the window system and the [refresh rate](output.md#what-the-display-reports) of each surface.

**Present timing.** `vkGetPhysicalDeviceSurfaceCapabilities2KHR` hides present timing if the surface cannot present at an absolute time. Without commit timing in the compositor the driver offers reports only, and DXVK and VKD3D-Proton would build on them. Where commit timing exists, everything is passed through. The same holds while the layer [only watches](diagnostics.md#only-watching).

## Device

The instance freezes the [shared and per-GPU settings](configuration.md#global-settings) at startup. Physical queue queries and device creation resolve the same settings by exact device name. Each device retains its own output choice through swapchain recreation, including when a process uses several GPUs.

A GPU mismatch leaves the device native. The layer observes successful swapchain creation and destruction to show a [profile warning](diagnostics.md#gpu-mismatch) while the device has a window. The game’s choice of GPU stays unchanged.

The device stays native if one of these is missing:

- the game enables `VK_KHR_swapchain`,
- the profile's `gpu` is unset or equals the device's name,
- the layer is not there to [only watch](diagnostics.md#only-watching),
- Vulkan 1.2, timeline semaphores, extended storage image formats, and 16-bit floats if FP16 is on (without them the renderer says so and uses FP32),
- swapchain maintenance 1, in its KHR or EXT version, with its feature,
- the external memory, external memory FD, external semaphore, external semaphore FD and timeline semaphore extensions,
- at least one [private queue](#queues),
- a feature chain of the game that can be extended, as below.

The layer adds the extensions above and enables the features in a private copy of the game's creation chain. A feature that the game's chain already names is switched on in the copy, and one that it does not name gets a node of its own. The game's structures are never written. The chain cannot be extended if a node before the one to be changed has an unknown size, because it cannot be copied, or if the game names a needed feature twice. The game then gets the device that it asked for, without frame generation, and the log says so.

With FP16 and a device that [supports Sleet](generation.md#which-model-runs), cooperative matrices and the Vulkan memory model with device scope are enabled too. This also happens if the game starts with Lossless Scaling, so that it can change to optical flow later.

For fixed 2× to 5× with frame interval history enabled at startup, the layer can measure the time between first generated images or between real source copies across submissions. Target FPS can measure [generation readiness and completion](generation.md) even with fixed history disabled. Both require 64 valid timestamp bits on the generation family and a finite positive timestamp period. Reuse an enabled calibrated timestamps extension or request `VK_KHR_calibrated_timestamps` if advertised, otherwise its EXT version if available. Target FPS also requires the device and `CLOCK_MONOTONIC` time domains. This clock is optional and does not enable application present timing.

### Queues

The layer never uses a queue that the game asked for, apart from the submissions inside the game's own present call.

One description per card (`Reservation` in `queues.rs`) says what the game sees of every family and how to select the copy queue. Queue family queries and device creation use the same rules, built from the driver's complete list even if a query asks for fewer families. A card that the profile's `gpu` leaves out keeps the queues that the driver reports.

| Queue | Where it comes from |
| --- | --- |
| Work | The game's first graphics family that has a request without flags. Presents from another family end frame generation for the device |
| Private graphics | The next free index in that family |
| Worker | The first compute family without graphics that has a free index. This needs NVIDIA, AMD or Intel, and a compute or DMA-BUF output that the user has not turned off. Otherwise the graphics index after the private one, if it is free too |
| Separate copy | Optional for compute presentation on proprietary NVIDIA or supported Mesa drivers. The next unrequested index in the card's copy family, which has transfer without graphics or compute. None if a request for that family has flags |

- On NVIDIA the worker gets index 1 of an unused family with two or more queues, else index 0. On AMD and Intel it gets index 0. In a family that the game uses it gets the next index. A family is skipped if a request for it has flags.
- An added queue copies the priority of the game's last queue in that family, and 1.0 in a new family.
- If neither a private graphics queue nor a worker exists, the device stays native.

**AMD and Intel.** A game that asks for every compute queue would leave none for the worker. If the device has exactly one graphics queue, the layer reports one queue less in the first compute family that has more than one. Device creation works with the real counts. When both compute and DMA-BUF output are explicitly disabled, the layer leaves compute counts alone and does not request a private compute worker. A graphics preference still allows a compute fallback.

**Mesa transfer copies.** Auto and Transfer prefer a dedicated queue on matched RADV, Intel ANV and NVK devices with compute presentation. Compute and Graphics skip the reservation. This path requires a separate compute family. RADV up to RDNA3 also needs both image compression control features, because its copy engine leaves the display metadata of a compressed image stale there. RDNA4 copies into compressed images itself. The layer recognizes it by RADV 26 or newer offering neither control extension. With only one of them, or neither on an older driver, copies stay on compute. The [native launcher](configuration.md#choosing-the-profile) can expose RADV's experimental queue before the driver starts. It then sets `FGVK_RADV_TRANSFER=1`, and the layer reports no work flags for any dedicated transfer family of a RADV device, whether it uses the queue or not and also on a card without a matching profile. The game sees the same work queues as without the launcher. The rest of this paragraph applies to queues that the driver or the user exposed. The layer picks a dedicated transfer family from the complete lower list and prefers a family with multiple queues. In that case it reports one fewer queue. With a single queue it keeps the family number and count and reports no work flags so transfer and sparse queue searches both skip it. This requires a graphics family covering any sparse and protected capabilities it masks. Video, optical flow and unknown capabilities are never masked. Both queue property queries, including short prefixes and the KHR alias, use the same choice.

The game can still request a family by index. The layer adds a private queue only at a free index in the chosen family, skipping flagged requests, and checks for aliased handles. If the game takes the queue, copies stay on compute. Where RADV needs the controls, copies also stay on compute if the game requests the one for swapchains, by extension or feature structure, or leaves the feature for images off in its own structure. A game that only enables the control for its own images, as vkd3d-proton always does, keeps the copy queue. The layer then uses the game's structure and adds the one for swapchains. Otherwise the layer enables `VK_EXT_image_compression_control` and `VK_EXT_image_compression_control_swapchain` in the private device request for [display images](swapchain.md#copies). The game and layer can still share physical hardware.

**NVIDIA graphics output.** A matched Kepler or Maxwell GPU, including the GeForce GTX 900 series, uses the graphics family for generation, copies and presentation on every surface. The layer identifies these chips by NVIDIA PCI device ID before applying output overrides. It advertises one fewer queue in the first graphics family when there are at least two. If the game still takes every graphics queue, it keeps native presentation. The layer never reserves a separate compute or copy family on these GPUs.

**NVIDIA compute output.** On the proprietary driver with Vulkan 1.2 or newer Auto and explicit Encode pick the first family with both transfer and video encode support. If unavailable, or if Encode is requested on another driver, copies stay on compute. For a single queue the layer keeps video encode visible and masks transfer and sparse binding so ordinary queue searches skip it. If it supports sparse binding and no earlier family provides that capability, the layer leaves the flags unchanged. For multiple queues the layer advertises one fewer queue and keeps the flags. All queries preserve family indices and video properties.

With `copy_queue = "transfer"` or the legacy `nvidia_transfer_queue = true`, the first dedicated transfer family with more than one queue advertises one fewer so that games requesting all visible queues leave one free. Single queues stay visible. A dedicated transfer family excludes video encode, video decode and optical flow. The [startup override](../CONFIGURATION-REFERENCE.md#wayland-output-selection) takes precedence. Selection applies to the matched GPU when compute output is enabled and the layer is generating or ready to generate.

The actual device request uses the driver's full counts and skips full families and those with flagged requests. It takes the first available encode family, or for dedicated transfers prefers the first available family with multiple queues. Without a separate compute worker it takes neither. If there is no free copy queue or it aliases another queue, copies stay on compute.

For [copy timestamps](diagnostics.md#live-readings) on the dedicated transfer queue the layer requests `hostQueryReset` when the device supports it. If the feature cannot be enabled in the private creation chain, copies still run and those timings stay unavailable.

### DMA-BUF extensions

`VK_EXT_external_memory_dma_buf`, `VK_EXT_image_drm_format_modifier`, `VK_EXT_queue_family_foreign`, `VK_KHR_external_memory_fd`, `VK_KHR_external_semaphore_fd`, `VK_KHR_external_fence_fd` and `VK_EXT_physical_device_drm`. They are added on NVIDIA, AMD and Intel outside Gamescope with a worker in a compute family, if the device has all of them and the user has not turned direct output off.

## Intercepted commands

| Commands | Chapter |
| --- | --- |
| Swapchain creation, destruction, images, acquire, release, present | [Swapchains](swapchain.md) |
| Barriers, events, render passes, framebuffers, image views, command buffer begin and end, host image transitions | [Layouts](swapchain.md#layouts) |
| `vkQueueSubmit2`, `vkWaitSemaphores`, present waits | [Tokens](waits.md#tokens) |
| `vkQueueSubmit`, and `vkQueueSubmit2` again | [Time blocked by the driver, and one more batch](waits.md#gpu-predictor) |
| `vkSetLatencySleepModeNV`, `vkLatencySleepNV`, `vkSetLatencyMarkerNV` | [Reflex](waits.md#reflex-limiter) |
| `vkAntiLagUpdateAMD` | [Games that tell when they read their input](waits.md#games-that-tell-when-they-read-their-input) |
| Other commands that name a swapchain | [Commands that share the swapchain](waits.md#commands-that-share-the-swapchain) |
| Device and queue idle | [Waiting for idle](lifetime.md#waiting-for-idle) |
| Queue family queries, surface creation and capabilities | This chapter |
