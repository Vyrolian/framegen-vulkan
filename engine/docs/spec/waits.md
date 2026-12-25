# Waits and latency

A cap has to hold the game somewhere. This chapter defines where, for how long, and which waits of the game the layer touches. The code is `dispatch/src/release.rs`, `layer/swapchain/reflex.rs`, `layer/swapchain/ids.rs` and `fgvk_policy::{holder, latency, beat}`.

## Why the present call is the wrong place for most games

Without a layer, a D3D12 game's present returns at once and the game then waits for its frame latency object, which vkd3d-proton implements with a timeline semaphore or a present ID. Input is sampled after that wait. If the layer holds the present call instead, the game's queue thread stalls, and every later submission of the game stalls with it: input is sampled, and then waits behind the cap.

So the cap moves to the wait that starts the next frame. The present only registers what that wait will look like.

A native game without such a wait is the exception. Nothing tells the layer when it starts a frame, and it may read its input right after the present returns. The end of the present is then the last moment at which a wait does not make that input older, see [games that wait on nothing](#when-the-game-is-held-by-its-own-wait).

## Who holds the game

Exactly one place holds a game. With two, a frame would wait with its input already read. With none, frames queue up at a full GPU. `Holder::find` decides it once per present, and the first row that applies wins:

| Holder | When | Where the game waits | Release controller |
| --- | --- | --- | --- |
| `Driver` | Low latency mode is on and the game is [sleeping](#reflex-limiter) | In its Reflex sleep, held by the driver | off |
| `Beat` | A [beat](#the-beat-of-a-target-rate) held the start of this frame | In its Reflex sleep, held by the layer | off |
| `Wait` | The game's token is [active](#when-the-game-is-held-by-its-own-wait) | In its own wait, held by the layer | on |
| `Present` | None of these | At the end of its present, or in the present until the cap's deadline | on |

Only `Present` makes the present itself wait for the deadline. The release controller also needs a cap and active generation.

## Tokens

A token connects a present with the game's later wait. It has a kind, a key (the semaphore or swapchain handle), a value, a deadline, a GPU hold and the owning swapchain. There are three kinds:

| Kind | Registered when | Matched by |
| --- | --- | --- |
| Present ID | At the end of a present whose ID the game may wait for | A successful `vkWaitForPresentKHR` or `vkWaitForPresent2KHR` for that ID or a higher one |
| Semaphore | By the first `vkQueueSubmit2` after a present, on the same thread and queue, if it is one batch without commands, waits or fence and with exactly one timeline signal | A successful `vkWaitSemaphores` for that semaphore and at least that value |
| Last submission | At the start of a present, from the timeline value that the thread's last submission on this queue signals | As above. Used only while the game has never used one of the other two, and only if the release controller is on |

Each thread remembers the last timeline signal for up to four queues. A present takes and clears the mark of its queue, so a mark never belongs to an earlier frame.

All tokens of the process live in one list under a mutex, with an atomic count so that a wait without tokens takes no lock.

**Registering.** Drop tokens of the same kind and key with an equal or higher value (the handle was reused), and all older than 1 s. If the owner already has six outstanding tokens, the game stopped waiting on them: set its run to zero and drop its oldest one. The list holds at most 32 tokens, and the oldest one makes room.

**Matching.** After the game's wait succeeded in the driver, look at all matching tokens and take the latest release point:

```text
point = min(max(deadline, hold), now + 250 ms)
```

If the point lies after the end of the game's own timeout, keep the tokens, sleep until the timeout and return `VK_TIMEOUT`. Otherwise remove all matching tokens, add one to the owner's run for each, sleep until the point, note the time of return and give the game the driver's result. A timeout of an hour or more counts as endless. A `vkWaitSemaphores` for any of several semaphores proves nothing about each of them and is never held.

## When the game is held by its own wait

A swapchain's token owner is **active** if the game has consumed at least two tokens since it last stopped waiting, and at most six are outstanding. Then the present does not wait for the cap deadline, see [step 8](frame.md#reserve-a-source).

**Games that wait on nothing** are held at the end of `vkQueuePresentKHR`. The present sets a release point for them, one interval before the next release, and the GPU hold. As its last step it sleeps until:

```text
min(max(point, hold), now + 250 ms)
```

It then notes the time of return for the [GPU predictor](#gpu-predictor) and clears the point. This applies only while the release controller is on and as long as the game has never consumed a token.

The place matters. Many native games present, read their input, and only then acquire the next image. A wait in the acquire would hold a frame whose input has already been read, and that input would be older by the whole wait. A game that acquires first and reads its input afterwards gets the same latency from both places.

The price is that a stall of the game's CPU shows more. A game that is held in the acquire has already prepared its next frame, and that reserve hides a part of the stall. It is the same trade as with NVIDIA Reflex, and Smooth Motion waits at this place too.

If a present ends early with an error, the point stays set, and the next blocking acquire waits for it in the same way. `FGVK_HOLD=acquire` turns off the wait in the present, so that all of these games are held in `vkAcquireNextImageKHR`.

## Release controller

A game that is released exactly at its deadline renders ahead of the display and queues up frames. `Release` moves the release point later, until presents arrive just before their deadline. It never moves the deadline itself.

`lead` is the deadline minus the arrival, negative for a late present. Call it once per present while `delayed` is true, otherwise reset it:

```text
lead   = max(lead, -3 * interval)
change += (min(|lead - previous lead|, interval) - change) / 16      not for the first one
margin = 1 ms + 3 * change
delay  = clamp(delay + (lead - margin) / 8, 0, 3 * interval)
release = deadline + delay
```

All signed. A larger gain than 1/8 oscillates with a queue of three frames.

## GPU predictor

If the GPU is the limit, the game should arrive when the GPU gets free, not when the cap allows it. `Predictor` estimates that moment from the end of each batch. It is created with the first capped frame and dropped when the controller is off.

The output worker reports when a batch finished: when its wait for the generated images had to block, the return of that wait is the end of the batch. State: `period` (starts at the cap interval), `gpu_dev`, `cpu`, `cpu_dev`, `bias` (all start at zero), the last batch end, and the last eight arrivals.

`frame = max(period, interval)` is how long a frame really takes. At the GPU's limit that is longer than the cap's interval.

`bound(v) = clamp(v, 1 ms, 3 * frame)`, with the period before the change

**A batch end** of source `n` at time `end`, newer than the last one `(m, at)`:

```text
sample = bound((end - at) / (n - m))
if the arrival of source n is known and not after at:        only a saturated GPU shows its period
    gpu_dev += (|sample - period| - gpu_dev) / 16
    period   = bound(period + (sample - period) / 8)
remember (n, end)
if the arrival of source n + 1 is known: resolve it
```

**An arrival** of source `n` at time `at`, where the game was released at `released` since the arrival before, and the driver blocked its submissions for `blocked`:

```text
at       = max(at - blocked, 0)
sample   = max(at - released, 0)
cpu_dev += (|sample - cpu| - cpu_dev) / 16
cpu     += (sample - cpu) / 8
remember at as the arrival, and whether a prediction had released it
if the last batch end is source n - 1: resolve it
```

**Resolving** compares a batch end with the arrival after it, only if a prediction released that frame:

```text
bias = clamp(bias + (end - arrival - gpu_dev) / 8, -3 * interval, 3 * frame)
```

`blocked` is the time that the presenting thread spent inside the driver's `vkQueueSubmit2` for the presenting queue since its last present there, at most the time since the arrival before. A driver whose queue is full blocks a submission until the GPU gets further. Such a frame was ready early and only looks late. If the time counted as lateness, `bias` would release the game earlier for every such frame, which fills the queue even more: the delay then grows and does not come back while the load lasts. With room in the queue a submission takes a small part of a millisecond and changes next to nothing. `cpu` leaves the time out too, because it would otherwise grow with every blocked frame. The latest release can lie inside the blocked time, and the sample is then zero. Games that submit with the old `vkQueueSubmit`, or from another thread than the one that presents, have `blocked = 0`.

A game does not always wait for its latest present. Cyberpunk 2077 without Reflex waits for one that is two presents older. The hold of that present then decides when a frame two later arrives, and the bias settles at two frames more. So its upper limit has to follow the real length of a frame, not the cap: with a cap of 120, three intervals are 25 ms, less than two frames below 80 FPS. The game would be released too early, and frames would queue up.

**The hold** for the next source `n`, given the last batch end `(m, end)`, if `m + 4 >= n`:

```text
hold = end + max(n - (m + 1), 0) * period - cpu - 2 * cpu_dev + bias
```

A hold only ever moves the release later than the deadline. The arrival and the return time must bracket: a return is used only if it lies after the previous arrival and not after this one.

## Reflex limiter

With NVIDIA Reflex the driver itself holds the game, before it samples input. The layer uses that instead of its own controller.

- It keeps the game's last `vkSetLatencySleepModeNV` request per managed swapchain. Low latency mode and boost are always the game's own. With low latency mode on, generation active and a cap `c`, the minimum interval becomes `max(requested, ceil(1e6 / c))` µs. Otherwise it is the requested one.
- Once per present, if the resulting interval differs from the last one that the driver accepted, send it. A null request turns the mode off and forgets the request.
- NVIDIA's driver keeps the mode when a swapchain is replaced, also if the game destroys the old one first and never names it. A game may therefore set the mode only once. The layer keeps the last mode that the game set on any swapchain of the device. Before the first `vkLatencySleepNV` on a swapchain where the game has not set a mode itself, the layer applies that last mode there, as if the game had requested it. A game that never sleeps, or that turned the mode off, gets nothing new.
- `observe` returns whether low latency mode is on.
- The game is **sleeping** if it called `vkLatencySleepNV` successfully at most six presents ago. With low latency mode on, the driver then holds it to the cap, and its present does not hold it as well, see [step 8](frame.md#reserve-a-source). Otherwise a game that starts its next frame on another thread would read its input, and then wait up to a whole interval behind the present call. While it sleeps, neither the release controller nor the predictor runs. The mode alone is not enough: a game that never sleeps, or that stopped, is held by nobody else. Path of Exile 2 does this while its window has no focus: it leaves the mode on and no longer calls the sleep. Then the release controller and the predictor take over within seven presents, and hand back with the next sleep.
- The private presentation queue is marked with `vkQueueNotifyOutOfBandNV` as an out-of-band present queue when the device is created. Without this the driver counts the layer's submissions as the game's work, and its sleep shrinks to nothing at the GPU's limit. `FGVK_REFLEX_OUT_OF_BAND=off` leaves it out.
- The game's latency markers pass through unchanged. The layer reads them to learn which frame a present belongs to: the ID of an open out-of-band present marker pair, or else of the latest `PRESENT_START`, which is used once.

## The beat of a target rate

With a target rate and the Reflex sleep call, frames start on the grid of the outputs. The mode itself may be off: the game only has to call `vkLatencySleepNV`.

1. After a successful `vkLatencySleepNV`, remember its semaphore and value for the swapchain.
2. When a `vkWaitSemaphores` covers that value, ask [`Beat::start`](rate.md#the-beat) when the frame has to start, and sleep until then, but not past the game's own timeout. The frame is marked as held if a beat is running.
3. When the game then sets its `SIMULATION_START` marker, store the present ID with the current time, in a ring of 16 frames.
4. The present of that ID finds its start there. This is the `started` time of [the frame path](frame.md#reserve-a-source).

If the target rate ends, or the outputs are no longer planned, the beat stops and forgets all of this.

## Present IDs

The game's present returns before the worker has presented anything. A wait for its present ID must not reach the driver before the driver knows the ID. Per swapchain the layer keeps:

| Value | Meaning |
| --- | --- |
| `accepted` | Highest ID handed to the worker |
| `driver` | Highest ID that a lower present carried |
| `settled` | Highest ID the worker is done with |
| `failure` | The first error of the worker |

A wait for `id` with a timeout does, in this order, until one applies:

1. `id <= driver`, or `id > accepted`: the driver answers, with the time that is left. An ID the layer never saw belongs to a later present, and the driver times out on it.
2. `id <= settled`: success. The frame was replaced before any present.
3. A failure is recorded: return it.
4. The timeout has passed: `VK_TIMEOUT`.
5. Sleep until a value changes or the timeout ends.

On the DMA-BUF route the driver sees no presents, and the layer completes the wait from the compositor's feedback.

The ID travels with the **first** output of a batch, not with the real frame. A game may wait for this frame to be shown before it starts the next one, as D3D12 games do with VSync. The real output is held back for even motion, so a wait for that one would slow the game, which lengthens the hold again.

## Commands that share the swapchain

Vulkan forbids any other command on a swapchain while a present or an acquire on it runs. The game cannot know that the worker is inside such a call. One lock per lower swapchain keeps them apart:

- The worker holds it for each lower acquire and each lower present, and takes it last, inside the private queue lock. It polls the acquire without a timeout, so the lock is never held for long.
- The layer takes it for the game's calls of `vkSetHdrMetadataEXT`, `vkSetLatencyMarkerNV`, `vkLatencySleepNV`, `vkSetLatencySleepModeNV`, `vkGetLatencyTimingsNV`, `vkGetSwapchainStatusKHR`, `vkGetSwapchainCounterEXT`, `vkSetLocalDimmingAMD`, the two GOOGLE display timing commands and the EXT present timing commands. They are otherwise forwarded unchanged.
- The present waits stay outside, because they block.
