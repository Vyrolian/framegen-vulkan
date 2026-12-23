# Making generated frames

This chapter defines the generator: how its work is described, recorded and synchronized, which model runs, and which passes each model has. The code is the `fgvk-backend` crate and `dispatch/src/backend`. The generator knows nothing about swapchains or pacing. It gets images, a timeline and positions in time.

What the optical flow shaders calculate is defined by their GLSL sources in `fgvk-backend/src/shaders/optical_flow`, together with the trained weights in the `.f32` files there. The [code map](../RENDERER-ARCHITECTURE.md#built-in-midpoint-motion-model) explains their methods and their proofs. This chapter defines everything around them.

## What the generator is given

| Item | Rule |
| --- | --- |
| Sources | Two images. The n-th source goes to image `n mod 2`, counted from zero |
| Destinations | `sets × capacity` images. Set `s` has the images `s·capacity` to `s·capacity + capacity - 1` |
| Format | RGBA8 UNORM for 8 bit SDR, otherwise RGBA16 float |
| Timeline | One semaphore, zero at the start, shared with the source copies |
| Queue family | Every submission names its queue, always of this family |
| Shader cache | A file path, optional |

Sources and destinations are in `GENERAL` whenever the generator's work starts, and it leaves them there. It overwrites the destinations completely.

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
               signals value + 1
submission i:  output i, signals value + 1 + i
released = value + max(1, outputs)
```

Every output has its own value, so that the worker can copy the first one while the GPU still makes the next one.

If the submission is refused, nothing was accepted. The caller then *abandons* the source: `released` counts up by one, since the copy already signalled that value, and the batch number counts up as well.

**The first source** has no partner. Its batch has to be empty. The [warm-up](lifetime.md#recovery) takes care of this.

## Phases

All command buffers are recorded once, when the generator is built. A present only submits them, so nothing can fail for lack of command memory during the game.

What a pass binds depends on the batch number: the newest source alternates between two images, and the longest history of a model has three. The recordings therefore repeat every six batches. Six is also more than the three batches that may be in flight. For each phase there is one command buffer for the source part, one for the pair part, and one for each destination, in two versions if the model treats the exact midpoint differently.

The initial commands move the generator's own images to `GENERAL`, clear those that start with a value, and run the first passes of the model for the older history entries. This makes the start look like a scene that stood still.

## The graph

A model is plain data. Tests check it without a GPU.

- An *image* has a size, a format and an origin: given by the caller, scratch, black, or cleared once and then kept between batches.
- A *pass* is one dispatch: its shader, sampled images, storage images, samplers, constants and group count, and whether it reads what it writes.
- A *step* is the list of passes that take turns by phase.
- A *batch of steps* runs together behind one barrier. No member writes an image that another one touches.
- The graph has four parts: *source* (each source, history or not), *pair* (once if there are outputs), *shared* (once for each output) and *finish* (for each output, into its destination). *Midpoint* replaces finish for the position 0.5, if the model has it.

**Barriers.** Before each batch of steps, one barrier per image of its passes: from shader write to shader read for sampled images, from read to write for storage images, and from both to both if the pass reads what it writes. All use the compute stage and stay in `GENERAL`. Each command buffer starts with a global barrier from shader write to shader read and write, which orders it after earlier batches on the queue. An output's command buffer also moves its destination from `UNDEFINED` to `GENERAL`, since the old content is not needed.

**Bindings.** One descriptor set per pass, with uniform buffers from binding 0, samplers from 16, sampled images from 32 and storage images from 48. Uniform buffers are dynamic.

**Samplers.** Linear with a transparent black border, linear with an opaque white border, linear clamped to the edge, nearest clamped to the edge.

**Constants.** Twelve 32-bit words for each output of each phase, 256 bytes apart in one mapped buffer. Slot zero holds the fixed ones.

| Word | Value |
| --- | --- |
| 4 | 2 for scRGB and HDR10, else 0 |
| 5 | 1 for scRGB and HDR10, else 0 |
| 6 | One divided by the flow scale. 1.0 for the built-in models |
| 7 | The position in time, a float |
| 8 | 0.5 |
| others | 0 |

**HDR10.** The models work in linear light. A pass converts each new source from PQ to linear, and a last pass converts the output back.

**Memory.** Images are placed in shared blocks. A new block has four times the size of the image that needs it, at least 4 MiB and at most 32 MiB. A larger image gets a block of its own size.

**Pipelines.** They are built in parallel on the calling thread and one to three helpers (a quarter of the cores), the largest shaders first. The pipeline cache is a file that all games share, `fgvk_rust_pipeline_cache.bin` in the user's cache folder. It is read once, and written to a temporary file and renamed if its size changed. A file over 64 MiB is ignored, a damaged one replaced.

## Which model runs

```text
Lossless Scaling selected                     -> the models of the user's DLL
else Sleet supported, 8 bit SDR, 2560×1440    -> Sleet, fast unless FGVK_SLEET_FAST=0
else 8 bit SDR and one output per source      -> portable with the local motion network,
                                                 unless FGVK_LOCAL_FLOW=0
else                                          -> portable
```

**Sleet is supported** on an NVIDIA device with Vulkan 1.3 and a subgroup size of 32, whose compute stage supports basic, arithmetic, shuffle and relative shuffle operations. With FP16 it also needs a cooperative matrix of 16×16×16 with 16-bit floats throughout, in subgroup scope.

"One output per source" means the generator's capacity, not the current multiplier: a generator built for more outputs keeps its model when the multiplier is lowered.

## The built-in models

Both models follow the same plan. Brightness pyramids of the two sources are compared from coarse to fine. That gives one motion for each 8×8 block. Small patches refine it to parts of a pixel. A small network or a filter then turns the patch motions into a dense field. Synthesis reads both sources along the field and blends them. The user interface is found separately, because it must stay in place while the scene moves behind it.

Motion is found once for each pair of sources, symmetrically around the middle. All outputs share it.

In the tables, *new* and *old* are the two sources, L*n* is the pyramid level *n*, and `/n` divides a size by *n* and rounds up. Pairs of names in one row run together.

### Sleet

The motion grid is 3584×1856 for a 2560×1440 source, so that all levels have whole sizes. L1 is 1792×928, L2 896×464, down to L6 at 56×29.

| Part | Pass | Reads | Writes |
| --- | --- | --- | --- |
| Source | `half_luma` | new | L1, L2, L3, colour corners (449×233), colour centres (L2 size) |
| | `down_luma3` | L3 | L4, L5, L6 |
| Pair | `coarse_wide_search` | L6 of both | Vectors of L6, one per 8×8 texels |
| | `coarse_scale` | L*n* of both, its vectors | Predictions for level *n - 1* |
| | `half_search`, at L5, L4, L3, L2 | L*n* of both, predictions, the filtered field of the previous pair | Vectors of L*n* |
| | `coarse_filter` | Vectors of L2 | Filtered field, kept for the next pair |
| | `fine_search` | L2 of new, filtered field, centres of both | Vectors, one per 8×8 texels of L1 |
| | `half_midpoint` | L1 of both, vectors | Midpoint motion |
| | `full_fit_sdr8` | L2 of both, midpoint motion, both sources | Patch motion (224×116), competing motion |
| | `aggregate_motion_trust` | L2 and L1 of both, patch motion, weights | Dense field (896×464) |
| | `choose_layer` and `hud_detect` | Centres and dense field; both sources | Scene class, camera; interface flags, cleaned sources, matte |
| | `estimate`, full model only | Corners, centres, dense field | Camera and competing motion |
| | `stroke` and `hud_infer` | Sources and dense field; sources and flags | Labels, panels, near objects; cleaned sources, matte |
| | `hud_fill` | Sources, flags, matte | Cleaned sources |
| Output | `fit_vertices` | Dense and competing motion, position | Motion at 321×181 vertices |
| | `relight` | Sources, dense and competing motion, position | Exposure and fixed marks, in the same image |
| Finish | `synth_…` | Cleaned sources, all motion, vertices | Destination |
| | `hud_restore` | Sources, flags, cleaned sources, position | Destination, interface put back |

- `coarse_scale` and `half_search` alternate, from L6 down to L2.
- The midpoint uses the synthesis shader `synth_plain_evidence`, any other position `synth_timed`.
- A generator with one output uses the `_pan` variants of `stroke`, `fit_vertices` and the midpoint synthesis. They have corrections that exist for the midpoint only. With more outputs they are left out, since a corrected midpoint would jump against its neighbours.
- The fast model uses the `_fast` variants and leaves out `estimate`.
- FP16 selects the `_fp16` variants of the searches, the networks and their weights.

### The portable model

It works at every size, colour encoding and number of outputs, on every vendor. The motion grid is twice the source size (`FGVK_FLOW_SCALE` selects 1, 2, 4 or 8). L1 to L3 round up, L4 to L6 round down, at least one texel.

| Part | Pass | Reads | Writes |
| --- | --- | --- | --- |
| Source | `half_luma`, `down_luma3` | As above | L1 to L6 |
| Pair | `coarse_wide_search`, `coarse_scale`, `half_search`, `coarse_filter` | As above, without the previous pair | Filtered field |
| | `fine_search` | L2 and sources of both, filtered field | Vectors of L1 |
| | `half_midpoint` | L1 of both, vectors | Midpoint motion |
| | `full_fit_sdr8`, or `full_fit` | L2 of both, midpoint motion | Patch motion |
| | `support` (SDR, no local network) | Patch motion, L2 of old | Guide |
| | `source_patch` (not 8 bit SDR) | L2 of both, midpoint motion | Guide |
| | `local_flow` with the local network | L2 and L1 of both, patch motion, weights | Dense field |
| | `aggregate_motion_trust`, or `aggregate_motion` | The same, guide | Dense field, competing motion |
| | `hud_work`, `hud_near`, `hud_gate`, `hud_distance_rows`, `hud_distance_cols` | Interface counters | Distance of each pixel and tile to the interface |
| Finish | `synth_plain…` or `local_evidence` | Sources, motion, guide, distances | Destination, updated interface counters |
| | `synth_hud…` or `local_hud` | The same, near distances | Destination around the interface |

- Patches are 4×4 cells of L2 apart for 8 bit SDR and 3×3 for the other encodings, whose guide was made for more overlap.
- The interface counters count for each pixel how long it stood still. Only the first output of a set updates them.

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

The shader that writes the output gets an explicit storage format, which avoids an optional device feature. On RADV with FP16 quality shaders, five stages with four outputs are split into two pipelines, which that compiler handles faster.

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

**Finish.** Stage 256 reads the previous and the newest source, `flow`, second motion and weight, and writes the destination. A group covers 16×16.

Scratch images are reused as soon as their last reader has run, and the two branches of the finer levels run side by side where their sizes allow it. This does not change results.
