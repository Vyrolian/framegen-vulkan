# Swapchains

This chapter defines what the layer does between the game and the driver's swapchain: which swapchains it manages, the images that the game draws into, the three routes to the display, and how the application's commands are translated.

The code is `layer/swapchain.rs`, `layer/swapchain/creation.rs`, `direct/{factory, route, support, storage}.rs`, `images.rs`, `transport.rs`, `wsi.rs`, `private.rs`, `copy.rs`, `layout.rs` and `layer/barrier`.

## Two swapchains

The game never touches the driver's images. Its swapchain handle is the driver's, but `vkGetSwapchainImagesKHR` returns images that the layer allocated. The game acquires, draws into and presents those. The output worker acquires the driver's images on its own schedule and copies finished outputs into them.

The source ring and its images use the same image count, even if the profile changes during creation. If only the added transfer usage prevents the format from working, the swapchain stays native.

This separation is what lets one game frame become several presents without holding the game's thread, and lets the game continue with its next frame while the last one is still waiting for its slot.

## Which swapchains are managed

A swapchain that does not meet all of these stays *native*: the layer creates it unchanged and forwards every command.

| Property | Accepted |
| --- | --- |
| Colour | See [colour](#colour) |
| Images | 2 to 8 requested, one layer, exclusive sharing |
| Alpha | Explicit pre-multiplied and post-multiplied alpha stay native because generated images carry opaque alpha |
| Usage | At least one of colour attachment, transfer destination and storage. Transfer source, sampled and input attachment are allowed too. Attachment feedback loops are accepted only with colour attachment and either sampled or input attachment usage. Other usages stay native. |
| Flags | Present ID 2 (0x40), present wait 2 (0x80), present timing (0x200), mutable format (0x4) with a list of view formats that is not empty |
| Creation chain | The latency node of `VK_NV_low_latency2`, one list of view formats (`VkImageFormatListCreateInfo`) and one list of present modes that contains the swapchain's mode |
| Transfer usage | The surface and the format support the usages that the layer adds. If transfer destination has to be added, the mode is FIFO, FIFO_RELAXED, IMMEDIATE or MAILBOX |
| Presenting queue | The game has not presented from another queue family on this device before |

### Colour

| Format | Colour space | Handled as |
| --- | --- | --- |
| RGBA8 or BGRA8, UNORM or sRGB | sRGB, or pass-through | SDR with 8 bits |
| 10 bit RGB, 16 bit float | sRGB | SDR with high precision |
| 10 bit RGB | HDR10 ST 2084 | HDR10 with PQ |
| 16 bit float | Extended sRGB linear | scRGB, linear |
| 10 bit RGB, 16 bit float | Pass-through under Wine on Wayland | As HDR10, as scRGB |

Wine presents HDR as pass-through on native Wayland. The layer remembers for each surface whether it is a Wayland surface, because the same process can also create X11 surfaces.

## Creating the lower swapchain

Both host and device allocation failures can trigger a smaller request. Retry an oversized manual total at the automatic count before dropping packed storage, the separate queue's compression request or extra reservations. A driver refusal of packed storage leaves private packed output available to Lossless Scaling.

1. Drain the old swapchain, if the game passed one. See [replacing a swapchain](lifetime.md#replacing-a-swapchain).
2. Check the table above.
3. Choose a [route](#output-routes).
4. Change a copy of the request: add transfer destination usage, share images across the graphics, presentation and optional copy families on the compute route, and add the present timing flag if [display times](output.md#when-it-is-used) are possible.
5. Call the driver. For direct A2B10G10R10 HDR10 on either model, first try adding storage usage if all permitted modes, the exact format and the image support it. If that optional usage is refused, Sleet retries with a conversion blit. Lossless Scaling falls back to private generation and drops the request for extra generated images. Both keep any separate real-frame reservations that the surface supports. If the driver refuses the additional images for [direct generation](output.md#acquiring-a-display-image-for-direct-generation) and for [real frames on the game's queue](output.md#real-frames-on-the-games-queue), try again without them. If it refuses the timing flag, try again without it. If the DMA-BUF route fails for any reason but a lost device, try the next route. An initialization, format or feature error on an unadvertised compute route allows a different route only on an unclaimed surface with no old swapchain. The game's old swapchain is only passed to the first try, because the call retires it.
6. Allocate the game's images, copy resources and any generator exchange images, source commands and timeline. If that fails, destroy the lower swapchain and try the next route. If the failed one had additional images, the next try has none. If the memory does not even suffice for that, a game started through `fgvk` gets the driver's own swapchain without generated frames. After a lost device or surface, and for any other reason, return the error. The initial Sleet context can wait for the [first source](generation.md#starting-the-generator).

The lower swapchain request keeps the game's extent, format, mode and colour space. Apply [display image counts](../CONFIGURATION-REFERENCE.md#display-images) only when creating a swapchain for Direct generation. Use Graphics for real-frame placement, Encode or Transfer for a separate queue according to the device selection, and Compute otherwise. Copy and creation-time fallbacks ignore the manual counts. Worker copies keep the game's request. Real-only placement on Graphics retains its automatic allowance of up to three extra images within eight total. Native and DMA-BUF output are unaffected. A per-frame fallback does not change these counts.

The total includes reservations. The default request is seven display images for Compute, Transfer and Encode, and eight for Graphics. Clamp it between the greater of the game request and the largest applicable mode minimum, and the lowest maximum across 64, the surface, all declared modes and the resolved present mode. A zero surface maximum is unlimited. Keep the original request when those bounds cannot be established. If creation rejects a larger count for allocation, compression, initialization, feature or format reasons, retry without resubmitting the old swapchain. The smaller retry adds up to three bookings per use to the game request, capped at eight images. The same retry applies to setup failures in those categories after destroying the unpublished swapchain. A later change of route recomputes the counts.

Images of a swapchain with mutable format can be viewed in other formats, for example as UNORM and as sRGB. DXVK does so for D3D11 games. The game's images then have the flags `MUTABLE_FORMAT` and `EXTENDED_USAGE` and the game's list of view formats, which is what the driver gives its own swapchain images. The support queries for the added transfer usage use the same flags.

Every image that the layer allocates on the swapchain's device has memory of its own. If `VkMemoryDedicatedRequirements` says that the driver prefers or requires a dedicated allocation, the allocation names the image (`VkMemoryDedicatedAllocateInfo`). NVIDIA prefers it for images of 1280×720 and more that are drawn into, and only then clears them as fast as its own swapchain images.

The game gets as many images as it asked for. With a target rate on the even grid (`FGVK_TARGET_GRID=1`) it gets one more, up to eight, because a real frame then keeps its image longer.

### Mesa present mode overrides

On a recognised Mesa driver the layer reads `MESA_VK_WSI_PRESENT_MODE` when it builds the device's support queries. It accepts Mesa's lower-case values `fifo`, `relaxed`, `mailbox` and `immediate`. For each managed driver-backed swapchain it checks the requested override against the modes of that surface. The game can declare a smaller set for switching modes during presentation.

The worker uses the supported override for the lifetime of the swapchain. When the surface lacks the requested mode, Mesa keeps the initial application mode and still suppresses later switches, so the worker also keeps that initial mode. If the driver or setting is unknown, or the query is unavailable, incomplete or fails, the worker follows the application's mode. Direct DMA-BUF output bypasses Mesa's presentation code and always follows the application.

By default the layer passes the original mode and the game's changes through to the driver. This keeps mode validation and the application's image count requirements intact. The [live readings](diagnostics.md#live-readings) distinguish the application and output modes.

With `prefer_mailbox` enabled on RADV Wayland, managed Vulkan swapchains use MAILBOX in place of IMMEDIATE, including per-present mode changes. This avoids requesting asynchronous presentation when KWin must composite. It also disables tearing when direct scanout is possible. The option never consults presentation feedback or changes the pacing policy. FIFO, FIFO_RELAXED, DMA-BUF, X11 and recognised Mesa overrides keep their existing behaviour.

The layer validates presents against the original declaration and changes only the driver request. If the game declares IMMEDIATE without MAILBOX, the driver gets a private mode list with IMMEDIATE replaced after the surface confirms MAILBOX support, compatibility with the other declared modes and sufficient images. A static swapchain uses the ordinary surface limits. If support is uncertain the original request is passed through.

### Explicit synchronization

The renderer only [draws into a lower image](output.md#acquiring-a-display-image-for-direct-generation) if the compositor waits for that work alone. With implicit synchronization it can also wait for later, unrelated graphics submissions on the buffer.

NVIDIA's proprietary driver never synchronizes implicitly, so `compute-wsi` always may.

For `compute-wsi` on Mesa's AMD and Intel drivers from Mesa 25 onwards, the layer checks whether Mesa can use explicit synchronization. The device already requires timeline semaphores. It must also support exporting a timeline semaphore as `OPAQUE_FD`. When the lower swapchain has been created, the surface's observer checks for a live `wp_linux_drm_syncobj_manager_v1` announcement on its private registry queue. It only dispatches events already read by the application or WSI. It never binds the manager, creates a second syncobj surface or makes a round trip for this check.

On X11 the server has to announce the `SyncObj` capability instead. This follows Mesa's selection rule for the swapchain. A connection of the layer's own asks for it on a thread of its own, once per window. The creation of a swapchain waits at most 100 ms for the answer, because the server can be slow, or can serve only the thread that creates the swapchain. An answer that comes later counts for the next swapchain. With missing information, a busy or unavailable observer, or another driver, every output is copied.

Copies go [ahead of their slot](output.md#copy-and-present) with every kind of synchronization. With implicit synchronization that has a price: on a Radeon 780M, images copied ahead came up to 5 ms later than with a copy at the slot, because the compositor also waited for the game's next frame. It concerns Mesa before 25, and compositors and X servers without explicit synchronization.

## Output routes

| Route | Generation | Copies | Presents from |
| --- | --- | --- | --- |
| `compute-wsi` | Graphics queue on the game or [presentation device](#separate-presentation-device) | Private copy queue on proprietary NVIDIA or supported Mesa drivers when available, otherwise private compute queue. Real frames on the game's graphics queue if the [profile](configuration.md#fixed-at-the-start) asks for it | Private compute queue |
| `dmabuf` | The game's graphics queue | Private compute queue | Wayland commit or X11 present by the layer |
| `graphics-wsi` | The game's graphics queue | Private graphics queue | Private graphics queue |

Generation runs on a graphics queue, ordered immediately after the game frame that it needs. On a compute queue it would share the GPU with the game's next frame and finish late: on an RTX 4060 Laptop GPU by 1 to 2 ms with a GPU that is about 60% busy, and by 7 to 10 ms with a full one.

The compute route lets an output leave while the graphics queue is busy with the game's next frame. That is why it comes first. `graphics-wsi` is close to it. Its copies can wait up to about 1 ms for a busy graphics queue. It uses the same worker, timelines and image sets as the compute route, with the private graphics queue in the compute queue's place. Only one queue family takes part, so nothing is shared between families, and the copies need no buffer and no conversion before them. The measurements below used the buffered NVIDIA compute path.

| Sent to copy finished in ms, typical / worst 1% | `graphics-wsi` generated | real | `compute-wsi` generated | real |
| --- | --- | --- | --- | --- |
| GPU about 60% busy | 0.10 / 0.29 | 0.11 / 1.21 | 0.50 / 0.72 | 0.79 / 1.07 |
| About 85% busy | 0.11 / 0.26 | 0.78 / 1.34 | 0.50 / 0.75 | 0.94 / 1.23 |
| Full | 0.59 / 1.16 | 0.63 / 1.32 | 0.73 / 1.01 | 0.84 / 1.06 |

These are test programs at 2560×1440 on that GPU, whose load is made of clears. Games can differ.

[Kepler and Maxwell](layer.md#queues) use only `graphics-wsi` or native presentation. With no separate worker family, neither compute presentation nor DMA-BUF qualifies, even when requested.

The choice, in order, where *copyable* means that a separate compute queue exists and the user has not turned compute output off. The format does not matter:

1. If this surface already belongs to the DMA-BUF route and still qualifies, stay with it.
2. Copyable and the driver advertises presentation from the compute family: `compute-wsi`.
3. Copyable, not advertised, but a process on NVIDIA's proprietary driver with graphics family 0 and compute family 2, on a Wayland surface or Gamescope's WSI layer: `compute-wsi` anyway. This violates `VUID-vkQueuePresentKHR-pSwapchains-01292` and is logged. It works on this driver, in 64-bit and 32-bit processes, and avoids the graphics queue.
4. The DMA-BUF route qualifies: `dmabuf`.
5. `graphics-wsi`.

The last one needs a private graphics queue. If the game left none free, which is the usual case on AMD and Intel with their single graphics queue, a swapchain of any accepted format uses `compute-wsi` where the driver advertises it, even if the profile's `output_route` prefers another output. Only `FGVK_COMPUTE_PRESENT=0` forbids that. Otherwise the swapchain stays native.

### Separate presentation device

On RADV, unrelated work submitted while a swapchain image is acquired can leave a pending implicit fence on that image. A compositor checking the buffer's readability can then miss a ready frame. With `isolate_output` enabled, a compute WSI route on Wayland, XWayland or Gamescope with Auto, Compute or Transfer copies tries a second logical device on the same physical GPU. Sleet requires support for that model. A profile starting with Lossless Scaling can also use isolation when Sleet is unavailable. Graphics copies, DMA-BUF output, explicit application allocators and other drivers retain their original device. The switch is per GPU and applies at startup.

For XCB and Xlib surfaces, the existing bounded X11 probe checks the window and asks for the XWAYLAND extension. Its result is cached separately from support for synchronization objects. An unknown display or native Xorg keeps the game device. Gamescope's enabled WSI layer with a private Wayland display also qualifies, even when FGVK sees an X11 window. Disabling Gamescope WSI still permits an independently confirmed XWayland server. Surface checks run at creation and never use presentation feedback to time a frame.

The loader creates the device below the layer. The display device has its own graphics queue for generation and format conversion, a compute queue for presentation and the selected transfer queue if applicable. These queues do not change the game's advertised queue counts. The existing worker, generation provider, presentation IDs, FIFO timing, waits and diagnostics use the selected factory. The display device owns the lower swapchain and handles its queries, timed presents, releases and destruction. A replacement can reuse its predecessor's device. No old handle is passed to another logical device. Missing capabilities or a rejected setup fall back to the game device when creation can be retried. The device requests the selected model’s FP16, subgroup size control and cooperative matrix features independently. It uses KHR swapchain maintenance when the game exposes the KHR release command and the driver offers the extension, otherwise EXT. Calibration prefers KHR with an EXT fallback.

Each game image has one dedicated allocation with a matching image on the display device. The devices share the allocation and three binary semaphores via opaque file descriptors. The game releases the image after the application's waits. The display graphics queue acquires it, runs generation and signals the game's queue before the next game submission can execute. A separate signal and ownership release accompany the last source read, including a history-only release. The game's private queue waits for this signal on reacquisition and transfers ownership back before signaling the application. An unpresented acquisition released by the game needs no second ownership transfer. Per-image timeline values cover the game's submissions during retirement.

When overlap is disabled or there is no gap, the producer waits for the worker to hand off the preceding batch before it submits the next generation on this device. This keeps the following generation off the previous batch's implicit fences. There is no wait for a compositor timestamp or physical scanout.

The per-GPU `isolated_overlap` setting (on by default, overridden by `FGVK_ISOLATED_OVERLAP`) allows a [single earlier submission](frame.md#admission) between a generated present and acquisition of the following image. Direct generation keeps its existing readiness check and Copy keeps the acquire semaphore wait on the GPU. The real copy still uses the selected worker queue. Overlap needs no additional device, queue, image or copy. On retirement the renderer logs `overlapped_submissions`, the number of successful submissions during these gaps. This count does not measure simultaneous GPU execution.

### DMA-BUF route

It qualifies outside Gamescope on NVIDIA, AMD or Intel, unless the user turned it off, with a separate compute queue and an 8-bit UNORM sRGB swapchain in IMMEDIATE or FIFO mode, without the present timing flag, with identity transform and opaque alpha, on a window that the driver does not own yet. The device needs the seven extensions of the [device chapter](layer.md#dma-buf-extensions). The rest depends on the window:

| Window | Swapchain format | The desktop needs |
| --- | --- | --- |
| Wayland | RGBA8 or BGRA8 | `linux-dmabuf` version 3 or later, `linux-drm-syncobj`, `tearing-control`, `presentation-time`. Used if present: `fifo-v1`, `commit-timing-v1` |
| X11, by XCB or Xlib | BGRA8 | DRI3 1.4 and Present 1.4 with the `SyncObj` and `Async` capabilities, a window and a root window of depth 24 |

With `output_route = "compute"` the normal fallback skips DMA-BUF. With `output_route = "dmabuf"` it comes first, because the compute route is then off. `FGVK_DMABUF` set to 0 turns it off. An X11 window of depth 24 has no other pixel order than BGRA. Xwayland has these versions since 24.1. An X server without them keeps Vulkan presentation.

The images need a layout, called a DRM format modifier, that both sides know. The GPU offers the modifiers of the format that have one memory plane, `TRANSFER_DST`, room for the extent, and export as a DMA-BUF. Layouts with more planes carry compression metadata, which a plain copy does not keep valid for a display. The compositor's `modifier` events say what it imports. On X11 the reply to `GetSupportedModifiers` does, with the lists of the window and of the screen. From the modifiers in both lists:

1. If `0x0300000000606015` is there, use only that one. It is NVIDIA's uncompressed layout for images of screen size.
2. Otherwise drop linear (0).
3. Give the rest to `vkCreateImage` as a list. The driver chooses, and `vkGetImageDrmFormatModifierPropertiesEXT` tells which one the compositor must be told.

An image is announced to a Wayland compositor with `create`, which it answers with `created` or `failed`. One thread of the layer reads the connection, and it hands the answer to the thread that waits. No other thread of the layer may read or wait for events on this connection: it could miss an event that the reader has just taken, and would then wait forever.

If nothing is left, the route is not possible, as when the compositor draws on another GPU. It could import linear images, but would read them across the bus. For a 1440p image that took Umbriel about 17 ms, and it dropped half of the images, with VSync on and off. The driver makes a copy that suits the other GPU and lost none. The log line `DMA-BUF output` shows the modifier.

The driver's swapchain is created on a private `wl_surface` without a role, or on a private X11 window of 1×1 that is never mapped, with an extent of 1×1, so that the game's handle and extension commands stay valid. The Vulkan surface for it is of the same kind as the game's and uses the game's connection. The layer shows its own exported images on the game's window. A window has one owner at a time: once the driver has owned it, the DMA-BUF route never takes it back, because on Wayland both would use its synchronization object.

On X11 the layer opens a connection of its own for the private window, the images, the presents and their events. The game must not receive events or errors for requests that it never made. A thread waits for the events.

A present can switch between IMMEDIATE, MAILBOX and FIFO, see [Direct output](output.md#direct-output). One that selects any other mode, such as FIFO_RELAXED, returns out of date, and the next swapchain on this surface goes to the driver.

## The game's images

The image ring gives images to the game and takes them back. Each image is free, being signalled, acquired or pending.

**Acquire.** Both Vulkan acquire commands forward the original request for a native swapchain. Every managed swapchain has its own image ring. If that binding is missing, acquisition fails without returning a driver image.

Hold the call if a [release point](waits.md#when-the-game-is-held-by-its-own-wait) is still set, which the present before it normally has waited for. Deduct that wait from a finite timeout. Poll the worker once for completed presents, then release the presentation lock. Take the image that has been free the longest, waiting up to the remaining timeout. Without one the result is `VK_NOT_READY` for a timeout of zero, else `VK_TIMEOUT`. An image is free as soon as its last use was *submitted*, so its reuse has to wait on the GPU for that use:

- If the last use and all earlier work of the private graphics queue have already finished, and only a semaphore was asked for, give the semaphore a signalled payload from the CPU (a temporary `SYNC_FD` import of -1). No submission is needed. The first import that the driver refuses turns this off for the device, and `FGVK_HOST_ACQUIRE=0` does so from the start.
- Otherwise submit an empty batch to the private graphics queue that waits for the image's last release value and signals the game's semaphore and fence.

**Release values.** The ring has one timeline semaphore for the private graphics queue and one for the queue that copies images. Every use of an image ends with a signal of the next value on the queue that used it. The image remembers the timeline and the value.

**Present** moves the image to pending and returns a job. Only the job can give it back, either with the copy that reads it or with an empty submission. A job that is dropped without either reports an error, since nothing proves that the game's semaphores were consumed.

**Notices.** A suboptimal lower swapchain is reported with the next successful acquire, once. An error is reported by every later acquire, also one that comes from the acquire's own submission.

## Private queues

All private queues on a device share one mutex for submissions, presents and idle waits. This includes the optional separate copy queue. The swapchain lock is taken inside it, and nothing is taken inside that one.

Submissions to the private graphics queue also signal a timeline of their own, the *tail*. The acquire above uses it to see whether the queue has finished. Submissions on other queues never signal it.

## Copies

Before a copy the source goes from `GENERAL` to `TRANSFER_SRC_OPTIMAL` and the target from `UNDEFINED` to `TRANSFER_DST_OPTIMAL`, and afterwards to `GENERAL` and `PRESENT_SRC_KHR`. All barriers use the transfer stage, which the semaphore waits cover.

With [Mesa transfer copies](layer.md#queues) on RADV up to RDNA3, `compute-wsi` requests disabled compression only on the lower display swapchain. RDNA4 needs no such request. The game images and intermediate images retain their normal compression policy. If the driver rejects that request for format, feature, initialization, compression or device memory reasons, creation retries once with ordinary compute copies and no compression override. The retry omits the retired old swapchain.

Mesa can require compute work to prepare an image for display. The dedicated transfer queue copies the pixels, restores the source layout and signals the copy semaphore with the target still in `TRANSFER_DST_OPTIMAL`. The presentation queue waits at `ALL_COMMANDS`, transitions that target to `PRESENT_SRC_KHR` and signals a second semaphore for presentation. Each lower image owns its transition command and both semaphores. The image is shared concurrently between families. Drawing a generated frame directly into a lower image bypasses this copy and transition.

With the proprietary NVIDIA driver, `compute-wsi` uses a [separate copy queue](layer.md#queues) when available. By default it copies directly between images, without the intermediate buffer. Presentation waits for the copied image's binary semaphore on compute. DMA-BUF, graphics output and frames generated straight into a screen image keep their existing paths.

With NVIDIA's proprietary driver the detour through a buffer on a compute queue is deliberate. An image copy or a shader there has to share the GPU with the game's rendering, so its duration depends on the load. The two buffer copies do not. For a 2560×1440 RGBA8 image on an RTX 4060 Laptop, median GPU time in ms:

| Copy on the compute queue | GPU otherwise idle | Graphics queue busy |
| --- | --- | --- |
| Image to buffer to image | 0.5 to 1.0, depending on the clock | 0.49 |
| Image to image | 0.11 | 3.6 |
| Shader, image to image | 0.11 | 2.7 to 3.2 |
| Buffer to image alone | 0.25 to 0.5 | 0.25 |

With every other driver Auto copies straight into the lower image. The table gives the automatic choices. They depend on the queue selected after fallback. A boolean `buffer_copy` overrides the worker method on compute, separate copy queues and DMA-BUF. True allocates one shared device-local buffer and records image-to-buffer and buffer-to-image copies. False records an image copy. All uses of the scratch buffer stay on the same worker queue. Copies on the game's or private graphics queue, conversion and direct generation keep their original commands.

| Copy | Method |
| --- | --- |
| Game image to generator | Blit with the nearest filter, since formats can differ |
| To the lower image on a separate NVIDIA or Mesa copy queue | Image copy |
| To the lower image on a compute queue, NVIDIA's proprietary driver | Image to buffer to image, through one device local buffer |
| To the lower image on a compute queue, other drivers | Image copy |
| Generated BGRA8 or 10-bit image that still needs conversion before a compute or separate queue copy | Blit on the generator's graphics queue |
| Real frame on the private graphics queue or the game's | Image copy |
| Generated image on the private graphics queue | Blit, which also converts the format |

A compute queue cannot blit, and the copies there keep the bits as they are. BGRA8 and 10-bit images generated in a different format therefore need conversion before that copy. On the compute route and with DMA-BUF this is the last step of the generation, on the graphics queue that it runs on: a blit with the nearest filter from the generator's image into an image of the swapchain's format, which the output worker then copies like a real frame. The blit is finished before the output is due, so the timed copy is the same for all formats. A shader on the compute queue at the time of the copy would have to wait for the game's rendering, as the table above shows.

When converting, the generator's own outputs are only needed until the blit. All sets share one of them for each output, and each set has converted images of its own. The converted image is left in `GENERAL`, and the generator's timeline value for the output is signalled after the blit.

RGBA8, RGBA16 float and [packed HDR10 outputs](generation.md#what-the-generator-is-given) already have the target format. Each set has its own output images and needs no blit.

The generator has private input and output images. Sharing them with the game would tie the game's images to the history.

**sRGB swapchains.** A blit between an sRGB and a UNORM image converts to linear light, which in 8 bits merges most dark tones. The generator also expects the stored values, as it gets them from a UNORM swapchain. For an 8-bit sRGB swapchain its images are therefore created as `R8G8B8A8_SRGB` with the flags `MUTABLE_FORMAT` and `EXTENDED_USAGE`, and all shaders view them as `R8G8B8A8_UNORM`. A blit with sRGB on both sides returns every one of the 256 values unchanged.

## Layouts

On split routes the game still requests exclusive images. Each private image returned to the game uses concurrent sharing across the route and every queue family the game requested, including upload queues. Private output images keep the narrower route list. Single-family routes keep the game's exclusive sharing.

On a concurrent replacement, local queue-family indices become `QUEUE_FAMILY_IGNORED`, including for barriers that do not mention presentation. For a transfer between two game queues, the command pool identifies the recording family. The release half performs the layout transition and the acquire half uses the resulting layout. Each keeps its own access scope. Command buffer and pool destruction retire the mappings. Barriers on other images retain their ownership semantics.

The game moves its images to `PRESENT_SRC_KHR` before it presents, but that layout is only valid for swapchain images. The layer therefore replaces it with `GENERAL` for the images that it allocated, everywhere the game can name it:

- in `vkCmdPipelineBarrier`, `vkCmdWaitEvents`, their second versions, `vkCmdSetEvent2` and `vkTransitionImageLayout`,
- in render passes, whose attachment descriptions name layouts before the images are known. The layer remembers views, framebuffers and render passes, and begins a variant with replaced layouts when an attachment is one of its images.

The commands are forwarded unchanged when no managed image exists or none is named. An error that a recording command cannot return is kept until `vkEndCommandBuffer`.

An image view that inherits its usage gets the usage that the game asked for, since the layer's image has more.

## Presenting

`vkQueuePresentKHR` goes to the managed path if it names exactly one managed swapchain. A present of several swapchains with a managed one among them is refused with `ERROR_UNKNOWN`, and its fences are signalled. A device loss while signalling stops further submissions and returns `ERROR_DEVICE_LOST` for the batch. All other presents are forwarded unchanged.
