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
- A *pass* is one dispatch: its shader, sampled images, storage images, samplers, constants and group count, and whether it reads what it writes. Instead of a fixed group count it can name one that an earlier pass writes on the GPU. A count of zero starts nothing.
- A *step* is the list of passes that take turns by phase.
- A *batch of steps* runs together behind one barrier. No member writes an image that another one touches.
- The graph has four parts: *source* (each source, history or not), *pair* (once if there are outputs), *shared* (once for each output) and *finish* (for each output, into its destination). *Midpoint* replaces finish for the position 0.5, if the model has it.

**Barriers.** Before each batch of steps, one barrier per image of its passes: from shader write to shader read for sampled images, from read to write for storage images, and from both to both if the pass reads what it writes. All use the compute stage and stay in `GENERAL`. A pass with a group count from the GPU also waits for that write, from shader write to indirect command read, and the pass that writes the counts waits until the last batch has read them. Each command buffer starts with a global barrier from shader write to shader read and write, which orders it after earlier batches on the queue. An output's command buffer also moves its destination from `UNDEFINED` to `GENERAL`, since the old content is not needed.

**Bindings.** One descriptor set per pass, with uniform buffers from binding 0, samplers from 16, sampled images from 32, storage images from 48 and read-only storage buffers from 64. Buffers are dynamic. Constants and weights share one mapped buffer, in device-local memory if the device has such memory that the host can write. Shaders read weights all the time, and from host memory every read that misses a cache would cross the bus.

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
else Sleet supported, 8 bit SDR, 2560×1440    -> Sleet, fast unless FGVK_SLEET_FAST=0,
                                                 with the seed network if flow_network
else 8 bit SDR and one output per source      -> portable with the local motion network,
                                                 unless FGVK_LOCAL_FLOW=0
else                                          -> portable
```

**Sleet is supported** on a device of any vendor with Vulkan 1.3 whose compute stage supports basic, arithmetic, shuffle and relative shuffle operations in subgroups of 32. The shaders count on exactly 32 invocations:

| Subgroup sizes of the device | What Sleet does |
| --- | --- |
| Only 32, as on NVIDIA | Nothing more is needed |
| A range that contains 32, as on AMD (32 to 64) | Enables `subgroupSizeControl` when the game creates its device, and creates each of its pipelines with a required subgroup size of 32. The device must allow this for compute and at least 8 subgroups in a workgroup |
| Any other | Not supported |

The 16-bit variants also need cooperative matrices of 16×16×16 with 16-bit floats throughout, in subgroup scope, and the Vulkan memory model with device scope. On a device without them Sleet runs in full precision even if the profile allows FP16.

"One output per source" means the generator's capacity, not the current multiplier: a generator built for more outputs keeps its model when the multiplier is lowered.

## The built-in models

Both models follow the same plan. Brightness pyramids of the two sources are compared from coarse to fine. That gives one motion for each 8×8 block. Small patches refine it to parts of a pixel. A small network or a filter then turns the patch motions into a dense field. Synthesis reads both sources along the field and blends them. The user interface is found separately, because it must stay in place while the scene moves behind it.

Motion is found once for each pair of sources, symmetrically around the middle. All outputs share it.

In the tables, *new* and *old* are the two sources, L*n* is the pyramid level *n*, and `/n` divides a size by *n* and rounds up. Pairs of names in one row run together.

### Sleet

The motion grid is 3584×1856 for a 2560×1440 source, so that all levels have whole sizes. L1 is 1792×928, L2 896×464, down to L6 at 56×29.

There are two variants. The default one finds the motion with a tile search from L6 down to L2. With `flow_network = true` a trained network looks at the whole picture first, and two levels of the search are enough. It follows fast turns better, costs more, and can add damage of its own. The variants share all other steps. This table is the default one, and [the network variant](#the-network-variant) lists what differs.

| Part | Pass | Reads | Writes |
| --- | --- | --- | --- |
| Source | `half_luma` | new | L1, L2, L3, colour corners (449×233), colour centres (L2 size) |
| | `hud_count`, together with `half_luma` | Source count | Source count plus one |
| | `down_luma3` | L3 | L4, L5, L6 |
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
| Finish | `synth_…` | Cleaned sources, all motion, vertices | Destination |
| | `hud_restore` | Sources, flags, cleaned sources, position | Destination, interface put back |

- `coarse_scale` and `half_search` alternate, from L6 down to L2. They are described [below](#the-tile-search).
- The coarse levels are small and each waits for the one before, so they leave much of the GPU unused. The passes that need no motion run beside them. They must keep their own order, and no pass may write an image that another pass beside it touches.
- `compare_structure` compares the fine contrast of the sources in 128×72 patches, 32 for each group. `choose_layer` is a single group. It would spend most of its time on these reads, so it only adds up the 288 results, and only if the scene needs them.
- `choose_layer_measured` also decides whether the pair can be drawn at all. When it cannot, every generated frame repeats the real frame nearest in time. A torn picture is worse than a repeated one.
- The cleaned sources are full copies of both sources that differ only in the 32×32 tiles with bit 4 in the interface flags. They belong to the source slots and stay from pair to pair. `hud_detect_kept` always copies the newer source. The older one has its copy from the last pair, so it only gets the original back in the tiles that the flags of the last pair still mark. If the source count is not one, the older source took no part in the last pair and is copied as a whole. The count starts at one, so the first pair copies both.
- The full model uses the synthesis shader `synth_plain_evidence` for the midpoint and `synth_timed` for any other position.
- The fast model draws the same picture with up to three variants of that shader, one after the other. All branches of a shader share one set of registers, so the rare ones made the usual picture almost twice as expensive. Each variant contains only what its own workgroups of 64×16 pixels need, and leaves the others alone:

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

#### Between moving and not moving

Where the motion is doubtful, the pixel may be nearer to the truth if nothing moves. The fast synthesis mixes the moving picture with the plain average of both sources at the same place. *Error* is the mean colour difference between the two moved samples, weighted like the samples themselves, and *still* is the difference between the two unmoved ones, both from 0 to 1. The unmoved share is `max(0, error - still)` divided by the difference between the two results, and at most 0.65. Bright or strongly coloured strokes that are the same in both sources can raise the share up to one, so thin letters stay whole. For a position other than the middle the share shrinks with the distance from it, down to zero at either source.

#### The network variant

| Part | Pass | In place of | Difference |
| --- | --- | --- | --- |
| Source | `seed_first`, `seed_residual_fine` | | From the colour centres to the fine features of the source. `down_luma3` runs together with `seed_first` |
| | `seed_coarse`, `seed_residual1`, `seed_key` | | From the fine features to the coarse features and keys of the source |
| Pair | `seed_match`, `seed_mix`, `seed_residual1` to `8`, `seed_correct`, `seed_refine`, two times `seed_residual_fine`, `seed_answer` | | From the features and keys of both, the expected motion of the previous pair and the weights to the *expected motion* and its error for each tile of L2 (112×58) |
| | `brightness`, `tile_search_start` at L3 | `coarse_wide_search`, `coarse_scale` and `half_search` down to L3 | Also reads the expected motion |
| | `tile_search` at L2 | `half_search` | Also reads the expected motion |
| | `fine_search_seed` | `fine_search` | Also reads the expected motion |
| | `half_midpoint_follow`, `full_fit_follow_sdr8` | `half_midpoint`, `full_fit_sdr8` | Do not search |
| | `choose_layer_network` | `choose_layer_measured` | Also reads the expected motion, and finds out if the network is lost |
| Output | `fit_vertices_seed_fast_pan` | `fit_vertices_fast_pan` | Fast model with one output. Also reads the expected motion |
| Finish | `synth_…_margin` | `synth_…` | Fast model. Asks for a clear gain before it mixes in the unmoved picture |

`hud_detect_kept`, `compare_structure`, `hud_infer`, `hud_fill_kept` and `brightness` run beside the first five passes of the network, from `seed_match` to `seed_residual4`, in this order.

`choose_layer_network` has one more reason to repeat a real frame, a lost network: it looks at every second column and row of the network's cells, shifted by one column on every other row it looks at, 56×29 samples. A sample is lost if the logarithm of its expected error is above 1, an error of about 2.7 cells, because `tile_search` looks only about one cell far and would find something that merely looks alike. The pair is lost if more than three quarters of the samples are. As with the other reasons, this counts only if the pair is not a fade and more than 1.8 % of the picture changed strongly.

The fast synthesis takes the unmoved share as `max(0, error - still - 0.03)`, with the names from [below](#between-moving-and-not-moving). The 0.03 is about 8 of 255 levels. Without it noise and small changes of light can lay a faint double picture over moving surfaces.

##### The seed network

It answers where each part of the new source was in the old one. A tile search only sees what lies in its window, so it loses a camera that turns quickly. The network compares learned features of the *whole* picture instead, so its reach has no limit.

Sizes and layout:

- The *fine* grid has 112×58 cells, exactly the 8×8-texel tiles of L2. The *coarse* grid has 56×29. One fine cell is 22.86×24.83 source pixels.
- Fine features have 32 channels, coarse ones 64, keys 48. Four channels share a texel of an RGBA16F image, and the groups of four lie side by side, so 32 channels at 112×58 are an image of 896×58.
- Outside the grid everything is zero. `relu(x)` is `max(x, 0)`. A *residual layer* with reach *k* is `x + relu(conv3×3(x))`, whose taps are *k* cells apart.
- Weights are 16-bit floats in `sleet/seed.f16`: a text line `name count` for each table, an empty line, then all tables in that order. `first`, `coarse`, `mix`, `refine` and the residual layers store for each input channel a row of outputs, then the biases. Taps count as more input channels, one tap after the other. Rows of zeros fill the inputs of `mix` and `refine` up to a multiple of 16, and `first` has a zero row after the three colours of each tap. `key`, `correct` and `answer` store 4×4 matrices, column by column, for each input group all output groups, then the biases.

For each source, once:

| Step | Weights | Calculation |
| --- | --- | --- |
| 1 | `first` | Average the 896×464 colour centres to 448×232, subtract 0.45. A 4×4 convolution with stride 4, then relu |
| 2 | `fine` | Residual layer, reach 1. The *fine features* |
| 3 | `coarse` | A 2×2 convolution with stride 2, then relu |
| 4 | `body` | Residual layer, reach 1. The *coarse features* |
| 5 | `key` | A 1×1 convolution to 48 channels, scaled to length one. The *keys* |

For each pair, for every coarse cell of the new source:

| Step | Weights | Calculation |
| --- | --- | --- |
| 6 | `sharpness` | The dot product of its key with the keys of all 1,624 old cells. The likelihood of a cell is `exp(sharpness × product)`. Take the best cell and the 5×5 cells around it. The motion is the mean position of those 25, weighted by likelihood, minus the own position. The *mass* is their share of the likelihood of all cells |
| 7 | `mix` | A 1×1 convolution to 64 channels, then relu. Inputs: coarse features, own key, old key at the end of the motion (bilinear), motion / 16, mass, product with the old cell at the same place, best product, own position from -0.5 to 0.5, and four values of the previous pair: its motion / 16, `exp(-e)` with its error *e* limited to -4 to 5, and the product with the old key at the end of that motion |
| 8 | `spread0` to `3` | Residual layers with reach 1, 2, 4 and 8. They carry motion from places with a clear match to those without |
| 9 | `correct` | One 1×1 convolution to 32 channels for the fine grid, and one to a correction. The motion grows by 8 times the correction |

For every fine cell, with the values of its coarse cell and twice its motion:

| Step | Weights | Calculation |
| --- | --- | --- |
| 10 | `refine` | A 1×1 convolution to 32 channels, then relu. Inputs: new fine features, old fine features at the end of the motion (bilinear), the 32 channels of step 9, motion / 32, cosine between the two features, parity of x and y minus 0.5 |
| 11 | `refine1`, `refine2` | Residual layers, reach 1 |
| 12 | `answer` | A 1×1 convolution to three values. The motion grows by 4 times the first two. The third is the natural logarithm of the expected error in cells |

The result is the motion from the new to the old source in source pixels, and that logarithm. The fourth channel is one.

The image with the result stays for the next pair, which reads it in step 7 before it writes its own. The values of the previous pair are the mean of the four fine cells of the coarse cell, with the motion in coarse cells. They are multiplied by the fourth channel. The image starts out cleared, so all four values are zero for the first pair. A turn usually lasts for several pairs, so the last answer says where to look when the picture itself is unclear. It is only one more input: the network learned with wrong and missing past answers too, and follows the picture when they disagree.

With FP16 the matching, the residual layers, `first`, `coarse`, `mix` and `refine` multiply 16×16 cooperative matrices. In all of these layers a workgroup takes 32 cells and stages all their inputs in shared memory. Each of its subgroups calculates 16 output channels for all 32 cells, so every input and every weight is loaded once for them: two subgroups on the fine grid, four on the coarse one. In the last workgroup, invocations without a cell repeat the last cell and write nothing. Without FP16, and in `correct`, one subgroup calculates one group of output channels for 8×4 cells, so all its invocations read the same weights. `key` and `answer` calculate all channels of a cell in one invocation.

The order of the additions decides how 16-bit sums are rounded. In calm scenes that changes almost nothing. In very fast turns a different rounding can lead to another vector where the match is unclear, and the next pair builds on it, so two correct implementations may show different pictures there.

##### Its search

It finds the exact shift at L3 and then at L2, with `tile_search` in place of `half_search`. For a tile, *up* is 2 at L3 and 1 at L2.

1. `brightness` finds the change of brightness as `coarse_wide_search` does.
2. Every search scores 8×8 shifts around a start, from -4 to 3. The cost of a shift is the sum of absolute differences over 32 texels of the tile (a checkerboard of 2×2 blocks). If the brightness changed, it is 64 times the root of the mean square after fitting one more offset.
3. Every cost grows by `floor(32 × ln(1 + distance / doubt))`. *Distance* is from the shift to the expected motion, in texels of the level. *Doubt* is the expected error, `max(1, exp(min(e, 5)) × 8 / up)`. So a shift that the network does not expect needs a clearly better match, and the more so the surer the network is. Smaller shifts from the start, then row order, break ties.
4. Starts, each used only if it lowers the cost and if no earlier one reached zero:
   - the expected motion at L3, the prediction at L2,
   - zero, if the first start is more than 3 away from it,
   - the vector among the eight neighbours that differs most from the own one, if by more than 3,
   - the expected motion, if the result is more than 1 away from it.
5. While the cost is above 48, more starts follow. Each must lower the cost by more than an eighth:
   - the filtered field of the previous pair at the place that the tile came from, then at its own place,
   - only at L2, the predictions of the tiles three to the left and right and two above and below.

`coarse_scale` turns the vectors of L3 into predictions for L2 as above.

`fine_search` uses the expected motion once more. It splits every tile into 2×2 blocks, and each block chooses between the vectors of the 3×3 tiles around it. The cost is the sum of the absolute colour differences (from 0 to 1) over 8 samples of three channels, once from the new source and once from the old one. So few samples match somewhere by chance. Two rules keep a block from leaving its tile without a reason:

- Every candidate costs `48/255 × ln(1 + distance / doubt)` more, with *distance* and *doubt* as above at L2.
- The cost of the vector of its own tile, also when a neighbour has the same one, counts half.

##### Its way to the middle

`half_midpoint_follow` looks for the block with `v(p - v) = v` for longer. It starts with `v = v(p)` and repeats `next = v(p - v)` four times. The *miss* is the distance from `next` to `v`, so zero is a perfect solution. It keeps the `next` with the smallest miss, the first of equal ones. The start matters where a character covers the background, because both pass the same place in the middle. A character that the camera follows hardly moves, so starting at the place itself finds it. Other starts find the background more often. They give better motion scores but cut holes into the character.

Then one step of least squares over 3×3 samples, at most one texel per axis, gives parts of a texel. `full_fit_follow_sdr8` takes the vector for each 4×4 texels of L2, halves it for the coarser grid and takes two more such steps over 4×4 samples. Neither pass searches. The start is usually right, and a search that compares few brightness values led away from it more often than closer.

##### Strips at the edge

A camera turn uncovers a strip at one edge of the picture that only one source shows. `fit_vertices` in the fast model with one output extends the camera's motion into it and copies from that source alone. The copy must not contain a followed character, who would appear a second time. So the vertex keeps its own motion if the source shows *something else* at the place to copy from, or one cell to any side of it. *Strange* is the distance between the camera's motion and the expected motion, divided by one cell times `max(1, exp(min(e, 5)))`.

- In the new source, something else is there if the expected motion of that cell is stranger than 2.
- In the old source, follow the place to the new one: `from = place`, then three times `from = place - expected(from)`. Something else is there if the motion from `from` to the place is less strange than 1 for the cell at `from`, but the camera's motion is stranger than 2 for it.

### The portable model

It works at every size, colour encoding and number of outputs, on every vendor. The motion grid is twice the source size (`FGVK_FLOW_SCALE` selects 1, 2, 4 or 8). L1 to L3 round up, L4 to L6 round down, at least one texel.

| Part | Pass | Reads | Writes |
| --- | --- | --- | --- |
| Source | `half_luma`, `down_luma3` | As above | L1 to L6 |
| Pair | `coarse_wide_search` | L6 of both | Vectors of L6, one per 8×8 texels |
| | `coarse_scale` and `half_search` in turn, from L6 down to L2 | L*n* of both, vectors of the level above | Vectors of L*n* |
| | `coarse_filter` | Vectors of L2 | Filtered field |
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
