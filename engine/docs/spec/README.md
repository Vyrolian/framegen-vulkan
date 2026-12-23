# Renderer specification

This specification describes how the framegen-vulkan renderer works, completely enough to build it again without reading its code. It says what each part does, in which order, with which numbers, and why where that is not obvious.

The renderer is a Vulkan layer. It sits between a game and the driver, makes additional frames between the game's own ones, and shows all of them evenly spaced.

## Chapters

Read them in this order the first time.

| Chapter | Question |
| --- | --- |
| [The frame path](frame.md) | What happens to one frame, from the game's present to the output worker? |
| [Rate control](rate.md) | How fast may the game run, how many outputs does each frame get, and at which times? |
| [Waits and latency](waits.md) | Where is the game held, and for how long? |
| [Output](output.md) | When and how does each output reach the display? |
| [Making generated frames](generation.md) | How is the generator driven, and what does it compute? |
| [Swapchains](swapchain.md) | Which images does the game see, and which way do outputs take to the display? |
| [Loading and device setup](layer.md) | How does the layer enter a process, and what does it change there? |
| [Configuration and live changes](configuration.md) | Which profile applies, and what happens when it is edited? |
| [Failures and lifetime](lifetime.md) | What happens when something fails, and how does everything end? |
| [Diagnostics](diagnostics.md) | What does the renderer report? |
| [Worked examples](examples.md) | What are the exact results for given inputs? |

Settings with their defaults are listed in the [configuration reference](../CONFIGURATION-REFERENCE.md).

## The idea in one page

A game draws frame A, then frame B. The layer shows A, then one or more generated frames between A and B, then B. This has two consequences that shape the whole design.

**B has to wait.** A generated frame between A and B can only be made when B is finished, and has to be shown before B. The real frame B is therefore held back. The least possible delay with one generated frame is half the time between two game frames. Everything beyond that is a loss, so the renderer never queues more than it needs.

**The outputs have to be even.** Motion looks smooth only if each output is shown at the time that it depicts. Two outputs per frame that leave at uneven distances look worse than no generated frame at all. So one thread does nothing but show outputs on time.

From this follow the main parts:

1. **The game draws into images of the layer**, not of the display. It can go on with its next frame at once, while the last one waits for its turn. ([Swapchains](swapchain.md))
2. **The generated frames are made inside the game's present call** on the game's own queue, right after the frame they need. No semaphore between queues is needed, and the GPU starts on them at once. ([The frame path](frame.md))
3. **A separate worker shows them** on a queue of its own, so that the game's next frame cannot delay an output. ([Output](output.md))
4. **A cap keeps the game from outrunning the display.** Two outputs per frame on a 240 Hz display allow 120 game frames per second. The game is held where that costs the least latency, before it reads the input for its next frame. ([Rate control](rate.md), [waits](waits.md))
5. **If anything fails, the game's own frames continue.** ([Failures](lifetime.md))

```text
game thread      present A ──────────────── present B ──────────────── present C
                 copy, generate (0, A)      copy, generate (A, B)
game's queue     [game draws A][copy][gen]  [game draws B][copy][gen]
output worker                          … A              gen(A,B)       B
display          ────────────────────────┴───────────────┴─────────────┴───────
```

## Conventions

- All times are nanoseconds on `CLOCK_MONOTONIC`, as unsigned 64-bit numbers. Durations that can be negative are signed.
- Integer divisions truncate toward zero, unless a text says otherwise. Rates are `f64`, sample times are `f32`.
- `a ⊖ b` is `a - b`, or zero if that would be negative.
- `clamp(v, a, b)` is the nearest value to `v` from `a` to `b`. `trunc` cuts off the fraction.
- `interval` without a further word is the cap's interval, `trunc(1e9 / cap)`.
- In pseudocode, every value on the right side of `=` is the one before the step, unless it was assigned above it.
- "Remember" means state that lasts for the swapchain. A new swapchain starts without any.
- Vulkan commands and structures have their official names. Extension versions of a command follow the same rules as the core version.

## Terms

| Term | Meaning |
| --- | --- |
| Source | One frame that the game presented |
| Output | One image shown on the display: a real frame or a generated one |
| Batch | The outputs that one source brings: the generated frames between the last source and this one, then the source |
| Multiplier | Outputs per source. 2× shows one generated frame for each real one |
| Capacity | The most generated outputs that the running generator can make for one source |
| Sample | The place of a generated frame between two sources, 0 for the older and 1 for the newer |
| Slot | The time at which an output is due |
| Display time | A time given to the compositor, before which it does not show the output |
| Cap | The most sources per second. The game is held to it |
| Target rate | A wanted number of outputs per second, instead of a fixed multiplier |
| Grid | Evenly spaced times: of the outputs of a target rate, or the refreshes of a display |
| Beat | A time on the output grid at which a game's frame may start |
| Lower | Belonging to the driver or the next layer. The *lower swapchain* is the real one |
| Private | Belonging to the layer. The game does not know of it |
| Native | Passed through unchanged, without frame generation |
| Epoch | A counter of generators. It goes up when one replaces another |
| VRR | A display with variable refresh rate |

## How this text is checked

The [worked examples](examples.md) are written by the renderer's own code, and a test fails if they no longer match. On 23 December 2026 the timing rules of the chapters on rate control, waits, output and recovery were also programmed a second time from this text alone. Both programs gave the same result in all 4.5 million steps of 300 random runs. This covers the source cap, the effective cap, the lowest multiplier, both grids, the beat, the output times, the release controller, the GPU predictor, the display plan and recovery. The other rules, for example the corrections of slots, were compared with the code by reading.

The shaders are not described line by line. [Making generated frames](generation.md) defines what goes in and out of each one, and their sources define the rest.

If you change the renderer, change the chapter in the same commit, and write the examples again:

```bash
cd engine/rust
FGVK_WRITE_EXAMPLES=1 cargo test --offline --locked -p fgvk-policy --test examples
```
