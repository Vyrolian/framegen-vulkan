# Waits and latency

A cap has to hold the game somewhere. This chapter defines where, for how long, and which waits of the game the layer touches. The code is `dispatch/src/release.rs`, `hold.rs`, `feed.rs`, `layer/swapchain/reflex.rs`, `layer/swapchain/anti_lag.rs`, `layer/swapchain/ids.rs` and `fgvk_policy::{holder, latency, predictor, beat}`.

## Why the present call is the wrong place for most games

Without a layer, a D3D12 game's present returns at once and the game then waits for its frame latency object, which vkd3d-proton implements with a timeline semaphore or a present ID. Input is sampled after that wait. If the layer holds the present call instead, the game's queue thread stalls, and every later submission of the game stalls with it: input is sampled, and then waits behind the cap.

So the cap moves to the wait that starts the next frame. The present only registers what that wait will look like.

A native game without such a wait is the exception. Nothing tells the layer when it starts a frame, and it may read its input right after the present returns. The end of the present is then the last moment at which a wait does not make that input older, see [games that wait on nothing](#when-the-game-is-held-by-its-own-wait).

## Who holds the game

The rules below describe the default **Optimize game waits** setting. When `pacing_optimize_waits = 0` at startup, the only intentional source delay is the [effective cap](rate.md#the-effective-cap) at present. The layer registers no release tokens, sets no acquire or input holds, leaves Anti-Lag with the driver and neither changes the Reflex interval nor schedules a beat. The game's own waits, explicit environment overrides, presentation IDs, image readiness and queue capacity still apply. Reflex markers remain available for diagnostics.

In this mode Target FPS uses present entry and the ordinary source divisor. Auto can still measure submissions and GPU completion to decide when to change that divisor. The measured cap wait inside present supplies the removable wait for this calculation. No release prediction runs.

Exactly one place holds a game. With two, a frame would wait with its input already read. With none, frames queue up at a full GPU. `Holder::find` decides it once per present, and the first row that applies wins:

| Holder | When | Where the game waits | Release controller |
| --- | --- | --- | --- |
| `Driver` | Driver low latency mode remains active and the game is [sleeping](#reflex-limiter) | In its Reflex sleep, held by the driver | off |
| `Beat` | A [beat](#the-beat-of-a-target-rate) held the start of this frame | In its Reflex sleep or Anti-Lag input call, held by the layer | off |
| `Wait` | The game [tells when it reads its input](#games-that-tell-when-they-read-their-input), or its token is [active](#when-the-game-is-held-by-its-own-wait) | In that call or in its own wait, held by the layer | on |
| `Present` | None of these | At the end of its present, or in the present until the cap's deadline | on |

Only `Present` makes the present itself wait for the deadline. The release controller also needs a cap and active generation.

## Tokens

When the driver, the simulation beat or the input predictor owns the release, no present ID or signal may add a second delay. Matching a previously armed token during that time consumes it without activating the ordinary wait path. Time since the last Reflex sleep continues to advance on presents even when the game clears its mode request.

A token connects a present with the game's later wait. It has a kind, a key (the semaphore or swapchain handle), a value, a *point* and the owning swapchain. The point is the deadline together with the number of the present. There are three kinds:

| Kind | Registered when | Matched by |
| --- | --- | --- |
| Present ID | At the end of a present whose ID the game may wait for | A successful `vkWaitForPresentKHR` or `vkWaitForPresent2KHR` for that ID or a higher one |
| Semaphore | By the first `vkQueueSubmit2` after a present, on the same thread and queue, if it is one batch without commands, waits or fence and with exactly one timeline signal | A successful `vkWaitSemaphores` for that semaphore and at least that value |
| Last submission | At the start of a present, from the timeline value that the thread's last submission on this queue signals | As above. Used only while the game uses none of the other two, and only if the release controller is on |

Each thread remembers the last timeline signal for up to four queues. A present takes and clears the mark of its queue, so a mark never belongs to an earlier frame.

All tokens of the process live in one list under a mutex, with an atomic count so that a wait without tokens takes no lock.

**Registering.** Drop tokens of the same kind and key with an equal or higher value (the handle was reused), and all older than 1 s. If the owner already has six outstanding tokens, the game stopped waiting on them: set its run to zero, forget which kinds it used, and drop its oldest one. The list holds at most 32 tokens, and the oldest one makes room.

**Matching.** After the game's wait succeeded in the driver, look at all matching tokens and take the latest release point:

```text
release(present) = min(max(deadline, hold(present + 1)), start + 250 ms)
```

`start` is when the layer's part begins, after the game's own wait returned from the driver. `hold(n)` is what the [GPU predictor](#gpu-predictor) says at that moment about source `n`, or zero if it says nothing.

If the release lies after the end of the game's own timeout, keep the tokens, sleep until the timeout and return `VK_TIMEOUT`. Otherwise remove all matching tokens, add one to the owner's run for each, [sleep](#the-sleep) until the release of the latest one, and give the game the driver's result. A game that asks again and again with a short timeout finds the last of its waits after the release, so that wait says nothing about the hold. So a refused wait counts as a [sleep](#the-sleep) for the same reason: for the prediction if the release lay after the deadline, otherwise for the deadline. A timeout of an hour or more counts as endless. A `vkWaitSemaphores` for any of several semaphores proves nothing about each of them and is never held.

### The sleep

The prediction gets better while the game sleeps, because the GPU goes on. So the sleep listens: every batch end that the output worker reports wakes it, and it takes the release point again.

```text
slept = not
repeat:
    at = min(release(present), end of the game's timeout)
    if at <= now: stop
    slept = prediction if at > deadline, else deadline
    sleep until at, or until a batch end is reported
```

It then notes for the [predictor](#what-it-is-told): the time at which the game goes on, the prediction of that moment, and `slept`: whether the game last slept for the prediction, for the deadline, or not at all. The end of the swapchain, or a predictor that stops, wakes a sleeping game in the same way, and then only the deadline counts.

## When the game is held by its own wait

A swapchain's token owner is **active** if the game has consumed at least two tokens since it last stopped waiting, and at most six are outstanding. Then the present does not wait for the cap deadline, see [step 8](frame.md#reserve-a-source).

Before reserving a source, the producer counts presents since the last token consumed within its one-second lifetime. The seventh present without another such wait clears the run and the remembered token kinds, even if the game stopped offering tokens altogether. This can happen when a game switches from FIFO to IMMEDIATE on the same swapchain. Outstanding tokens can still be matched. Expired tokens are removed without counting towards activation.

**Games that wait on nothing** are held at the end of `vkQueuePresentKHR`. The present sets a point for them, whose deadline is one interval before the next release. As its last step it [sleeps](#the-sleep) for that point and clears it. This applies only while the release controller is on, and not to a game that has consumed a token since it last stopped waiting.

The place matters. Many native games present, read their input, and only then acquire the next image. A wait in the acquire would hold a frame whose input has already been read, and that input would be older by the whole wait. A game that acquires first and reads its input afterwards gets the same latency from both places.

The price is that a stall of the game's CPU shows more. A game that is held in the acquire has already prepared its next frame, and that reserve hides a part of the stall. It is the same trade as with NVIDIA Reflex.

If a present ends early with an error, the point stays set, and the next blocking acquire waits for it. That wait takes the release point once, when it begins, does not listen to batch ends, and does not note that it was refused if the game asks without a timeout. `FGVK_HOLD=acquire` turns off the wait in the present, so that all of these games are held in `vkAcquireNextImageKHR`.

### Games that tell when they read their input

`VK_AMD_anti_lag` lets the application call `vkAntiLagUpdateAMD` before reading input and before presenting. The input call may block. Its return time dates when the application can read input. The game may begin simulation later.

**Why the driver cannot do it.** The driver counts one frame from one `vkQueuePresentKHR` to the next. With generated frames it sees two or more for each frame of the game, takes a frame for half as long as it is or less, and lets the game go far too early.

For [diagnostics](diagnostics.md#live-readings) the layer uses a matching frame ID when available. Without IDs it queues up to 16 return times. At each game present it consumes the returns through the time of entry, retaining later returns for the next present even if they arrived before admission. Only one return in the interval, at most a second old, supplies an estimate. The number of open frames does not establish a match. Both release points must be active. This estimate never dates a source for interpolation.

With `anti_lag_target` on, the worker can use a match between INPUT and PRESENT by frame index, including zero. The swapchain remembers the last 16 outstanding input returns with their application caps. A match belongs to one present only. Duplicates, ambiguity, future returns, returns older than one second and missing markers cannot drive the [target beat](rate.md#the-beat). Turning Anti-Lag off clears the pending inputs and clock.

When a pair is available and the ordinary Target FPS grid is active, the return occupies the same place in the planner as a Reflex simulation start. The next input chooses one release slot. For an uncapped non-FIFO source with prediction enabled, the shared GPU predictor can select a later slot closer to its forecast. FIFO uses the same rebasing as Reflex. Anti-Lag has no separate simulation marker, so only the normal wake cutoff applies. Reflex headroom and marker-delay adjustments have no effect here.

When the application supplies input alone, the [target beat](rate.md#the-beat) controls only the next wake. Game present entry remains the source time. An input call reserves its slot independently of the thread submitting presents. Changing between paired and input-only calls resets the clock and pending associations.

The game's minimum interval and the chosen slot are combined into one deadline. No CPU lock is held during the sleep. Use the ordinary release calculation below when a paired call still has earlier sources open, the game cap changes, the marker mode changes or the beat is unavailable. Limits under 4 FPS exceed the bounded hold and stay with the driver.

**Who holds.** The call goes to the newest tracked swapchain of the device that has not retired. A thread can still have a reference to a retired swapchain from its last present. If none remain eligible, the driver handles the call.

| Call | The swapchain generates and the release controller is on | Otherwise |
| --- | --- | --- |
| Mode on or left to the driver, at the input stage or without a stage | The layer holds the game. The first time it tells the driver to switch its own Anti-Lag off | The driver gets the call. Its `maxFPS` is the lower of the game's and the layer's cap. A cap that is no whole number is rounded up, so that the driver never holds the game longer than the layer would |
| The same at the present stage | Pair this frame index with the corresponding input return | The driver gets the call unchanged |
| Mode off | The driver gets the call unchanged | The same |

With `FGVK_REFLEX=0` the driver always gets the mode "off", and the layer does not hold the game here.

A game that made the call since its sixth latest present **tells**. The layer then holds it nowhere else: its present does not wait for the deadline, it is not held at the end of its present or in an acquire, and none of its other waits become [tokens](#tokens).

**Which frame begins.** A game with several threads begins a frame before it has presented the one before. The layer counts these *open* frames. A call that returns adds one unless the producer has already advanced past its reserved point. A present takes one off, down to zero.

```text
release = min(max(deadline + open * interval, previous + 1 / maxFPS, hold(present + 1 + open)), start + 250 ms)
```

`deadline` is the one for the first frame after the latest present, `interval` the shortest time between two frames, and `previous` the time at which the last call returned. The game [sleeps](#the-sleep) until then. A present can wake this wait and refine the deadline for the reserved source. If the next source has advanced past the reservation, keep the original deadline and source. Disabling the release point cancels the hold.

A count that is too high comes from a frame that began and was never presented, for example in a loading screen. The game shall not wait for it more than once. So if a call has slept, and the GPU has finished everything that was presented, then the open frames are forgotten before this one is counted: they had the time of the whole sleep to arrive, and the GPU has run dry without them.

## Release controller

The [manual pacing settings](../CONFIGURATION-REFERENCE.md#manual-pacing) supply the initial margin, jitter multiplier and averaging denominators for the formulas below. A zero release response clears the controller delay without dropping the source cap. Disabling GPU prediction independently stops the predictor. Manual duration selection uses either the latest observation or the moving average, with the selected response applied to the duration and error estimates. The GPU idle target changes the margin adjustment ratio. The variation floor sets its minimum spread. Disabling game wait learning bypasses the separate search for games that wait on their own work.

A game that waits on nothing and is released exactly at its deadline presents its next frame long before the next deadline, and the frame then waits there with old input. `Release` moves the release point later, until presents arrive just before their deadline. It never moves the deadline itself. A game with its own wait does not get its frames shown at the deadline, because its batches spread over the [usual gap](rate.md#usual-gap-between-frames) from the time they are finished. For such a game the controller finds out how far its release and its present lie apart.

`lead` is the deadline minus the arrival, negative for a late present. Run the controller once per present while `delayed` is true. Reset it otherwise. Also reset it for a whole Target FPS source without exact markers when its cap divisor already uses every output the generator can provide. At 170 FPS with a 34 FPS game cap, delaying the game past its deadline would require a sixth output. The cap deadline, GPU prediction and synchronization still apply.

```text
lead   = max(lead, -3 * interval)
change += (min(|lead - previous lead|, interval) - change) / 16      not for the first one
margin = 1 ms + 3 * change
delay  = clamp(delay + (lead - margin) / 8, 0, 3 * interval)
release = deadline + delay
```

All signed. A larger gain than 1/8 oscillates with a queue of three frames.

## GPU predictor

If the GPU is the limit, a frame should start so late that its work arrives just when the GPU gets free. Earlier, the work waits in a queue and the input of the frame gets old. Later, the GPU has nothing to do and the frame rate falls. `Predictor` estimates the best moment from the end of each batch. It starts with the first present for which the release controller is on, and is forgotten when the controller is off.

Three threads share it under one mutex (`Hold`): the thread that presents reports each arrival, the output worker reports each batch end, and the thread of the game that waits asks for the hold.

### What it is told

**A batch end.** When the output worker's wait for the generated images had to block, the return of that wait is the end of the batch. While it waits for the slot of an output it [watches](output.md#watching-for-the-ends) for the ends too. This matters most at multipliers from 3 on, where the worker spends most of its time between two outputs. If it only saw the ends it had to wait for, it would miss just the short batches. The predictor would place them too late, take an idle GPU for a busy one, and hold the game longer and longer. A batch whose end nobody saw is left out.

**An arrival,** at every present on the mixed output:

| Value | Meaning |
| --- | --- |
| `ready` | When the game called present, before any wait of the layer in it, minus the time that the driver blocked the game's submissions for it |
| `first` | When the first work of this source was submitted. Without followed submissions, `ready` |
| `dry` | Latest observation of a drained presenting queue at a later submission or at hand-over, or zero |
| `after` | The time at which the game last went on after its [sleep](#the-sleep), minus the `end` of the prediction of that moment, together with the `period` that this prediction used. None if there was no prediction, the [hold](#the-hold) was for an earlier source at the prediction limit, or the game did not go on between the previous arrival and this one |
| `slept` | The strongest reason of all sleeps that ended since the previous arrival: `prediction` before `deadline` before `not`. A present that itself waited for its [deadline](frame.md#reserve-a-source) counts as a sleep for the deadline. `not` if the game did not go on in this time |

**`ready`.** The blocked time is what the presenting thread spent inside the driver's `vkQueueSubmit` and `vkQueueSubmit2` for the presenting queue since its last present there, at most the time between the last arrival and this present. A driver whose queue is full blocks a submission until the GPU gets further. Such a frame was ready early and only looks late. If the time counted as lateness, the game would be released earlier for every such frame, which fills the queue even more: the delay then grows and does not come back while the load lasts. With room in the queue a submission takes a small part of a millisecond and changes next to nothing. Games that submit from another thread than the one that presents have no blocked time. The layer's own waits, for a batch in front of this one or after a change of the cap, must not count either, for the same reason.

**`first` and `dry`** come from the `Feed` of the device. While the release controller is on, every submission of the game to the presenting queue that contains command buffers gets one more batch at its end, in the same call, for `vkQueueSubmit` and `vkQueueSubmit2` alike. The batch has no commands and no waits. It signals the next value of a timeline semaphore that belongs to the layer. A call with more than eight batches of the game is forwarded as it is, and ours follows in a second call without the fence. A failed call ends this until the next present. The first submission with work after a present sets `first`. Each later one asks the timeline for its value before it submits: if it has reached the latest value submitted, the GPU had finished everything before, and `dry` becomes the current time. The present takes both and clears them. The game's own semaphores cannot serve for this: a game may destroy one as soon as its last use finished, and need not signal any. On an RTX 4060 Laptop GPU the extra batch and the question cost 0.6 to 0.9 µs of CPU time per submission and no measurable GPU time.

A device has two such timelines, for the first two queues that present while the release controller is on. The end of a swapchain stops the extra batches, and the next present of another one turns them on again. Before the device is destroyed, the layer looks at each timeline until its last value has arrived, every 0.1 ms and at most 1000 times. The game may know from a semaphore of its last batch that its own work finished, while ours comes right after that.

If the last signal is still pending or the counter query fails, the layer waits for that queue to become idle. It destroys the timeline only after the signal, a successful drain or device loss. If the drain fails for another reason, it logs the failure and leaves the timeline for device teardown.

A frame can be handed over long after the batch before ended without any harm, because games submit most of their work earlier. In Cyberpunk 2077 the first submission comes about 5 ms before the present. The predictor uses `first` and `dry` to estimate whether the queue ran out of work.

If a token hold returned after the first submission and by present entry, check the same timeline once more before the layer submits anything. When the latest tracked submission has completed, set `dry` to present entry. A failed query or pending signal leaves the earlier observation intact. A game can submit its entire frame before waiting, leaving no further submission to detect that the queue drained. Treating the whole gap as busy GPU time would then increase the next hold and feed that delay back into the period estimate. The check neither waits nor samples presentation feedback.

```text
starved(end) = first > end or dry > end          end: when the batch of the source before finished
```

### What it learns

State: the [length of a batch](#the-length-of-a-batch), the [search](#games-that-work-on-after-their-own-wait), five offsets `usual[b]` with their `spread[b]` for `b = 0..4`, the number `between` of the one in use, `margin`, `known`, `busy` (all zero at first), `right` and `length` of the latest twelve sources (zero as well), the last batch end, and the last eight arrivals. `longest = 3 * max(period, interval)`, where `period` is the guessed length at that moment and `interval` that of the cap, with `FGVK_TARGET_GRID=1` times the multiplier. A frame at the GPU's limit takes longer than the cap's interval, and a game can wait for a present that is several frames older, as Cyberpunk 2077 does. The offsets have to reach that far. All divisions round towards zero.

**A batch end** of source `n` at time `end`, newer than the last one `(m, at)`. Nobody sees every end, and those in between count as evenly spread. If `n - m > 8`, not even the arrivals reach back that far. Then only the last two lines apply:

```text
each      = (end - at) / (n - m)
before(s) = at + (s - m - 1) * each               when the batch before source s ended
gap       = clamp(each, 1 ms, longest)
if the arrival of n is known and not starved(before(n)):
    learn the length gap                          a busy GPU shows how long a batch takes
else:                                             the gap contains time without work
    least = clamp(end - ready of n, 1 ms, longest), if known and n = m + 1, otherwise 1 ms
    bound = clamp(period, min(least, gap), gap)
    if bound != period: learn the length bound
resolve the known arrivals s = m + 2 .. n in this order, each with before(s)
remember (n, end)
if the arrival of source n + 1 is known: resolve it with end
```

After the GPU stood still, the batch took no longer than the gap, and no less than the part of it after the present. So such a gap only corrects a guess that cannot be right.

**An arrival** of source `n` is stored. If the last batch end is that of source `n - 1`, it is resolved with it.

**Resolving** compares an arrival with the `end` of the batch before it, only if `after` is known. It first goes to the [search](#games-that-work-on-after-their-own-wait). If that runs or begins with this source, nothing of the following happens:

```text
right  = clamp(clamp(after, -longest, longest) + clamp(end - ready, -longest, longest), -longest, longest)
S      = max(spread[between], 0.1 ms)
step   = S / 2
known  = min(known + 1, 16)
for b in 0..4:
    x          = right - b * (the period that after comes with)
    usual[b]   = x if known = 1
    spread[b] += (|x - usual[b]| - spread[b]) / known
    usual[b]  += (x - usual[b]) / known
if known = 16:
    best = the b with the smallest spread[b], the smallest b if several have it
    if 2 * spread[best] < spread[between]: between = best
if not starved(end):
    busy    = min(busy + 1, 120)
    margin += step / 12 * 2^(busy / 24)
else:
    busy    = 0
    if slept = prediction, here or at the arrival of the source before:
        margin -= step - step / 12
S      = max(spread[between], 0.1 ms)
needed = min over the latest twelve sources of right - between * length
margin = max(margin, needed - usual[between] - S)
margin = clamp(margin, -longest, period)
```

`right` is the offset from the predicted end with which this source would have arrived exactly at the end of the batch before. It contains what the game needs from its release to its present, for a game that waits for an older present also the frames between, and the error of the predicted end.

Nobody knows which release belongs to which source. A game that takes longer than one frame time from its start to its present has started later frames in the meantime, so `after` is then about a frame that is presented `L` sources later. In a replay of the recorded stage times of Cyberpunk 2077 that was so for 5427 of 5430 sources. If source `n` really needed the offset `X`, `right` is therefore `X + o[n + L] - o[n]`, with `o` the offset in force. Only for `L = 0` does the offset in force have no part in it. Otherwise each `usual` is an average that reacts to its own changes `L` sources later. Without noise such a loop is stable for a gain below `2 sin(π / (2 (2 L + 1)))`, for 1/16 up to `L = 24`, and does not overshoot up to `L = 5`.

If the game waits for the GPU between its release and its present, a later release does not move `ready`, and `right` rises with the offset. That ends by itself as soon as the hold decides again when the frame arrives.

For the same reason `slept` looks at more than the latest release. If a long batch comes every few frames, the source that finds the GPU idle can always be one that was held, while the release after it was not. Judged by that one alone, the margin would rise for every other source and never fall, until the GPU stands still for most of a frame.

**The batches between.** A game that prepares several frames at once goes on while the GPU still has whole frames in front of the next one. With `b` of them, the right offset is `b` batch lengths plus something that the game's own work decides. As long as the load stays the same, that is one number, and `usual[0]` alone would find it. When the load changes, the right offset moves by `b` times the change at once, and `usual[0]` follows only over some 40 frames, with that much delay too much or too little in between. No call of the game tells `b`. But only for the right `b` does what remains stay the same when the length changes, so its spread shows it. All five are learned from every source, and the release uses the one that held best. In a steady load they are equally good, so another one is taken only if it is twice as good. That threshold is not critical: anything from 1.25 to 2 times gave the same results within 1 % in the simulation.

### The length of a batch

A load that moves needs the latest length. One that only jitters from frame to frame needs an average, because the latest length is then wrong twice, by its own deviation and by that of the next batch. So both are kept, with the average error of each. All start at the cap interval, the errors at zero.

```text
learn length:
    latest_error  += (|length - latest|  - latest_error)  / 16
    average_error += (|length - average| - average_error) / 16
    latest   = length
    average += (length - average) / 16

period = latest if latest_error < average_error, otherwise average
```

The errors are those that the two would have made as a guess for this batch, so the better one is used without any assumption about the kind of load.

### Where it settles

Let `X` be the offset that a source needs at most so that the GPU does not stand still for it, and `o = usual + margin` the one used. A frame that is `o - X` too late costs the GPU that much time, a frame that is `X - o` too early waits that long. If a millisecond of idle GPU counts `W` times as much as a millisecond of waiting, the expected cost is

```text
W * E[max(o - X, 0)] + E[max(X - o, 0)]
```

Its derivative by `o` is `W * P(X < o) - P(X > o)`. It is zero where the share of sources that find the GPU idle is

```text
P(X < o) = 1 / (1 + W)
```

This holds for any continuous distribution of `X` that does not depend on `o`, so no assumption about the noise is needed, and no typical size of it. The rule for `margin` moves up by `step * p` when the GPU had work and down by `step * (1 - p)` when it stood still, with `p = 1/12`. The step is fixed before the source is looked at, so without the doubling below the average movement is zero exactly at the share `p`. That is `W = 11`. With the doubling, and sources that find the GPU idle independently of each other, it is zero at a share of 1/10.7, that is `W = 9.7`.

`W` is a choice, and the only one here. In the simulation, over 22 kinds of games with 25 kinds of loads each, against the best release that knows the whole future:

| `W` | Delay above the best | Frame rate lost | Added change between real gaps, 95 % |
| --- | --- | --- | --- |
| 4 | 1.7 ms | 0.84 % | 0.60 ms |
| 7 | 1.9 ms | 0.54 % | 0.40 ms |
| 11 | 2.1 ms | 0.39 % | 0.29 ms |
| 19 | 2.3 ms | 0.27 % | 0.19 ms |

A GPU that stands still costs more than the time: the gap before that frame grows and the one after it shrinks, so it is visible as unevenness. `W = 11` halves both against `W = 4` for half a millisecond of delay.

**Limits of the margin.** Only one source in twelve should need a release earlier than the one in use. So the release does not have to be earlier than what the latest twelve sources needed, that is the smallest of their `right - b * length`. One `S` in reserve keeps this limit away from the ordinary movement of the margin. A lower margin is left over from a load that is gone: without the limit a stretch of twelve frames in which the game itself was too slow kept the delay up for about 100 frames, with it for about 20 in most kinds of games and for up to 50 in those that start their frames far ahead or wait for the GPU themselves. The outer limits are `-longest` and `period`, and they come last, because after a very large jump the first limit can lie above `period`. The floor for `S` keeps the margin moving when all sources arrive alike.

**Rising faster.** Some games wait for the GPU themselves between their release and their hand-over. They arrive at the same moment with any release that is early enough, so `right` says that every one of them was right, and nothing pulls a release that is much too early back. Only the margin moves, and its ordinary step upwards is a small part of the spread. So the step doubles after every 24 sources in a row that did not find the GPU idle, up to 32 times, and one that did sets it back. While the margin is right, only one row in eight gets as long as 24, `(11/12)^24`. In the simulation of such a game the delay came back within about 50 frames after a slow stretch, before it had not after 100. In all other games the doubling costs 0.02 % of the frame rate and saves 0.03 ms.

Over `N` held sources in a row with the same `step`, away from the limits and without a row of 24 that did not find the GPU idle, the margin moves by exactly `step * (p * N - idle)`, where `idle` counts the sources that found the GPU idle. The margin stays within a range of `R <= longest + period`, so

```text
|idle / N - p| <= R / (step * N)
```

That bound needs no assumption about the load, but it needs a constant step. If the load repeats in a pattern that changes the spread with it, the share can settle elsewhere. When the game goes on later than the hold for reasons of its own, an earlier release would not have helped, so such a source moves the margin down only if the source before it was held. It can move it up until the hold is what decides again.

### Games that work on after their own wait

Some games wait for the GPU themselves and then still have work to do before they hand the frame over. The GPU stands still during that work, in every frame and with every release that is early enough. `starved` then says nothing about the release, but the rule for the margin takes it for a release that was too late and moves it earlier, until it no longer holds the game at all. An example, with a batch that ends at 20 ms, 10 ms of work before the wait and 1 ms after it:

| Release | Wait of the game | Hand-over | Input is old by |
| --- | --- | --- | --- |
| 0 ms | 10 to 20 ms | 21 ms | 21 ms |
| 5 ms | 15 to 20 ms | 21 ms | 16 ms |
| 10 ms | none | 21 ms | 11 ms |
| 12 ms | none | 23 ms | 11 ms, and the GPU loses 2 ms |

The right release is the latest one that does not make the hand-over later. No single source shows it, because the hand-over looks the same for all earlier ones. So the search tries.

**When it begins.** `late = max(first, dry) - end` says how long the GPU had nothing to do. A source counts if `late > 0` and `slept` is `not` for it and for the source before it: nobody released it too late, so an earlier release cannot help. A source that slept for the deadline does not count, because a GPU that waits for the cap is meant to be idle. Three averages over the sources that slept for nothing while no search runs tell what the game does by itself: `natural` of `clamp(after, -longest, longest) - between * length`, `natural lateness` of `clamp(late, 0, longest)`, and `natural gap` of `clamp(end - end of the source of them before, 0, longest)`, with 0 as the first end before. Source number `k` of them moves all three by `1 / min(k, 8)` of the way, so that the first ones count alike and little is left of an older load after a change. The search begins with a source if all of this is true:

- 32 of the latest 64 sources counted. While a hold decides about the release this does not happen, and a game that starts in time by itself is not late.
- `known = 16`.
- `2 * natural lateness < natural gap`. A GPU that stands still for longer than it works is not the limit. The [length of a batch](#the-length-of-a-batch) cannot tell this, because nothing shows how short a batch is while the GPU stands still.
- No pause is left, see below.

The same sources tell the `noise`, how much the lateness usually changes from one source to the next:

```text
noise = noise + (min(|lateness - lateness of the source before|, 0.75 ms + noise) - noise) / parts
```

`parts` is `min(k, 32)` here and 32 during a search. For the first source of a search the natural lateness stands for the source before it. The limit keeps a single slow frame from looking like a game that is always uneven.

They also tell the game's own *beat*. The `step` of a source is the time from the hand-over before it to its own, `max(ready - ready before, 0)`, or the usual step if the one before is not known. `usual step` moves by `1 / min(k, 8)` of the way like the averages above, and `beat` is how much the step usually changes, by the same formula as the `noise`.

**The idea.** A release that is a little later than possible makes the frames a little later, and that disappears in the noise. So the search does not feel its way in small steps. It lets a few frames start clearly later, a *probe*, and measures how much later they come. If a probe is `wide` later and the frames would come `x` later because of it, there was room for `wide - x`. Only two fifths of the delay show in the lateness: the first frames of a group do not have the new release yet, and the ones after them see the delay and start later as well. This share is measured: 0.4 to 0.5 in the simulation, 0.3 to 0.5 in four runs of a test program on a graphics card.

```text
reserve = 0.75 ms + noise * 3 / 4
shown(later, wide) = clamp(later * 5 / 2, 0, wide)

begin:  before = (usual[between], margin)
        usual[between] = natural
        usual lateness = natural lateness, noise as learned, known = 1
        base = 0, off = 5 * reserve, found = 0, rest = 0, look = 8
        no probe is remembered
        paced = 2 * beat < min(noise, 0.75 ms), and then noise = beat
        behind = 0, owed = 0
```

**While it runs** it alone sets the margin, and the offsets do not learn:

```text
margin = clamp(base + off, -longest, longest)
```

`base = 0` is the game's own release. The search leaves out every source for which the stronger reason of itself and the source before it is the deadline: the cap made that one late, and no margin would change it. Without this rule the search would find that later and later releases cost nothing, up to the point where the prediction overtakes the deadline, and the game would then miss the cap every second frame.

Sources with the same margin form a group. The first one of a group is left out, because it surely started with the margin before. `n` counts the others, `sum` is their lateness `clamp(late, 0, longest)` together.

```text
at each source:
    if off = 0 and no probe is remembered: learn the noise
    the first one of a group: nothing else
    sum = sum + lateness, n = n + 1, missed = sum - n * usual lateness
    the group ends if n = 8
    or if n > 1 and off > 0 and 2 * missed > 8 * reserve                 a probe that is clearly too late
    or if n > 1 and off = 0 and |missed| > 8 * reserve                   a load that clearly changed

at the end of a group:
    mean = sum / n, was = off, off = 0, a new group begins
    was > 0:   remember the probe (was, mean)
    was < 0:   look = 8
               if 2 * shown(usual lateness - mean, -was) > -was:         earlier is better
                   base = max(base + was, -longest)
                   usual lateness = mean, known = 1, found = 1, rest = 8
                   off = was                                              and maybe even earlier
    was = 0:   later = mean - usual lateness
               if mean = 0: end the search, it is done
               if later > reserve and base > 0:                           take back what is too late
                   base = max(base - later * 5 / 2, 0)
                   known = 1, found = 0, rest = 0, forget the probe
                   nothing else
               if later > reserve and a probe is remembered: end the search, it found nothing
               if |later| > reserve: end the search, its load is gone
               known = min(known + 1, 8)
               usual lateness = usual lateness + (mean - usual lateness) / known
               if a probe is remembered: judge it and forget it
               rest = rest - 1, look = max(look - 1, 0)
               if rest < 0: off = 5 * reserve if found = 0, otherwise 5 * reserve / 2
               else if look = 0: off = -3 * reserve

judge a probe (wide, mean):
    room = wide - shown(mean - usual lateness, wide)
    rest = 0
    if found = 0 and 2 * room > wide:                                    nothing found yet
        base = base + wide
    else if base <= 0 and room < 2 * reserve: end the search, it found nothing
    else:
        more = max(room - reserve, -reserve)
        if more > 0 and found > 0: more = more / 2
        base = base + more
        rest = 8 * 2^found, found = min(found + 1, 3)
    base = clamp(base, -longest, longest)
```

`reserve` always uses the latest noise, and every division rounds towards zero. A probe is judged only after a group with the usual release behind it. That group renews the usual lateness, and it shows whether the frames are back at their time.

If they are not, there are three cases. With a release that is later than the game's own, the GPU may have less to do now, so the release moves earlier by what is too late, at most back to the game's own, and the search looks again from there. The usual lateness stays, because the frames are meant to come back to it. With the game's own release right after a probe, the game could not make up for the delay: it has no time left itself, and it was the limit all along. In every other case the lateness of the game itself has changed.

Until a probe comes late, each one moves the release by its whole width, and they are twice as wide as later. So the search gets far within a few groups, when it begins and after a large change of the load. The first probe that comes late uses all of the room that it found, except for one `reserve`. After that, the release only moves by half of what is left, and the probes get rarer: 8, 16, 32 and then always 64 groups lie between them. They notice when the game has more room than before.

After every eighth group with the usual release, a group starts `3 * reserve` earlier instead. If the release is right, its frames come at the usual time, and nothing is lost but eight frames with a little more delay. If they come earlier, the release was too late, because the load has grown slowly or a probe was judged wrong by chance.

**A game with a limiter of its own.** A game that waits for the GPU hands over the same work after each batch end, so its steps change at least as much as its lateness. If a limiter in the game decides instead, the hand-overs keep a steady beat and it is the end of the batch that moves, with the load of the GPU. The lateness then changes for reasons that have nothing to do with the release: a busier GPU ends later, the game seems to come earlier, and a probe that costs a whole frame rate looks free. So with `paced` the search looks at the beat. Before each source it does this, and `late` takes the place of its lateness:

```text
the first source of a group: ahead = 0
owed   = owed + step - usual step
ahead  = ahead + max(-owed, 0)
owed   = clamp(owed, 0, longest)
behind = 0 for the first source of a group, else max(behind + step - usual step, 0)
late   = min(natural lateness + behind, longest)
```

`behind` is how far the frames of this group have fallen behind the beat, so every frame that a probe costs counts until the game has caught up. The usual lateness stays the natural one for the whole search, because the beat does not move with what the search measures. `step` has no upper limit here: with one, a game that has become much slower would look like one that is only a little late.

If `ahead > reserve` within one group, the game has become faster than its old beat, for example because its limiter was switched off, and the search ends because its load is gone. A game with a fixed schedule also comes early after a late frame, but only to catch up. `owed` is what it may still catch up, and that does not count as faster.

**What a probe costs.** It ends as soon as its frames came `4 * reserve` later altogether, not counting its last source and those that are already on their way. The reserve is what makes this rare after the first ones: with it, an ordinary frame does not wait for the GPU any longer than the noise asks for.

**How it ends.** If the sources come in time, it is done. The usual rule can judge again and goes on from the margin found. If a release no later than the game's own leaves no room, or the game does not recover from a probe with it, nothing waits between the release and the hand-over: the game itself is slow, and a later start always makes the frame later. Then `usual[between]` and `margin` get back their values from `before`, and the next search can begin after 1024 sources, twice as many after each further one that finds nothing, at most 65536. This pause ends at once when `2 * average > 3 * average then`, with the average length of a batch now and when the search failed. A game that is the limit itself is still the limit when the GPU has less to do, but with half as much again it may not be, for example after a menu.

If the lateness of the game itself has changed, what the search found belongs to a load that is gone. `usual[between]` and `margin` get back their values from `before` as well, but the next search can begin as soon as 32 of the latest 64 sources have counted again. In all three cases the 64 latest sources are forgotten.

**What it brings.** In the simulation, with 28 kinds of games and 25 kinds of loads, and with 2000 random games whose load jumps again and again:

| Games | Without the search | With it |
| --- | --- | --- |
| Work on for 1 to 3 ms after their own wait | 15.1 ms, 0.00 % | 3.9 ms, 0.47 % |
| The same work, uneven with a standard deviation of 0.6 ms | 16.7 ms, 0.00 % | 2.7 ms, 0.11 % |
| With 1 ms | 16.8 ms, 0.00 % | 3.5 ms, 0.11 % |
| With 0.3 ms, and 3 % of the frames take 2 to 6 ms longer | 16.8 ms, 0.00 % | 3.9 ms, 0.19 % |
| All others | 2.0 ms, 0.37 % | 1.9 ms, 0.43 % |
| Jumping load, lost frame rate | 0.31 % | 0.53 % |
| Jumping load, games that lose more than 2 % | 0.0 % | 0.6 % |

The first number is the delay above the best release that knows the future, the second one the frame rate lost. The last two rows are the price: a load that jumps every few seconds makes what the search found worthless again and again.

The numbers come from two searches over 204,000 sets of them. The best sets were only better in the games of the search itself: in three other sets of games, none of the best thirty of the second search was better than the simple one above. Moving a single number by one step changes the delay in each of these groups by at most 1 ms and the lost frame rate by at most 0.2 %. The one exception is the number of late sources: with 40 of 64 instead of 32, the search often does not begin.

The beat was added later and measured with other random games, 1500 of each kind:

| Games | Lateness only | With the beat |
| --- | --- | --- |
| A limiter of their own, games that lose more than 1 % | 3.8 % | 0.3 % |
| A limiter of their own and a load that jumps, games that lose more than 1 % | 5.8 % | 0.1 % |
| The same, average delay | 35.0 ms | 25.8 ms |

In 58,800 games that were made to be difficult, the lost frame rate went from 0.37 to 0.22 % on average and the delay from 26.9 to 26.8 ms. Of these, 1754 became more than 1 % faster and 7 more than 1 % slower. The holds of 188,602 recorded sources of real games did not change.

An earlier version felt its way in steps of one or two reserves and asked for each one whether the frames came later. That is a question about less than the noise. On graphics cards chance ended most of its searches in uneven games before they had found anything.

### The hold

For source `n`, given the last batch end `(m, end)`, if `m + 1 - 4 <= n`:

```text
ahead         = min(n - (m + 1), 3)
predicted end = end + ahead * period
hold          = predicted end + between * period + usual[between] + margin
```

Otherwise there is none. A source that is farther ahead gets the hold of the farthest one that can be predicted. The game must not start it any earlier, and each batch that ends while the game waits brings it closer. That happens with four batches in flight, or with three and a game that already began another frame ([open frames](#games-that-tell-when-they-read-their-input)). Without this hold the game would go on at once and keep the queue full. A game that waits for an older present asks for a source whose batch before can have finished already. The predicted end is then earlier than `end`, and the offset contains the frames between. A hold only ever moves the release later than the deadline, and no release lies more than 250 ms after the layer's part of the wait began.

If `n > m + 4` when the game goes on, the hold still uses the end predicted for source `m + 4`. Keep that hold in the trace and leave `after` empty. The elapsed time includes whole batches beyond the prediction limit. Learning from it when the worker next sees a GPU completion would teach the predictor to hold the game for those batches again. A new observation during sleep can bring the source back within range before the game goes on.

## Reflex limiter

Turning off the additional driver cap for exact Target FPS passes through the game's requested interval. Zero headroom instead requests the effective cap without any increase. Neither control changes the display rate or enables low latency mode.

With NVIDIA Reflex the driver usually holds the game before it samples input. For [Target FPS](#the-beat-of-a-target-rate) with matched simulation markers, the layer can instead time this release from the GPU predictor.

The worker route takes over when `pacing_reflex_predict` is on (the default), generation and GPU prediction are active, the game has requested low latency mode and still sleeps, the source has an exact start, the effective interval is positive and output is outside FIFO and FIFO relaxed. `FGVK_REFLEX_PREDICT=0` keeps the driver's policy. `FGVK_REFLEX=0` disables both driver low latency mode and this takeover. Neither changes the ordinary target grid.

The driver must accept a temporary request with low latency and boost off before the layer can predict. Keep the application's minimum interval and save its latest request separately, including repeated requests during prediction. Restore the requested mode, boost and applicable cap when eligibility ends. A failed transition leaves the accepted driver state in force and is retried at the next present. A game turning the mode off cancels the forecast.

- It keeps the game's last `vkSetLatencySleepModeNV` request per managed swapchain. Outside this takeover, low latency mode and boost are the game's own. With low latency mode on, generation active and a cap `c`, the minimum interval becomes `max(requested, ceil(1e6 / c))` µs. Otherwise it is the requested one.
- Once per present, if the resulting interval differs from the last one that the driver accepted, send it. A null request sends an explicit off structure to the driver. On success it clears the saved request.
- NVIDIA's driver keeps the mode when a swapchain is replaced, also if the game destroys the old one first and never names it. A game may therefore set the mode only once. The layer keeps the last mode that the game set on any swapchain of the device. Before the first `vkLatencySleepNV` on a swapchain where the game has not set a mode itself, the layer applies that last mode there, as if the game had requested it. A game that never sleeps, or that turned the mode off, gets nothing new.
- `control` reports driver timing, prediction or neither.
- The game is **sleeping** if it called `vkLatencySleepNV` successfully at most six presents ago. With low latency mode on, the driver then holds it to the cap, and its present does not hold it as well, see [step 8](frame.md#reserve-a-source). Otherwise a game that starts its next frame on another thread would read its input, and then wait up to a whole interval behind the present call. While the driver controls the sleep, neither the release controller nor the predictor runs. The mode alone is not enough: a game that never sleeps, or that stopped, is held by nobody else. Path of Exile 2 does this while its window has no focus: it leaves the mode on and no longer calls the sleep. Then the release controller and the predictor take over within seven presents, and hand back with the next sleep.
- The private presentation queue is marked with `vkQueueNotifyOutOfBandNV` as an out-of-band present queue when the device is created. The separate NVIDIA copy queue, when reserved, gets the same mark. Without this the driver counts the layer's submissions as the game's work, and its sleep shrinks to nothing at the GPU's limit. `FGVK_REFLEX_OUT_OF_BAND=off` leaves it out.
- The game's latency markers pass through unchanged. The layer reads them to learn which frame a present belongs to: the ID of an open out-of-band present marker pair, or else of the latest `PRESENT_START`, which is used once. Rate control and recording share that ID even when only one of them needs it.

## The beat of a target rate

With Target FPS, optimized waits and the Reflex sleep call, frame starts follow the [output grid](rate.md#the-beat). The saved fixed-mode FPS limit cannot change this schedule. Low latency mode itself may be off if the game calls `vkLatencySleepNV`.

1. After a successful `vkLatencySleepNV`, remember its semaphore and value for the swapchain.
2. A successful wait consumes every matching swapchain sleep and leaves other sleeps pending. Compute each start with [`Beat::start`](rate.md#the-beat) at the same instant and wait for the latest one outside the locks, bounded by the application's timeout. Commit a beat and mark a start as held only if it fits. A shorter wait cannot consume a future beat.
3. When the game then sets its `SIMULATION_START` marker, store the present ID with the current time in a ring of 16 frames. For the [marker allowance and release timing](rate.md#the-beat), measure from the scheduled release to this marker using the same clock, independently of tracing. Remember the last marker to reduce the next advance if simulation started late. Clear this history if the next matching wait arrives without a marker, the hold does not fit the timeout, the grid restarts, the step changes or the source leaves this path. Stopping the beat clears samples and remembered starts while preserving the wake controls for the next beat. FIFO, FIFO_RELAXED and fixed multipliers keep their ordinary rules.
4. The present of that ID finds its start there. This is the `started` time of [the frame path](frame.md#reserve-a-source).
5. In FIFO and FIFO_RELAXED, a stall between simulation and present can [move the next start and sampling grid together](rate.md#the-beat). The check is under the same lock as the sleep decision. A start already assigned to a later frame stays in place. The existing timeout still bounds the wait.

During takeover the [GPU predictor](#gpu-predictor) learns from queue work and batch ends. The ordinary release controller stays off. A successful wait may use a [later slot](rate.md#the-beat) for that forecast. Keep only a weak reference to the presenting source's owner. Ignore a retired owner, a missing simulation marker and a marker at least 250 ms old. Feed the prediction back once at the next simulation marker. Clear pending feedback on a missing marker or a change of timing path. Do not arm a second hold at present or count stale tokens toward activation during takeover.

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

The game cannot know when the worker is acquiring or presenting an image. One lock per lower swapchain serializes commands that need exclusive access.

- The worker holds it for each lower acquire and each lower present, and takes it last, inside the private queue lock. It polls the acquire without a timeout, so the lock is never held for long.
- The layer takes it for the game's calls of `vkSetHdrMetadataEXT`, `vkLatencySleepNV`, `vkSetLatencySleepModeNV`, `vkGetLatencyTimingsNV`, `vkGetSwapchainStatusKHR`, `vkGetSwapchainCounterEXT`, `vkSetLocalDimmingAMD`, the two GOOGLE display timing commands and the EXT present timing commands. They are otherwise forwarded unchanged.
- [`vkSetLatencyMarkerNV`](https://docs.vulkan.org/refpages/latest/refpages/source/vkSetLatencyMarkerNV.html) expressly permits simultaneous use of the swapchain except for destruction. The layer records the marker as before and forwards it synchronously on the calling thread without taking the worker's swapchain lock. The application must keep the swapchain alive until the call returns.
- The present waits stay outside, because they block.
