# Making generated frames

The offscreen `backend-probe lossless-hdr10 PATH` case reads a local DLL and compares all packed HDR10 pixels between a private run and a run alternating a booked direct first image with an unavailable one. Batches cover one through four generated images. The probe substitutes `GENERAL` at the final presentation barrier of its offscreen image and uses binary semaphores for the simulated acquisition and presentation.

This chapter defines the generator: how its work is described, recorded and synchronized, which model runs, and which passes each model has. The code is the `fgvk-backend` crate and `dispatch/src/backend`. The generator knows nothing about swapchains or pacing. It gets images, a timeline and positions in time.

What the optical flow shaders calculate is defined by their GLSL sources in `engine/rust/backend/shaders/sleet`, together with the trained weights in the `.f32` files there. The [code map](../RENDERER-ARCHITECTURE.md#built-in-midpoint-motion-model) explains their methods and their proofs. This chapter defines everything around them.

## Isolated Direct experiment

The `isolated-direct` example in `engine/rust/dispatch/examples` is a hardware probe for RADV. The runtime uses the [regular generator with shared game images](swapchain.md#separate-presentation-device) and keeps this standalone probe for controlled comparisons. Build the example with the `driver-probe` feature and run it only inside a sandbox with a private Wayland compositor and an AMD render node. Leave the implicit layer disabled. The probe requires Vulkan 1.3, a graphics queue, a separate compute family with presentation support, a MAILBOX surface with RGBA8 storage images, and opaque FD memory and semaphore sharing on the same physical GPU.

The graphics device draws two alternating source images. The display device imports both dedicated allocations. A binary semaphore and matching external queue family barriers transfer each source to the display device. Sleet reads the pair and writes the generated frame straight into a swapchain image. The display queue copies the real frame and releases the previous source back to graphics with a second semaphore. The current source stays available for the next interpolation. Each queue fences its own command buffer reuse. Only the display device acquires or presents screen images.

Use `verify` to compare every pixel of seven Direct outputs with private Sleet outputs copied to the screen, and to check all eight real frames. Use `bench` for 120 sources without readback. The first source has no predecessor. The remaining 119 have one generated output each. The benchmark waits for the generation timeline and spaces the real output one interval after a late generated one. The `free` control keeps the original fixed deadlines even after a stall. Neither mode uses presentation feedback to time submissions. Feedback is diagnostic and a missing final callback is unscored.

The `shared` control uses the same two queue families on a single logical device, with ordinary family transfers and no external imports. Both configurations use FP16 and 1280×720 by default. The options `fp32` and `qhd` select full precision and 2560×1440. Set `load=N` for 0 to 64 additional graphics clears per source and `slot=N` for 1,000 to 50,000 microseconds per output. These synthetic rates do not measure game latency or prove physical scanout behavior.

## What the generator is given

| Item | Rule |
| --- | --- |
| Sources | Two images. The n-th source goes to image `n mod 2`, counted from zero |
| Destinations | `sets × capacity` images. Set `s` has the images `s·capacity` to `s·capacity + capacity - 1` |
| Format | RGBA8 UNORM for 8 bit SDR, otherwise RGBA16 float, with the packed HDR10 options below |
| Timeline | One semaphore, zero at the start, shared with the source copies |
| Queue family | Every submission names its queue, always of this family |
| Shader cache | A file path, optional |

Sources and destinations are in `GENERAL` whenever the generator's work starts, and it leaves them there. It overwrites the destinations completely.

**HDR10 source images.** Sleet can sample both originals directly in the game's A2B10G10R10 or A2R10G10B10 UNORM format. The layer checks optimal tiling, blit destination support, linear filtering and image support at the requested size with sampled and transfer destination usage. Without that support it uses RGBA16 float. The exchange retains this choice through deferred attachment. Sleet never binds an original for storage. Cleaned images stay in RGBA16 float, including the alpha channel used by the interface passes. Sampling the original 10-bit values avoids rounding them to half floats before filtering, so the generated pixels can differ. The DLL model, scRGB and SDR keep their existing formats.

**HDR10 output images.** On routes that copy between queue families, Sleet and Lossless Scaling can write A2B10G10R10 UNORM directly. Sleet also requires packed sources. Both models require optimal storage support and a private image of the requested extent with storage and transfer source usage. When drawing into a lower image, [swapchain creation](swapchain.md#creating-the-lower-swapchain) must also have secured storage usage there. All destinations of an exchange use the same path. A2R10G10B10 has a different channel order from the shader's `rgb10_a2` and keeps the conversion blit.

Lossless Scaling keeps its RGBA16 float sources, linear working images and motion passes. The final scRGB to PQ shader can quantize directly to RGB10_A2, avoiding an intermediate RGBA16 float store and conversion blit. The changed rounding can shift a channel by one 10-bit step. Only the first generated frame can use a reserved display image. Later outputs use the packed private destinations, as does the first if a reservation is unavailable.

The `_packed` synthesis passes read the same tile flags as `hud_restore`. Each pixel outside a selected 32×32 tile goes straight to the destination. On a selected tile, synthesis stores the background in RGBA16 float. Restoration samples that background, applies the usual interface calculation and writes the packed pixel once. On a scene cut it can select an original instead. Outputs finish in order and reuse one full-size floating-point background. No pass reads a packed destination.

## Starting the generator

When the launcher and the current profile both select Sleet, swapchain creation checks device support and allocates the exchange. The first source admitted to generation opens the backend, builds the pipelines and records the commands before submitting the source copy. A swapchain replaced before that point never compiles shaders or opens the pipeline cache. The first source still feeds the history.

If opening fails, the layer presents the real frame and uses the existing [recovery schedule](lifetime.md#recovery) to retry. Device loss propagates immediately. An exchange that never opened has no generator work to drain. The layer still checks outstanding transfers before replacing it.

Probes, DLLs and a switch between models at swapchain creation still open immediately so the startup model can serve as a fallback. A [live replacement](configuration.md#replacing-the-generator) also opens before taking over.

## One batch

A batch belongs to one source. `released` is the last value that the previous batch signals, zero at the start.

1. The caller submits the source copy. It waits for `released` if that is not zero, and signals `released + 1`.
2. The caller asks for a list of positions. They increase strictly, lie strictly between 0 and 1, and are at most `capacity`. An empty list only updates the history.
3. Wait for the batch three before this one, at most 250 ms. After this the constants of this batch's phase are unused.
4. Write each position into the constants of its output.
5. Submit everything with one queue submission call, so that the driver accepts all of it or nothing:

```text
value = released + 1
submission 0:  waits for value at ALL_COMMANDS
               initial commands (first batch only), source commands,
               pair commands (if there are outputs), output 0 (if any)
               optional timestamp of output 0
               signals value + 1
submission i:  output i, optional timestamp on the last output,
               signals value + 1 + i
released = value + max(1, outputs)
```

Every output has its own value, so that the worker can copy the first one while the GPU still makes the next one.

The opt-in `FGVK_SLEET_SPLIT=1` experiment applies only to Sleet with capacity one. A batch that generates an image uses three submissions in the same queue call. The first waits for the source and any direct acquire, runs the initial and source commands, and ends after the L6 predictions. The second runs through the L3 predictions. The third runs the remaining pair commands, writes the output and any timestamp, and signals the normal output timeline and any direct presentation semaphore. This gives other GPU clients scheduling opportunities. It adds no queue, host wait or display timing input.

The first two submissions signal `value` and `value + 1` on a separate timeline owned by the context. The following submission waits at `ALL_COMMANDS` for each corresponding point. Both points precede the external output signal. The next source value is greater than either point. Empty history batches and abandoned sources never use this private timeline. It retires with the command pool.

With interval history enabled, fixed 2×–5× timestamps output 0 by default. The optional Real interval source timestamps the end of the source copy. A [GPU trace](diagnostics.md#trace) requests both timestamps independently of the pacing choice.

Target FPS timestamps output 0 on a suitable caller queue. When the [output worker](output.md#a-target-rate) needs the entire batch or [rate selection](rate.md#lowest-multiplier-for-a-target) needs its completion time, also timestamp the last generated output. For one output the same query serves both purposes. Only a source generated according to its target plan can provide these times.

Each output set owns separate queries. The source command records a bottom-of-pipe timestamp after the copy when needed. A split GPU trace also records a top-of-pipe timestamp before the copy. The source command resets its queries before use. Only the end timestamp can drive the Real clock. A pre-recorded command buffer does the same after each measured output in that output's existing submission, before its signal. This covers Direct and Copy, including FIFO and FIFO_RELAXED. Read without waiting only after the corresponding signal and before reuse. The previous final signal orders reuse even after a timeout. The generator retains both pools through retirement. Allocation or recording failure leaves host measurements available. Device loss during query setup or retrieval propagates.

Target FPS compares GPU times to the game's submissions and the worker's observations. Sample the device and monotonic clocks together at most once per second before submission. Each set keeps its own calibration. Convert the wrapped tick difference using the timestamp period, round up to nanoseconds and add the reported maximum deviation to avoid overestimating spare time. Discard times before this source's arrival or whose late edge is after the observation. Missing calibration or an unavailable query leaves the existing host timing in effect.

If the submission is refused, nothing was accepted. The caller then *abandons* the source: `released` counts up by one, since the copy already signalled that value, and the batch number counts up as well.

**The first source** has no partner. Its batch has to be empty. The [warm-up](lifetime.md#recovery) takes care of this.

## Phases

The generator records all its command buffers once when it opens. Later batches only submit them.

The newest source alternates between two images, and the longest history of a model has three. The recordings therefore repeat every six batches. Six is also more than the three batches that may be in flight. Each phase has one source command buffer, one buffer per pair piece when the model uses pairs, and one for each destination, in two versions if the model treats the exact midpoint differently.

The initial commands move the generator's own images to `GENERAL`, clear those that start with a value, and run the first passes of the model for the older history entries. This makes the start look like a scene that stood still.

## The graph

A model is plain data. Tests check it without a GPU.

- An *image* has a size, a format and an origin: given by the caller, scratch, black, or cleared once and then kept between batches.
- A *pass* is one dispatch: its shader, sampled images, storage images, samplers, constants and group count, and whether it reads what it writes. Instead of a fixed group count it can name one that an earlier pass writes on the GPU. A count of zero starts nothing.
- A *step* is the list of passes that take turns by phase.
- A *batch of steps* runs together behind one barrier. No member writes an image that another one touches.
- The graph has four parts: *source* (each source, history or not), *pair* (once if there are outputs), *shared* (once for each output) and *finish* (for each output, into its destination). *Midpoint* replaces finish for the position 0.5, if the model has it.
- A pass can ask for *fractions*. The R8 whole-number images that it samples then have a second view, R8_UNORM and for sampling only, so that the samplers can filter them. These images are created with `MUTABLE_FORMAT` and the list of both formats, all others without.

**Barriers.** Before each batch of steps, one barrier per image of its passes: from shader write to shader read for sampled images, from read to write for storage images, and from both to both if the pass reads what it writes. All use the compute stage and stay in `GENERAL`. A pass with a group count from the GPU also waits for that write, from shader write to indirect command read, and the pass that writes the counts waits until the last batch has read them. Each command buffer starts with a global barrier from shader write to shader read and write, which orders it after earlier batches on the queue. An output's command buffer also moves its destination from `UNDEFINED` to `GENERAL`, since the old content is not needed.

**Bindings.** One descriptor set per pass, with uniform buffers from binding 0, samplers from 16, sampled images from 32, storage images from 48 and read-only storage buffers from 64. Buffers are dynamic. Constants and weights share one mapped buffer, in device-local memory if the device has such memory that the host can write. Shaders read weights all the time, and from host memory every read that misses a cache would cross the bus.

**Samplers.** Linear with a transparent black border, linear with an opaque white border, linear clamped to the edge, nearest clamped to the edge.

**Constants.** Twelve 32-bit words for each output of each phase, 256 bytes apart in one mapped buffer. Slot zero holds the fixed ones.

| Word | Value |
| --- | --- |
| 7 | The position in time, a float |
| others | 0 |

**Memory.** Images are placed in shared blocks. A new block has four times the size of the image that needs it, at least 4 MiB and at most 32 MiB. A larger image gets a block of its own size.

**Pipelines.** They are built in parallel on the calling thread and one to three helpers (a quarter of the cores), the largest shaders first. The pipeline cache is a file that all games share, `fgvk_rust_pipeline_cache.bin` in the user's cache folder. It is read once, and written to a temporary file and renamed if its size changed. A file over 64 MiB is ignored, a damaged one replaced.

## Which model runs

```text
Lossless Scaling selected  -> the models of the user's DLL
else Sleet supported       -> Sleet, fast unless FGVK_SLEET_FAST=0
else                       -> no generated frames
```

Sleet is the only built-in model. It takes every size, every encoding and one to four outputs. If the device cannot run it, the game gets a native swapchain and the log says why. The same happens to a live change to it: the running model stays.

**Sleet is supported** on a device of any vendor with Vulkan 1.3 whose compute stage supports basic, arithmetic, shuffle and relative shuffle operations in subgroups of 32. The mandatory passes need 256 invocations per workgroup, 23,168 bytes of shared memory and five storage images per stage. The shaders count on exactly 32 invocations per subgroup:

| Subgroup sizes of the device | What Sleet does |
| --- | --- |
| Only 32, as on NVIDIA | Nothing more is needed |
| A range that contains 32, as on AMD (32 to 64) | Enables `subgroupSizeControl` when the game creates its device, and creates each of its pipelines with a required subgroup size of 32. The device must allow this for compute and at least 8 subgroups in a workgroup |
| Any other | Not supported |

`check_vertices` needs more than that: 512 invocations in a workgroup of 32×16, and where the subgroup size is requested, 16 subgroups in a workgroup. On a device without them Sleet leaves out this pass and `vertex_detail`. The slot for the match then stays zero, and the synthesis draws as if nothing were known about it.

The 16-bit variants also need cooperative matrices of 16×16×16 with 16-bit floats throughout, in subgroup scope, and the Vulkan memory model with device scope. On a device without them Sleet runs in full precision even if the profile allows FP16.

## Sleet, the built-in model

Brightness pyramids of the two sources are compared from coarse to fine. That gives one motion for each 8×8 block. Small patches refine it to parts of a pixel. A small network or a filter then turns the patch motions into a dense field. Synthesis reads both sources along the field and blends them. The user interface is found separately, because it must stay in place while the scene moves behind it.

Motion is found once for each pair of sources, symmetrically around the middle. All outputs share it.

In the tables, *new* and *old* are the two sources, L*n* is the pyramid level *n*, and `/n` divides a size by *n* and rounds up. Pairs of names in one row run together.

### Size and range

The model works at every size and in every encoding on the game's own pictures. Nothing is stretched to another size first. Three specialization constants tell the shaders what the pictures are, so each pipeline is compiled for them and the default costs nothing:

| Constant | Meaning | Default |
| --- | --- | --- |
| 1, 2 | Width and height of the pictures in pixels | 2560, 1440 |
| 3 | The curve: 0 for SDR, 1 for scRGB, 2 for HDR10 | 0 |

**Units.** The model was made on pictures of 2560×1440. All motion, grids, thresholds and trained weights therefore count in *units* of such a picture: the picture is always 2560 units wide and 1440 high, and one unit is 0.75 pixels at 1920×1080 and 1.5 at 3840×2160. If the shape differs, a unit is not square. Pixel `q` has its centre at `(q + 0.5) · (2560, 1440) / (width, height)`. Passes that sample the pictures with a filter only use units. Three kinds of passes need the pixels themselves:

- *The interface passes* work on tiles of 32×32 pixels at every size, `/32` of the picture in each direction, because their network looks at strokes that are a few pixels wide. Tiles and blocks of 2×2 can hang over the edge. The network clamps source reads to the picture. Only valid quads fetch a matte and only valid pixels read or write cleaned sources and output. On a cut the interface pass copies the same original chosen by synthesis, including the earlier source at a tie. A reveal always uses the later source.
- *`full_fit_sdr8`* takes its colour samples from single pixels.
- *The synthesis* always runs 40×90 workgroups of 64×16 units, since the grids that a workgroup shares have fixed distances in units. Each draws the pixels whose centres lie inside its area. The first one along an axis with `start` units is `(2 · start · width + 2559) / 5120` in whole numbers, and the same with 1439 and 2880 for the height. They are drawn in blocks of 2×2, one per invocation, in rows from the first pixel on. A smaller picture leaves invocations idle, and a larger one takes several rounds. At 2560×1440 there is exactly one block for each invocation, in subgroup order for the full model’s 4×4 cells. At other sizes the full model uses a local value when any quadrant needed for the boundary mean is inactive. What the four pixels of a block share, such as the four motion vertices around them, is looked up at the block's centre. A block can reach past those vertices by half a pixel, where the weights are limited to 0 and 1.

**Pictures of more than 8 bits.** The cleaned sources then have 16-bit floats instead of RGBA8, and passes writing pictures use their `_high` variant or the packed HDR10 finish described above. The detector issues the four pairs of source reads for a 2×2 block before storing its cleaned pixels. Some GPUs cut a value off when they store it with 16 bits, so these variants first round it to the nearest value that 16 bits can hold. A still picture then comes back exactly in 10-bit SDR.

**HDR.** Light has no upper end there, and the thresholds were chosen for SDR. Every pass sends a colour that it reads from a source through a curve: with `n` in nits a channel becomes `sign(n)·(|n| / (|n| + 200))^(1/2.2)`. Dark and ordinary tones then look as in SDR, 200 nits come out at 0.73 and 1000 nits at 0.92. Motion tracking and stroke detection apply it to the original samples, including gathers. The cleaned sources hold such values. The interface network also limits floating-point SDR inputs to the range from zero to one and keeps the sign of scRGB colours. The synthesis and `hud_restore` turn what they write back into the encoding of the game. An unchanged HDR10 colour comes back as the same step of 10 bits up to about 3000 nits, and within three steps above that.

### The passes

The motion grid is 3584×1856 for every picture, so that all levels have whole sizes. L1 is 1792×928, L2 896×464, down to L6 at 56×29.

The motion comes from a tile search that goes from L6 down to L2.

| Part | Pass | Reads | Writes |
| --- | --- | --- | --- |
| Source | `half_luma` | new | L1, L2, L3, colour corners (449×233), colour centres (L2 size) |
| | `hud_count`, together with `half_luma` | Source count | Source count plus one |
| | `down_luma3` | L3 | L4, L5, L6 |
| | `vertex_detail`, together with `down_luma3`, fast model only | L1 | Detail around each of the 321×181 vertices, R32 float |
| Pair | `coarse_wide_search` | L6 of both | Vectors of L6, one per 8×8 texels; change of brightness, votes for a camera shift |
| | `hud_detect_kept`, together with `coarse_wide_search` | Both sources, source count | Interface flags, cleaned sources, matte |
| | `coarse_scale` | L*n* of both, its vectors | Predictions for level *n - 1* |
| | `half_search`, at L5, L4, L3, L2 | L*n* of both, predictions, filtered field of the previous pair | Vectors of L*n* |
| | `compare_structure`, together with the first `coarse_scale` | Colour centres of both | Changes of fine contrast, 288 groups of patches |
| | `hud_infer`, together with the first `half_search` | Sources, flags | Cleaned sources, matte |
| | `hud_fill_kept`, together with the second `coarse_scale` | Sources, flags, matte | Cleaned sources, source count set to zero |
| | `coarse_filter` | Vectors of L2 | Filtered field, kept for the next pair |
| | `fine_search` | L2 of new, filtered field, centres of both | Vectors, one per 8×8 texels of L1 |
| | `half_midpoint` | L1 of both, vectors | Midpoint motion |
| | `full_fit_sdr8` | L2 of both, midpoint motion, both sources | Patch motion (224×116), competing motion |
| | `aggregate_motion_trust` | L2 and L1 of both, patch motion, weights | Dense field (896×464) |
| | `choose_layer_measured` | Centres, dense field, changes of fine contrast | Scene class, camera |
| | `estimate`, full model only | Corners, centres, dense field | Camera and competing motion |
| | `stroke` | Sources and dense field | Labels, panels, near objects |
| Output | `fit_vertices` | Dense and competing motion, position | Motion at 321×181 vertices |
| | `synth_select`, together with `fit_vertices`, fast model only | Scene class, side panels | Group counts for the parts of the synthesis |
| | `relight` | Sources, dense and competing motion, position | Exposure and fixed marks, in the same image |
| | `check_vertices`, fast model only | L1 and detail of both, dense and competing motion, interface flags, position | The same image: better motion, and how well it matches |
| Finish | `synth_…` | Cleaned sources, all motion, vertices, tile flags for packed output | Destination and any floating-point background |
| | `hud_restore` | Sources, flags, cleaned sources, scene decision, position, background | Destination with interface restored |

- `coarse_scale` and `half_search` alternate, from L6 down to L2. They are described [below](#the-tile-search).
- The coarse levels are small and each waits for the one before, so they leave much of the GPU unused. The passes that need no motion run beside them. They must keep their own order, and no pass may write an image that another pass beside it touches.
- `compare_structure` compares the fine contrast of the sources in 128×72 patches, 32 for each group. `choose_layer` is a single group. It would spend most of its time on these reads, so it only adds up the 288 results, and only if the scene needs them.
- `choose_layer_measured` also decides whether the pair can be drawn at all. When it cannot, every generated frame repeats the real frame nearest in time. A torn picture is worse than a repeated one.
- The cleaned sources are full copies of both sources that differ only in the 32×32 tiles with bit 4 in the interface flags. They belong to the source slots and stay from pair to pair. `hud_detect_kept` always copies the newer source. The older one has its copy from the last pair, so it only gets the original back in the tiles that the flags of the last pair still mark. If the source count is not one, the older source took no part in the last pair and is copied as a whole. The count starts at one, so the first pair copies both.
- `hud_infer` works on a tile that `hud_detect_kept` found only if its neighbours confirm it: at least two of the 5×3 tiles around it share coloured edges, or four share strong ones. A crosshair has no such neighbours, so the flags also remember each tile. If the tile has motion, a counter goes up by two, to at most 12, for a pair whose sources share strokes at the same place, and down by one for any other pair. Without motion it stays. From six on the tile needs no neighbours. Sharing strokes means that the shared energy of the edges is above 8, and that the tile was found or that its edges in one direction count at least 6 and share a fifth of their energy. The colours need not be equal, because some games draw the crosshair as the inverse of the scene. Flag bits: 1 strong, 2 coloured, 4 found, 8 confirmed by the counter, and the counter from 16 on. The full model has no counter.
- The full model uses the synthesis shader `synth_plain_evidence` for the midpoint and `synth_timed` for any other position.
- The fast model draws the same picture with up to three variants of that shader, one after the other. All branches of a shader share one set of registers, so the rare ones made the usual picture almost twice as expensive. Each variant contains only what its own workgroups of 64×16 units need, and leaves the others alone:

| Workgroup | Midpoint, one output | Midpoint, more outputs | Other positions |
| --- | --- | --- | --- |
| *Plain* (no change of light, no whole-screen transition, no panel surface, no side panel over it) and an ordinary scene | `synth_plain_ordinary` | `synth_plain_ordinary` | `synth_timed_ordinary` |
| Plain and a camera turn | `synth_plain_turn` | `synth_plain_other` | `synth_timed_other` |
| All others | `synth_plain_rest` | `synth_plain_other` | `synth_timed_other` |

- `synth_select` looks at the whole picture. It sets the group count of a variant to 40×90 if the picture can have workgroups for it, and to zero otherwise. With a side panel both the variant of the scene and the last one run.
- A generator with one output uses the `_pan` variants of `stroke`, `fit_vertices` and the midpoint synthesis. They have corrections that exist for the midpoint only. With more outputs they are left out, since a corrected midpoint would jump against its neighbours.
- The fast model uses the `_fast` variants and leaves out `estimate`.
- FP16 selects the `_fp16` variants of the searches, the networks and their weights.

#### The tile search

It finds the shift from the new source to the old one for each 8×8 texels of a level, from L6 down to L2.

`coarse_wide_search` is the start, at L6:

1. It compares 256 evenly spread texels. The interval between the 64th and 193rd smallest difference includes zero under ordinary motion. The change of brightness is the point of the interval that is closest to zero. Every later step subtracts it from the new source.
2. It tries all shifts up to 16 texels per axis and compares every second texel of the 24×24 around the tile, so that a tile cannot take a look-alike that its neighbours do not share. The cost is the mean absolute difference, or, if the brightness changed, the root of the mean square after fitting one more offset. Texels outside the picture do not count, and at least a quarter must be left. The first of equal costs in row order wins.
3. Its 7×4 groups also vote on one shift for the whole picture, because a camera turn can be faster than the search reaches. The candidates are all shifts from 5 to 24 texels sideways, either way, and up to 3 up or down, 280 in all. Every group takes ten of them, correlates the overlap of the two pictures and stores its best one with its score.

`coarse_scale` turns the vectors of a level into predictions for the next finer one. It takes the most central of each 3×3 vectors, scores the four nearest results against the 4×4 texels of the finer tile, and doubles the best. After L6 it also picks the best vote for the camera's shift.

`half_search` scores the shifts around several starts. A window has 16×16 shifts, from -8 to 7, at L5 and L4, and 8×8, from -4 to 3, at L3 and L2. The cost of a shift is the sum of absolute differences over 32 texels of the tile (a checkerboard of 2×2 blocks). If the brightness changed, it is 64 times the root of the mean square after fitting one more offset. Smaller shifts from the start, then row order, break ties. *Near* means inside the window on the short side, 7 texels at L5 and L4 and 3 at L3 and L2.

1. The prediction.
2. Zero, if the prediction is not near it. It finds a character that the camera follows. It must lower the cost, like the next start, and neither is tried if a start before reached zero.
3. The vector among the eight neighbours that differs most from the own one, if it is not near it. It finds the background beside such a character.
4. Only at L5 and while the cost is above 48: the camera's shift, if it is more than 1 away from the result. It must lower the cost.
5. While the cost is above 48, more starts follow. Each must be more than 1 away from the result and lower the cost by more than an eighth:
   - the filtered field of the previous pair at the place that the tile came from, then at its own place,
   - only at L2, the predictions of the tiles three to the left and right and two above and below. Coarser levels would hand a wrong choice down and erase what moves against a turn.

`fine_search` then splits every tile of L2 into 2×2 blocks, and each block chooses between the vectors of the 3×3 tiles around it by the colours of both sources.

#### From the newer source to the middle

The vectors belong to places in the new source, but the picture between the sources needs the motion at its own places. A block at `q` with the half motion `v` is at `q + v` in the middle. So the vector for a place `p` in the middle comes from a block with `v(p - v) = v`. A vector of `fine_search` is a whole motion in texels of L2, which is the same number as half of it in texels of L1.

`half_midpoint` takes one step towards that block for every 8×8 texels of L1: it starts with `v(p - v(p))`. Then it searches around it in steps of 2, 1 and a half texel, comparing three samples of 2×2 texels, whose differences count up to 32 each. Unless they match exactly, one step of least squares over 3×3 samples, at most one texel per axis, gives parts of a texel. `full_fit_sdr8` takes the vector for each 4×4 texels of L2, halves it for the coarser grid, tries its eight neighbours 0.72 texels away and takes two more such steps over 4×4 samples.

#### Checking the motion of the vertices

The search and the fits compare areas in which a letter, a thin line or a spark is too faint to be followed. `check_vertices` compares the largest small copies of the pictures, L1, and lets every vertex take over a motion that explains the pictures better. The 321×181 vertices alone read the grid. Padding lanes take part in the barriers and supply no neighbouring motion. It invents none: apart from standing still and parts of a pixel, it only tries motions that other vertices have.

Vertex (*x*, *y*) of the 321×181 is at `q = (8x, 8y)` units. Its motion `f` is half of the whole one: at the position `t` the vertex comes from `q + 2t·f` in the first source and from `q - 2(1 - t)·f` in the last. The image has 642×181 texels. The left half holds the motion in *xy* and two values of the fit in *zw*, which stay with a motion wherever it goes. In the right half *x* is the share of the vertex that does not move, negative if the motion belongs to one source only, and *y* is the match from 0 to 1, which only this pass writes. The full model keeps other values there, so it has no such pass.

**Comparing.** Eight samples, `k` from 0 to 7, are at `4·(2(k mod 2) + (⌊k/2⌋ mod 2), ⌊k/2⌋) - 6` units around the place, which is every second one of 4×4. They are read with the linear filter, from 0 to 1. With the samples `a` and `b` of both sources:

- *detail* = Σa² - (Σa)²/8 + Σb² - (Σb)²/8, each half at least zero.
- *gap* = Σ(a - b)² - e + e/8 with `e = (Σa - Σb)²/8`, at least zero. An even difference in brightness so counts like that of one sample.

**The energy** of a motion is `(gap + 0.01) / (detail + 0.02)`, at most 1, plus its *distance*: the mean over the four vertices next to it of `min(1, |f - f'| / 16)`. Without detail the first part is one half for every motion, so it says nothing, and the motions around decide. The motions around are those of the last round. For a vertex of another workgroup it is twice the dense motion at its place.

*Standing still* means less than half a unit. The interface does so whatever the scene around it does, so there the distance counts only `n / (detail + n)`. `n` is 0.5 where nothing is known, and falls to 0.02 with the counter of the interface flags at 12, in a straight line. The counter is the highest one of the four tiles at ±6 units.

**The order.** Each workgroup settles 32×16 vertices by itself.

1. Compare the motion of the fit, and store its match `1 - min(1, gap / (detail + 0.002))`. It is zero if the motion belongs to one source only, or if one end is less than 8 units from the edge of the picture. Such a motion counts as one without detail from here on.
2. A vertex with an energy of 0.05 or less is done, since no motion could save more than that. If all are, the workgroup ends.
3. Try to stand still, then a step of least squares from the best motion so far.
4. Five rounds with a reach of 16, 8, 4, 2 and 1 vertices: try the motions of the four vertices at that distance to the right, left, below and above, as the last round left them, if they are in the workgroup and at least half a unit away from the own one and from those already taken from this list. After the four of the last round comes one more step of least squares.
5. A vertex whose motion changed, or whose motion has both ends inside, stores it with its match. A share below zero becomes zero.

A motion is taken over if both its ends are at least 8 units inside the picture and its energy is lower. Most cannot win, so two bounds come before the comparison: the distance alone, unless it stands still, and the energy of a perfect match with twice the detail that `vertex_detail` stored for the nearest vertex of either end. Between two vertices there can be more detail than at both, which is why it counts twice.

*A step of least squares* uses the slopes between the four texels around each sample, first those of `a` times `2t` plus those of `b` times `2(1 - t)`. It adds 0.0005 to both squares on the diagonal, turns texels of L1 into units, and moves by two units at most.

The pass does nothing where the synthesis does not use its result: with a change of light, with one zoom, slide or shift of the whole picture, in the other whole-screen transitions, and with a panel surface.

#### Between moving and not moving

Where the motion is doubtful, the pixel may be nearer to the truth if nothing moves. The fast synthesis mixes the moving picture with the plain average of both sources at the same place. *Error* is the mean colour difference between the two moved samples, weighted like the samples themselves, and *still* is the difference between the two unmoved ones, both from 0 to 1. The unmoved share is `max(0, error - still)` divided by the difference between the two results, and at most 0.65. Where the vertices know that the pictures match along the motion, it explains what changes, and only pixels that are the same in both sources can still stand still: with the match `m` between the vertices and `s` from 1 for equal colours to 0 for a difference of 0.013, the share is multiplied by `1 - m·(1 - s)`. The weight of each of the four vertices also has the factor `0.2 + m`. Bright or strongly coloured strokes that are the same in both sources can raise the share up to one, so thin letters stay whole. Letters of a moving text overlap by chance too, so this ends where the match comes near one, from 0.8 on. For a position other than the middle the share shrinks with the distance from it, down to zero at either source.

## The Lossless Scaling model

The user supplies `Lossless.dll`. The renderer reads the numbered resources (type `RCDATA`) in memory, never writes them to disk and never runs the DLL.

### Finding the shaders

1. Parse the PE file with checked offsets, up to 1 GiB. For each numeric ID take the neutral language, else the first one. The parsed file is cached in the process until its identity changes: device, inode, size and times.
2. The DLL has up to three tables with the same 48 shaders: 25 for quality mode and 23 for performance mode, whose IDs are 23 higher. The first two stages, 255 and 256, are shared.

| Table | ID |
| --- | --- |
| DirectX bytecode | `id` |
| SPIR-V with FP16 | `id + 49` |
| SPIR-V with FP32 | `id + 98` |

3. With FP16 allowed try FP16, FP32 and DirectX, else FP32 and DirectX. A table is accepted only if every shader has the bindings that its pass needs and the precision is right.
4. If a table is not at its usual place, look for one offset at which the whole table is valid. There must be exactly one.
5. DirectX bytecode is translated with `vkd3d-shader`, from `FGVK_VKD3D_SHADER_PATH`, a Steam runtime or the system.

The shader that writes the output gets an explicit storage format, which avoids an optional device feature. With FP16 quality shaders on Mesa's AMD and Intel drivers, five stages with four outputs are split into two pipelines, which the AMD compiler handles faster. Intel is treated the same without a measurement.

### Passes

*w* is 2 in quality mode and 1 in performance mode. The *flow size* is the source size times the flow scale, rounded down. Images are RGBA8 unless noted, a group covers 8×8 texels. Feature, change and coarser motion images sample black outside their borders, matching samples white outside.

**Source part.** Seven levels run together.

| Stage | Reads | Writes |
| --- | --- | --- |
| 255 | New source | Seven R8 levels of the flow size, each half the last. A group covers 64×64 |
| 267 | A level | *w* images of half its size |
| 268 | Those | *w* images |
| 269 | Those | 2*w* images of a quarter of its size |
| 270 | Those | 2*w* images in the newest history entry. Level 0 has three entries, the others two |
| 275 | All three entries of level 0, the oldest first and the newest last | 2 images |
| 276, 277, 278 | The last result | 2 images each |
| 279 | Those | Six R8 masks, each half the last. A group covers 32×32 |

**Output part**, from level 6 to level 0. `flow` starts black.

| Stage | Reads | Writes |
| --- | --- | --- |
| 257 | Previous and newest history of the level, `flow` | 3 images |
| 259, 260, 261 | The last result | 2*w* images each |
| 262 | Those, `flow`, the mask of this level (at most mask 5) | New `flow`, RGBA16 float |

The levels 2, 1 and 0 also find a second motion and its weight, both black before level 2:

| Stage | Reads | Writes |
| --- | --- | --- |
| 257 | Previous and newest history, second motion | 3 images |
| 263, 264, 265 | The last result | 2*w* images each |
| 266 | Those, second motion, mask | New second motion, RGBA16 float |
| 258 | Previous and newest history, `flow` before 262, second motion before 266 | *w* images |
| 271, 272, 273 | The last result | *w* images each |
| 274 | Those, weight | New weight, RGBA16 float |

**Finish.** Stage 256 reads the previous and the newest source, `flow`, second motion and weight. For HDR10 it writes a shared floating-point image and the PQ conversion writes the destination. For other encodings it writes the destination itself. A group covers 16×16.

Scratch images are reused as soon as their last reader has run, and the two branches of the finer levels run side by side where their sizes allow it. This does not change results.
