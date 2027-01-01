# Output

This chapter follows a packet from the output worker's queue to the display. It defines when each output is due, how the worker copies and presents it, and how an output gets a display time where the compositor supports that. The code is `direct/batch.rs` (`Group`), `direct/batch/pipeline/readiness.rs`, `direct/slots.rs`, `direct/aim.rs`, `direct.rs`, `fgvk_policy::resample::Display` and `fgvk_policy::vblank`.

Everything here runs on the output worker, one packet at a time and in order. The worker asks the kernel for a scheduler slice of 100 µs, so that a wake-up on a busy system is not queued behind another thread's slice. Its priority and policy stay as they are. `FGVK_WAKE_SLICE=0` skips this. It also sets its timer slack to 1 ns (`PR_SET_TIMERSLACK`). By default the kernel ends every sleep about 50 µs late to serve several timers at once, and every output left that much after its slot.

## Overview of one packet

1. [Wait for the generated images](#readiness). Eligible fixed 3× to 5× and target rate batches can schedule all slots as soon as the first generated image is ready. The first present still waits for its slot.
2. If the real frame is not shown, give its image back to the game now.
3. If the swapchain has [display times](#display-times), plan them for the whole batch.
4. For each output, in order:
   1. Retire the oldest copy slot if all three are in use.
   2. Compute the output's [slot](#slots) and wait until the [copy can start](#copy-and-present). An output with a display time is sent as soon as it is finished.
   3. Acquire a lower image, copy the output into it and submit the copy.
   4. If the copy started ahead of the slot, wait for the slot. Attach the metadata of this output and present.
5. Report what was shown to the [target rate plan](#output-times-of-a-target-rate), and reply to the producer. A target rate batch ending on a real output also reports its final scheduled slot for [admission](frame.md#admission).

## Readiness

`now` is the current time, `arrival` the time of the game's present. The *interval* of a packet is the distance of its output times: inside a cap the planned one, otherwise the [step](rate.md#output-times-of-a-fixed-multiplier) of its spread, which is zero while no gap is known. A packet is *released* if it has generated outputs, was not placed inside a cap and belongs to no target rate.

### Waiting for the GPU

The worker normally waits for two timeline values of the batch, one after the other.

1. **The source value**, for up to 2 s. From then on the real frame is drawn and copied. Until then nothing of the batch can be shown, neither the generated outputs nor the real frame alone, so however long the game's own work takes, it does not make the generated outputs late. Only a stuck GPU ends this wait.
2. **The value of the last output.** In FIFO and FIFO_RELAXED for up to 2 s, because every output is shown there, however late. In the other modes for the batch's `patience`, at most 50 ms.

`drawn` is the time at which the first wait returned, if the source value had not been reached before. If either wait ends without its value, the batch was not finished in time.

If the value of the last output had not been reached when the wait began, and was reached during it, the end of the wait is reported as the batch end of this source to the [GPU predictor](waits.md#gpu-predictor).

**Per-image waits.** The worker schedules from the first generated image in either of these cases.

- A complete fixed 3×, 4× or 5× batch in IMMEDIATE, MAILBOX, FIFO or FIFO_RELAXED. A batch inside a cap retains its capped slots. Only a released batch uses the [spread correction](#slots). At 2× the first generated image already finishes the batch.
- A target rate batch outside restart with at least two generated images followed by a real frame. FIFO and FIFO_RELAXED can schedule from G1 with worker pacing or [display times](#display-times). The display planner assigns all slots together and keeps any application time floor. IMMEDIATE and MAILBOX require worker pacing without application timing or a display-time planner. The source can follow the Reflex sleep call or ordinary present times.

The generator signals a separate timeline value for each generated image. For a direct first image the same submission signals its presentation semaphore. For a copied first image the worker can start acquiring and copying it as soon as its value is ready. The worker still publishes the last value and reports only the actual batch end to the GPU predictor.

With a fixed multiplier, after the first signal the worker reads the optional [first image timestamp](generation.md) without a query wait. This measures the [interval between sources](rate.md#usual-gap-between-frames) even when the signal preceded the worker's first check. It changes neither readiness nor the observation sent to the predictor. Target FPS uses its own clock.

After presenting each generated image, the worker checks the timeline value of the next one before starting its copy. A known batch end satisfies all remaining checks. At 5× the third image can leave while the fourth is still being generated. Each GPU copy still waits on its own timeline value and the acquired image. In IMMEDIATE and MAILBOX all checks share the original generation deadline, including time spent on earlier presents. In FIFO and FIFO_RELAXED each missing image has the two-second GPU timeout from the start of its own wait. Time blocked presenting an earlier image cannot exhaust that wait.

If the first wait times out, only the real is shown. A later GPU timeout skips the remaining generated images and interrupts gap measurement. In either case keep the real frame's original source job. The first output carries the application's present ID, mode and timing only once.

The last slot schedules the real frame. Passing that time never shortens a generation wait or discards a ready image. If a generated image leaves late, the real follows the usual [slot spacing rules](#slots). Only a generation timeout can omit the remaining images once the first one has left.

With a placed real, each worker copy signals the pool's copy timeline while another generated image can still time out. This includes the first copy when the first image was not drawn directly. This protects the set from reuse even if that copy becomes the last. The final successful copy advances that timeline too.

### A fixed multiplier

With generated outputs, let `period = interval * outputs`, from what is known before this batch:

| Packet | `patience` |
| --- | --- |
| Released | `4 * period`, or 50 ms if the interval is zero |
| Inside a cap | `period` |

- If the initial wait expires, show the real frame alone now. A timeout after the first present leaves the real frame in its original slot.
- Otherwise report the observed readiness time to the [usual gap](rate.md#usual-gap-between-frames). Spread the outputs of a released packet from now on, with the interval that is known now. Except for [full-rate FIFO](#full-rate-fifo), move the times inside a cap later by `max(now - first time, 0)`. Then build the slots.

A finished fixed batch keeps its outputs even when newer batches have finished. After a sudden drop of the load several finished batches can wait. Each of them is then due before its usual time, see [slots](#slots), so their real frames leave `n - 3/4` intervals apart instead of `n`, and the extra delay is gone after a few frames. They do not wait for the rest of their interval.

#### Full-rate FIFO

Use this rule only for a complete fixed 2×–5× batch with effective FIFO mode, no application timing enabled, no display-time planner and a known fixed refresh grid. The capped source period must equal the number of outputs times the refresh period within one nanosecond per output. At 340 Hz a game capped at 85 FPS qualifies at 4× only. A variable refresh ceiling alone is insufficient. A lower cap, a partial batch, a recovery midpoint or FIFO_RELAXED keeps the ordinary rules.

The next source can overlap one outstanding batch, still bounded by the available sets and game images. Keep that limit even when a batch is too late to fit inside the cap, so alternating between capped and released batches cannot grow the queue. Submit the new batch first, then collect all earlier replies before returning to the game. Generation can run during the previous frame callback without the game preparing another frame a batch too soon. The game keeps its cap deadline. Every image keeps its GPU dependencies, ordering and normal release.

For times inside the cap, after the GPU finishes, send each output at `max(now, capped_time - step)` with the original interval as `step`. Use these times directly. No late first submission shifts the later ones. FIFO separates queued images by refresh. A released batch keeps its ordinary slots.

### A target rate

Let `span` be the length of the source interval.

After the usual signal, prefer the [calibrated GPU time](generation.md) of the output needed to begin scheduling. This is G1 for per-image scheduling and the final output for a whole-batch wait. Fall back to the worker's observation if necessary. Neither measurement changes the scheduled step, the signal required before a copy, or what the GPU predictor sees.

For a batch without exact output timing, keep the earliest check that found its final timeline value already reached. This includes the initial check, later per-image checks, a catch-up check that sees the next batch complete and [checks during output waits](#watching-for-the-ends), even when the previous look was too long ago to date the finish. The check gives [rate selection](rate.md#lowest-multiplier-for-a-target) an upper bound on completion for that source. It uses the existing counter read. The bound never dates a wait, updates the GPU predictor, wakes a sleeper or changes the release rules.

- In IMMEDIATE and MAILBOX, [per-image waits](#waiting-for-the-gpu) share a budget of `4 * span`, capped at 50 ms. In FIFO and FIFO_RELAXED each image has its own two-second GPU timeout. If the initial wait times out, show the real frame alone now. If a later wait times out, keep the real frame's original slot and report its actual departure as usual.
- Catch up only in a non-FIFO mode when the current batch includes generated outputs and a real, is outside restart, and its immediate successor has finished with at least one planned output. The successor's published end must exceed the current end and the timeline must have reached it. Skip the current generated outputs and show its real alone. Use the smaller of `step` and `span / outputs` for both scheduling and the half-step test after sending. A history-only completion still serves the GPU predictor.
- The output times come from the next section.

## Output times of a target rate

`Display` keeps the outputs of a target rate on one even row of slots, `step` apart. It adds just enough delay for the least favourable batch, and removes what a whole window did not need.

The clock stores `slot` (the last output's scheduled time, initially absent), `spare` (the least slack in this window), `seen` (batches in this window), `calm` (0 to 3), `excess` (delay still to be removed) and `work` (time from arrival to finished images). For [hitches with VSync](#hitches-with-vsync) it also stores `raised`, `added`, `rest` and `hitch`.

```text
work     = finished ⊖ arrival     use GPU readiness, else observed readiness or batch end, else now
if neither was seen and an earlier work is known: work = min(work, earlier)
finished = arrival + work

planned = slot + step            if there is a slot and the batch is no restart
        = now, with all state reset   otherwise
remember work
rest = rest ⊖ 1
if planned < now: excess = 0;  moved(now - planned)

free = planned ⊖ (finished + early)          early is signed, see the grid
if FIFO, no restart and free >= span + step: hitched()
spare = min(spare, free)
seen += 1
if seen >= 16 << calm:
    excess = spare ⊖ step/16;  forget spare;  seen = 0
    if hitch is set: excess = min(excess, added);  calm = hitch;  clear hitch
    calm   = min(calm + 1, 3) if exact, else 0

if not FIFO and whole and rest = 128 and now > planned + step:
    seen = 0, spare = none, excess = 0, calm = 0
limit = pacing_recovery_limit                default 10 (1%)
period = max(step, target_step)
min_step = period - period * limit / (1000 + limit)
next  = planned
least = planned ⊖ step                       the last output, or earlier than now
for each output of the batch:
    cut     = min(excess, step ⊖ min_step)
    due     = max(next ⊖ cut, now)
    time    = max(due, least)
    cut    -= time - due
    excess -= cut;  added = added ⊖ cut
    least   = time
    next    = time + step
if spare is set: spare = spare ⊖ sum of cuts in this batch
slot = the last output's time
```

No output is due before the one ahead of it. All Target FPS clocks use the same recovery limit. Divide the longer of the planned and nominal intervals by one plus the speedup and round up to whole nanoseconds. If the grid is already faster than that bound, leave its slots unchanged. At 160 FPS and 1% this permits removing up to 61,881 ns per output. Zero disables recovery. When a measurement window overlaps recovery from the preceding window, subtract the time already recovered from its running minimum so the next window cannot spend it again.

Outside FIFO, when an isolated stall moves the [whole-source clock](rate.md#whole-multiples) by more than one output slot, start a fresh measurement on the next batch. This avoids counting the stall in a partial window before the required 16 usable measurements. The existing recurrence counter prevents a repeated slowdown from restarting the measurement each time.

Further events:

- **Catch up**: set `seen = 12`, `calm = 0` and forget `spare`, so that a new measurement is complete after four batches.
- **After the batch** with outputs: if the last output really left more than `step / 2` after its slot, the slot becomes that time, and `moved` gets the difference.
- **The real frame was shown without its plan**: reset everything and set the slot to the time when it left.

### Later generated images

With [per-image waits](#waiting-for-the-gpu), G1 can be early while G2, G3 or G4 misses its slot. Only a successful wait on a previously unreached value dates an image. Ignore images already finished when checked. A timeout discards the batch's later-image observations. Only the final generation signal can still date the batch end for the GPU predictor.

If the last departure moved the clock, that adjustment takes precedence. Otherwise use the least time from an observed completion to its scheduled slot, floored at zero, to limit both `spare` and any remaining `excess`. A late image can pause recovery. Even repeated misses leave future slots unchanged when the final output leaves on time.

At 160 FPS, if G1 leaves at 1 ms and G2 leaves at 9 ms instead of 7.25 ms, the real frame keeps its 13.5 ms slot. The two gaps are 8 ms and 4.5 ms. The next batch still starts at 19.75 ms if ready.

The longer window of an `exact` source keeps the delay that an occasional long interval needs. Finding it again would cost an uneven output each time.

### Hitches with VSync

In FIFO every output is shown. Shorter scheduled gaps between outputs can recover delay only when the display has room to present them sooner. At full refresh, queued time may persist. Recovery leaves game release times and simulation beats unchanged. The long window can take up to 128 batches, so a separate window of 16 batches measures what a hitch added. The long window still covers delay from before the hitch.

```text
moved(by):       the slots had to move
    if rest = 0:         raised = by;  rest = 128
    else if rest > 112:  raised += by
    else:                raised = 0;  added = 0;  rest = 112

hitched():       this batch finished a source and a step before its slot, so batches wait in a row
    take raised, or 0 if rest <= 112
    added += raised
    if raised > 0, or added > 0 and hitch is not set:
        hitch = calm unless it is set;  seen = 0;  calm = 0;  forget spare
```

`rest` counts down from 128 batches, the longest window. A hitch can move the slots several times within its first 16 batches, and all of that belongs to it. A late batch that comes later, but within the longest window, is part of the load: its delay is kept. So a game with one long frame per second keeps the delay that covers it, and does not get an uneven output each time.

## Slots

Record a worker departure at the call to submit the output, after any presentation feedback dispatch. A submission made ahead of its display time still counts as leaving at its slot.

For fixed batches offering [isolated overlap](frame.md#admission), early readiness can come from starting generation during the preceding batch. When spreading an early batch with a game cap, divide the cap interval by the number of outputs. Calculate the preceding real base with that step. If spreading would put the first slot less than one step after the base, space the whole batch one step apart starting one step after the base. This applies before midpoint correction and the existing queue age bound. Late batches, batches already scheduled inside a cap, uncapped batches and Target FPS retain their usual slots.

The [manual controls](../CONFIGURATION-REFERENCE.md#manual-pacing) scale the early smoothing term after division by the number of outputs, then scale the additional per-image allowance independently. The midpoint estimate uses the selected outlier filter, then applies the strength to the positive difference before limiting it to the configured fraction (at most 1/16 of a slot). At Target FPS the delay reserve is measured in 64ths of a slot, the memory setting limits window doublings and the recovery limit sets the maximum temporary output speedup in tenths of a percent.

Target rate times are used as they are. The times of a fixed multiplier go through two corrections. For the previous batch's last output, `slot` is when it was due and `left` when it really left, `n` is the number of outputs.

**When the batch is built.** Only for a released batch with a known `slot` and an interval above zero:

```text
last       = left if left > slot + interval/2, else slot
ready      = times[0] ⊖ last
start      = max(ready, interval/4)                          after last
shortfall  = interval ⊖ start                                how early it is
wait       = min(shortfall * ready / interval, shortfall)
closer     = shortfall / n
compressed = closer > 0
times[0]   = max(last + start + closer * (n - 1) + wait/n, left + interval/4)
times[i]   = times[i-1] + interval - closer + wait/n
```

All of these are whole nanoseconds, and every division cuts off. The outputs of such a batch are planned one interval apart, so `times[0]` is enough. `Spread` in `policy/src/steady.rs` calculates it, `Slots::new` in `dispatch/src/layer/swapchain/direct/slots.rs` adds the rest.

For a released fixed batch using [per-image waits](#waiting-for-the-gpu), later images can still be in flight. Let `saved = closer - wait/n` and `extra = min(saved * ready / interval, saved)`. Add `extra` to each of the `n` gaps. This keeps more time for the remaining images when the first is early. A late batch starts immediately as before, and a batch already queued at the previous slot still catches up at full speed. For example, at 4× with 4 ms intervals and an on-time previous real frame, a first image ready at 3 ms gets a slot at 3.984375 ms. The next three slots follow at the same spacing before the correction for present duration.

The batch continues from the **slot** of the last output, not from the time at which that left. Waking up and copying take about 0.1 ms, so every output leaves that much after its slot. Counted from there, each batch would push the next slots back by that time `c`, while the GPU keeps its pace. Batches would then seem earlier and earlier, until the wait gives back as much as is added: at `shortfall² / interval = c`, which is 0.9 ms for an interval of 6 ms. Every output would reach the screen that much later for nothing. An output that left more than half an interval late says that something held up the worker, so the rest continues from there.

**The middle on the display.** Outputs leave [right at their slots](#copy-and-present), and only the lower present call lies behind that. The driver takes longer for some outputs than for others, usually for the real ones. If only the slots are in the middle, the generated outputs are off it by that difference. So the worker keeps, for real and for generated outputs separately, how long that call took for each of the last 32 (at most 250 ms). Use the most recent `midpoint_history` of each kind (1 to 32, default 4), or all available if fewer. With zero, set the correction to zero. `usual` of them is the same mean as for the [gaps](rate.md#usual-gap-between-frames) between batches, without those over twice the median. For a batch without display times:

```text
later = max(usual(real) - usual(generated), 0)               0 while one of them is unknown
by    = min(later, interval/16)
```

In sessions of one game at 85 FPS and 2x, generated outputs were typically 75 to 80 µs off the middle on the display with this rule and 84 to 89 µs without it.

Every generated output of a `compressed` batch moves later by `by`. The real output keeps its slot, and the slots after a moved output are calculated as if it had not moved. A batch that is not `compressed` is overdue, and any move would only make it later. The generated outputs of a batch with [display times](#display-times) do not move.

This follows chance too if outputs leave at very different times. Simulated at 2x with recorded finish times and purely random delays, it does harm from the point where the time after the slot usually varies by 1.7 to 2 times as much as `later`. Recorded delays are not purely random, a late output is often followed by another late one of its kind, and there it still helped at 2 to 3 times. The limit keeps that harm small: a sixteenth of the interval is still many times the usual `later`, and recorded games come out as with a quarter. The worst cases, from a search through 224,736 repeating patterns of delays in a steady game (2x and 4x, 30 to 120 FPS): at 2x, generated outputs are further off the middle by at most that sixteenth on average, so 0.37 ms at 85 FPS and 1.04 ms at 30 FPS; at 4x it was up to 0.55 ms at 30 FPS. If outputs leave late by about half the interval on average, a moved output can also hold up the real one after it. A worker that barely keeps up without the move then falls behind, and the application is slowed: by at most 7 % in the search, with up to 12 ms more delay. In 12 recorded runs of a game, one output in 4000 was more than 1 ms late.

`Lateness` in `policy/src/lateness.rs` keeps the times, `Slots::center` applies them.

The outputs of a batch that is early share the time between the last real frame and their own evenly. Their real frame would come `shortfall` too early after the last one. It waits a part of that:

- **A little early:** most of the interval is over, so it waits for almost all of the rest. Of a shortfall `e` only `e² / interval` remains, and the small jitter of the finish times does not reach the display.
- **From a queue:** the batch was finished before the last output left, so `ready` is about zero and it does not wait. The queue drains as fast as the distance of a quarter interval allows.

In between, the share changes without a step. For example with two outputs, an interval of 10 ms and `last` at 0:

| Finished at | Real frame without the wait | `wait` | Real frame | Generated frame |
| --- | --- | --- | --- | --- |
| 10 ms | 20 ms | 0 | 20 ms | 10 ms |
| 8 ms | 18 ms | 1.6 ms | 19.6 ms | 9.8 ms |
| 5 ms | 15 ms | 2.5 ms | 17.5 ms | 8.75 ms |
| 0 ms | 12.5 ms | 0 | 12.5 ms | 6.25 ms |

A batch that is late starts at once, and its outputs keep their interval. Its generated frame is then off the middle by half of the delay. Making up for the rest at the real frame would only move the unevenness to the frames after it.

**When output `i > 0` is due.** `last` is when output `i - 1` left:

```text
at = times[i]
if compressed: at = max(at, last + interval/4)
else:
    step = times[i] - times[i-1]
    if last > times[i-1] + step/2: at = max(at, last + step)
    scheduled = the due time returned for output i-1
    base = last if last > scheduled + interval/2, else scheduled
    at   = max(at, base + interval)
```

An output that left late moves its successors, so that the display never gets two in quick succession.

**Limit.** The outputs of a released batch are never due later than `latest = since + 3 * interval * outputs + interval/8`, or for `i > 0` than `max(latest, last + interval/4)`. `since` is `drawn`, or the arrival if the worker did not have to wait for the real frame. The time that a full GPU queue takes is not the outputs' delay, so it does not press them together. The rules above still use the time without this limit as the due time of output `i-1`.

**The game's own floor.** If the game asked for a later first output, see [times that the game asks for](#times-that-the-game-asks-for), no output is due before its shifted time.

### Watching for the ends

While the worker waits for a slot or for a lower image, it also watches the timeline for the ends of this and the following batches. It reports them to the [GPU predictor](waits.md#gpu-predictor) and keeps the latest eight by their source, for the [usual gap](rate.md#usual-gap-between-frames). Before a slot it stops 0.5 ms early. An end that it did not see itself is dated by the look at the timeline only if the look before was less than 2 ms ago.

That stop has to be exact, or the output leaves late. NVIDIA's proprietary driver ends a timeline wait at its timeout to within a few microseconds. Mesa's drivers hand the wait to the kernel's DRM code, which counts the timeout in scheduler ticks and rounds it up: with 1000 ticks per second, waits of up to 4 ms on a Radeon 780M ended 1.5 ms too late in the middle and 2.2 ms in the worst 5%. So with every other driver the worker gives the driver two ticks less than the time that is left (the resolution of `CLOCK_MONOTONIC_COARSE` is one tick), does not call it if nothing remains, and from then on sleeps 200 µs at a time and looks at the timeline after each sleep.

## Ways into a screen image

Every output that is shown gets into its lower image in one of three ways. The worker acquires all lower images and presents them, and the present always waits for the image's own *copy semaphore*, whoever signals it.

| | Drawn | Placed | Copied |
| --- | --- | --- | --- |
| Which outputs | The [first generated one](#acquiring-a-display-image-for-direct-generation) | The [real one](#real-frames-on-the-games-queue) | All others |
| Image acquired | Ahead, into a [booking](lifetime.md#bookings-of-screen-images) | Ahead, into a booking | For this output, into a copy slot |
| Written by | The generation, on the game's queue | A copy on the game's queue | The [worker's copy](#copy-and-present) |
| The write waits for | The acquire semaphore and the source | The acquire semaphore and the source | The acquire semaphore and the output's own value of the generator's timeline, or the source |
| It signals | The copy semaphore, the generator's timeline | The copy semaphore, the booking's timeline | The copy semaphore, the slot's fence, and with a real frame or the batch's last copy the pool's timeline |
| The game's image goes back | With the real frame | By an empty submission behind the booking's timeline | By the copy itself |
| Written but not shown | The booking gives it back | The booking gives it back | Does not happen, the worker only copies what it shows |

In the code the presenting thread first has a `Claim` on a booked image, which it either writes or abandons. An accepted write turns it into a `Written`. The packet carries those of its batch as `Screens`, and the worker shows or skips each one once. From the acquisition or the booking until the present is accepted, the worker's image is its `Outstanding` one, which knows what it still waits for if the swapchain ends there: the acquisition of a copy slot, an accepted copy, or only its own semaphore.

On the [DMA-BUF route](#direct-output) all outputs are copied, into images that the layer allocated itself.

## Acquiring a display image for direct generation

The first generated output of a batch is drawn straight into a lower image where that is possible, in every present mode, with a fixed multiplier and at a target rate. The other generated outputs and all real ones are [copied](#copy-and-present), the real ones by the worker unless the profile wants them on the [game's queue](#real-frames-on-the-games-queue). An output that is drawn directly needs no copy at all, so it is finished earlier, and no other GPU work can get between it and its copy.

It is possible if all of these hold. They are checked when the swapchain is created:

- The profile allows Direct and uses Sleet or [packed HDR10 output](generation.md#what-the-generator-is-given) with Lossless Scaling. Lossless Scaling needs an A2B10G10R10 UNORM storage view on every destination. A live switch can reuse compatible reservations. Without them the worker copies the generated frames.
- The route is `compute-wsi`, and the [driver synchronizes explicitly](swapchain.md#explicit-synchronization).
- The surface allows the usage and enough images, and the driver can release an image without showing it (`VK_EXT_swapchain_maintenance1`).

The [display image settings](../CONFIGURATION-REFERENCE.md#display-images) apply only to Direct generation. Compute, Transfer and Encode default to seven display images, Graphics to eight. All reserve three for generation when possible. Only the worker acquires their images. With `compatibility`, a zero reservation or an unsupported route at creation, the worker copies generated frames and the saved total has no effect. If the bookings cannot be made, the swapchain is [created again](swapchain.md#creating-the-lower-swapchain) without bookings.

The total number of bookings cannot exceed the requested display count minus the strictest mode minimum, or leave fewer than two images outside the bookings. Generated frames get their own bookings first. The worker uses any remaining capacity for up to three real-frame bookings on the graphics queue.

Each booking has an acquire semaphore, a fence for the acquire and a fence for giving an unused image back. Before every present the worker fills empty bookings in order, generated first. It uses the same [polling](#copy-and-present) as for a copy until three bookings hold images or all bookings are full, whichever comes first.

The producer takes the bookings in turn, starting with the one that was filled the longest ago, if its acquire fence has signalled. It never waits for one. The generation waits for the acquire semaphore on the GPU and signals the image's copy semaphore, so the present is the same as after a copy. If no booking is ready, the output goes to a private image and is copied like any other. The same happens if the game itself asks for a time at which its frame is shown.

An output that was drawn directly and is then not shown, because the worker catches up or a wait ran out, leaves its booking through an empty submission and `vkReleaseSwapchainImagesEXT`. If that submission is refused, the booking stays taken until the swapchain closes, and the frames go on.

When the swapchain closes, the record `first image` says how many images were `booked`, `taken` by the producer and `handed` to the display, and how many of them had a real frame `placed` in them. `missed` counts frames that found no image and were copied by the worker, so it is no count of lost frames.

### Real frames on the game's queue

With `copy_queue = "graphics"` the producer also copies the real frame, on the game's graphics queue and right behind the generation of its batch. It is off by default. A copy on a compute queue shares the GPU with the game's next frame. This one does not, because that frame only starts after it. On a Radeon 780M with a full GPU and a long job in every eighth frame, copies on the compute queue took up to 6.8 ms, and these at most 0.34 ms. Async compute work of the game still runs beside them: with three compute queues kept busy, half of the copies took about 3.7 ms, against up to 5.1 ms on the compute queue. A [transfer queue](swapchain.md#copies) avoided both, with at most 0.6 ms. The copy also costs time that the game would have used: 0.2 to 0.4 ms for each real frame of 2560×1440 on a Radeon 780M and an RTX 4060 Laptop with a full GPU.

It has the same conditions as direct generation, except that it works with every model and with `compatibility`. A format or surface that does not allow direct generation can still allow this. Real frames rotate through a separate set of bookings. With eight display images and a mode minimum of three, the default split gives three bookings to generation and two to real frames. When no real booking is ready, the worker copies the real frame.

On the NVIDIA route that presents on a compute queue without advertised support, the worker copies initial real frames until the first submission with generated outputs. This avoids placing real frames on the game queue during the startup burst where device loss was observed. Placement is eligible from that first interpolated batch onward, including later real-only batches. Advertised routes have no such restriction.

The copy has a command buffer and a timeline semaphore for each booking. A timeline that all bookings share could go backwards, because a game can present on several queues of its family. The submission waits for the acquire semaphore and for the source value of the generator's timeline, and signals the image's copy semaphore and the next value of its own timeline. The source image is given back to the game by an empty submission of the worker that waits for this value, at the same time as after a copy by the worker.

The worker waits until the copy has finished before it presents the image, so that the booking can be used again. The worker makes no copy for such a frame. The last output that it does copy then signals the compute timeline of the pool, which tells the generator that the images of the batch have been read. A real frame that found no image is copied by the worker as usual. A placed frame that is not shown is given back like an output that was drawn directly.

## Copy and present

The worker copies ahead, on every route, in every present mode and on every GPU: as soon as the output before it is handed over and its own image is finished, it acquires the lower image and submits the copy. Only the present waits for the slot. A copy that is only submitted at the slot adds its own duration to every output, and the game's next GPU work can reach the hardware first and hold it up for much longer, even when the worker calls present on time. The worker prepares one output at a time, so it never holds more than one lower image for a copy.

An output with an assigned [display time](#display-times) waits for neither: it is copied and presented as soon as it is finished, and the display holds it.

The worker retires the old copy slot and computes the same deadline, including any floor. It submits the copy with the usual dependencies at once, then waits for the deadline. That wait [watches the timeline](#watching-for-the-ends). The worker holds no queue or swapchain lock during the wait after submission. Only one lower image can be between copy and present. The next output still starts after this present returns. Lateness, the next slot and the target rate clock use the time the output leaves.

The worker owns three copy slots, used in turn. Each has a command pool, a binary semaphore for the acquire, and a fence for the copy. Each lower image has a binary semaphore that its copy signals, and a fence that its present signals (`VK_EXT_swapchain_maintenance1`).

1. **Recycle.** If three copies are in flight, wait up to 2 s for the oldest copy fence and reset it. This happens before the wait for the slot, because these calls would otherwise delay the copy after its slot began.
2. **Acquire.** Call the lower acquire with a timeout of zero and repeat after 250 µs while it returns `VK_NOT_READY` or `VK_TIMEOUT`, until the swapchain is being stopped. The lock of the lower swapchain is only held for each attempt. Before each of these pauses the worker also [looks for the ends](#watching-for-the-ends) of this and the following batches, without waiting for them. In FIFO it can stay here for longer than a batch takes, and an output with a display time has no wait for a slot in which it could look.
3. **Image fence.** If this lower image was presented before, wait up to 2 s for its present fence and reset it.
4. **Copy.** See [how](swapchain.md#copies). The command buffer for a pair of source and target image is recorded once per copy slot and used again. A changed epoch drops all of them.
5. **Submit** to the private copy queue. On NVIDIA or Mesa this can be [a separate queue](swapchain.md#copies) from the one that presents.

| Output | Waits for | Signals |
| --- | --- | --- |
| Generated | Its own value of the generator's timeline, and the acquire | The image's copy semaphore, the copy fence. The last output of a batch whose real frame is not copied by the worker also signals the next value of the pool's compute timeline |
| Real | The source's timeline value, and the acquire | The copy semaphore, the copy fence, and the next value of the pool's compute timeline |

   The copy queue signals the pool's compute timeline even when it runs in a separate family. That value releases the source image to the game and the batch's images to the generator.
6. **Present** with the copy semaphore, the image's present fence, and the output's metadata. For a Mesa transfer copy the [display transition](swapchain.md#copies) consumes the copy semaphore first and presentation waits for its signal instead. The private queue's lock is taken first, then the swapchain's.

Submissions and presents that fail with out of memory are tried once more. If a present is refused twice, an empty submission consumes its semaphore and signals its fence, so nothing is left pending.

### What an output carries

| Metadata | Output |
| --- | --- |
| Present mode of the game | First |
| Present ID | First, see [present IDs](waits.md#present-ids) |
| Timing report that the game asked for | First |
| Display time of the layer | Every output that has one |

Elements of the present's chain that the layer does not know are skipped and logged once. They describe the game's own image, such as its changed regions, and would be wrong for the images shown here.

### Results

`SUCCESS`, `SUBOPTIMAL_KHR`, `ERROR_OUT_OF_DATE_KHR`, `ERROR_SURFACE_LOST_KHR`, the full timing queue error and lost full screen exclusivity all consumed the semaphore, so the image counts as presented. A full timing queue means that the game does not collect its reports: only this output is lost, and the worker goes on. Suboptimal is reported to the game with its next acquired image. Every other error ends the swapchain, see [failures](lifetime.md#failures).

## Display times

With `VK_EXT_present_timing` and a compositor that has commit timing, a present can say when it may be shown. The compositor then holds each output until its time, so a late wake-up or a slow copy before that does not move it.

The [separate presentation device](swapchain.md#separate-presentation-device) uses the same planner. Its own device commands resolve the time domains, submit the timestamps and handle timing reports for its lower swapchains.

### When it is used

All of these must hold:

- The device has the extension with its features, and presents at absolute times.
- The surface reports `presentTimingSupported` and `presentAtAbsoluteTimeSupported`, and one of the stages *first pixel out* (4) or *first pixel visible* (8). The first of the two that exists is used.
- The lower swapchain was created with the present timing flag (0x200). If the driver refuses that with `ERROR_INITIALIZATION_FAILED`, the layer creates it again without the flag.
- It is not the DMA-BUF route, which has [its own way](#direct-output).
- The mode of the packet is FIFO or FIFO_RELAXED, and the packet's step is above zero.

Without any of these, outputs are sent at their slots.

### What the display reports

The worker asks the compositor for `wp_presentation` feedback right before the present of a batch's real frame, or of its last output if it shows no real frame. It does so for every batch if display times are used, otherwise every 8 presents until a rate is known and then every 240. If a [trace](diagnostics.md#trace) already asks for every output, its answers are used instead.

- Store the version 1 refresh period. A zero period means a variable or unknown refresh and immediately disables the fixed refresh grid. If presentation-time version 2 is available, also sample its rate for this surface, with one outstanding request and at most one attempt per second while the output configuration stays the same. This advisory rate only limits FPS. Without a usable rate, query modes on a separate connection and accept the result only when all current outputs agree.
- For the [automatic cap](rate.md#the-effective-cap), prefer the current period, then the advisory rate, then the common mode. If all three are unavailable, reuse the last valid version 1 period for this surface on the same output. This keeps the release controller running when the compositor alternates a period and zero. Only the current period can establish a fixed grid. A change in the output identified by `sync_output` or removal of the presentation global clears the surface rates. Adding or removing an output also clears the common mode and invalidates pending mode queries.
- The reported time is stored as the *observed refresh* if the feedback has the vsync flag and the compositor's clock is `CLOCK_MONOTONIC`. Otherwise it is cleared.

A fixed refresh grid exists while both the observed refresh and the period are not zero. With VRR there is none.

X11 windows have no feedback. Their refresh rate is read once with RandR, from the monitor under most of the window, or the primary one if there is none. Under Xwayland the Wayland output with the same name gives the exact rate.

### Planning a batch

The grid has a refresh at `at + k * period` for every whole `k`. `first(t)` is the first refresh from `t` on, and `nearest(t)` the closest one.

`way = min(step, period)` is the time that an output has for its way from its slot to the display. A compositor can need a little more than one refresh at a high refresh rate. An output that misses its refresh is shown at the next one. A whole step would show the frames of a slow game later, and a game that waits for them would become slower still, which makes the step longer again. `due` is the slot of the batch's last output plus `way`. `span = step * outputs`.

```text
usual = (span + period/2) / period            refreshes from one batch to the next
f     = first(due)
floor = first(game's floor) + (outputs - 1) * usual / outputs      if the game set one

if the last batch was planned:
    before = nearest(the time of its last refresh)
    last   = max(clamp(before + usual, f, f + 1), floor)
    more   = 1 if last - before = usual + 1 and there is no floor or last > floor, else 0
    spread = max(min(usual + more, last - before), 0)
else:
    last   = max(f, floor)
    spread = usual

refresh of output i = last - (outputs - 1 - i) * spread / outputs
```

The last output gets one of the first two refreshes from its due time on: the one that keeps the distance to the batch before, or else the closer one. A source can so be early or late by up to a refresh without an effect. Rounding every output by itself would move some of them by one refresh.

The outputs before it spread over the usual distance. If a correction makes the distance one refresh longer, they spread over all of it, so that they stay in the middle. After a pause they do not, because they were not ready then.

The time that a present carries is its refresh minus half a period. A compositor shows an output at the first refresh from its time on, and there a small error of either clock changes nothing.

Without a grid the plan is forgotten and outputs carry no time. They leave at their slots. `FGVK_VRR_DISPLAY_TIMES=1` gives them their slot plus one step as their time instead.

### Clocks

A display time is given in a time domain of the swapchain. The layer asks for the domains with every use, since they can change with the display, and takes the first available of `CLOCK_MONOTONIC`, the stage's local clock and the swapchain's local clock. If the game asked for a report with this present, the domain that the game chose is used, because the report comes back in it. For a domain other than `CLOCK_MONOTONIC`, a calibrated pair of timestamps gives the offset.

If a step of this fails, the output is presented without a time.

### Times that the game asks for

The game can attach its own target time to a present. It then applies to the first output of the batch, and the whole batch moves with it:

```text
floor = asked time converted to CLOCK_MONOTONIC
      = display time of the previous batch's first output + asked distance     for a relative target
floor = floor - period/2      if the game allows the nearest refresh and a grid exists
```

A target of zero is none. Only a nonzero application target prevents the presenting thread from using images held ahead. A report alone still allows direct drawing and placement of the real frame. When outputs carry display times, the slots move so that the first output is due no earlier than `floor` minus `way`, and the refresh plan respects the floor as shown above. Without a display time the worker holds the first slot until the full floor. If the driver loses the time domain after planning, the worker waits until the planned earliest display time before sending the output. The report that the game asked for stays attached to the first output. On its other outputs the layer asks for no report.

## Direct output

On the [DMA-BUF route](swapchain.md#dma-buf-route) the worker's steps are the same, with these differences:

- **Acquire** takes the first image, from the one after the last acquired, that is not in use. A used image is free when the compositor's release point and the writer's completion point have both been reached. The acquire semaphore gets an already signalled payload.
- **Copy** ends with a queue family release to the foreign family.
- **Present** submits a wait for the copy, which signals an exportable semaphore, a completion timeline and the present fence. The exported fence becomes the acquire point of a kernel timeline that is shared with the compositor. The image is then attached and committed to the game's own `wl_surface`, with an acquire and a release point, full damage, and a tearing hint if the mode is IMMEDIATE.
- **Present waits** are completed by the presentation feedback of the commit that carried the ID, both when it was shown and when it was replaced.
- **Order.** The mode of the present decides how an image follows the one before it, see below.
- **Display times** need `commit-timing-v1` and `CLOCK_MONOTONIC` as the compositor's presentation clock. The [plan](#planning-a-batch) is the same. The commit carries the planned time itself, so there are no time domains.

| Mode | Tearing hint | Order |
| --- | --- | --- |
| IMMEDIATE | `async` | None. A newer image replaces one that waits |
| MAILBOX | `vsync` | None, as above |
| FIFO, compositor with `fifo-v1` | `vsync` | Each commit has `wait_barrier` and `set_barrier`, so the compositor queues them and gives each a refresh of its own. If the plan has a time, `set_timestamp` carries it. The number of images limits the queue |
| FIFO without `fifo-v1` | `vsync` | Each commit asks for a frame callback on the game's surface. Until it arrives, acquiring the next image answers *not ready*, and the worker tries again every 250 µs. At most one image waits for the display |

The gate sits in the acquire because the worker already waits there for a free image and stops there when the swapchain retires. A present after FIFO in another mode can wait for one last callback.

The layer creates its `fifo-v1` and `commit-timing-v1` objects together with the synchronization object, and destroys them with it. A surface can have only one of each. The driver's are on the private surface.

On X11 the image is a pixmap from `PixmapFromBuffers` with depth 24 and 32 bits per pixel, and both timelines are imported with `ImportSyncobj`:

- **Present** is one `PixmapSynced` request with a serial number that counts up, no regions, offsets or target CRTC, zeros for the target, divisor and remainder, and the acquire and release point. In IMMEDIATE mode the options are `Async`, and `AsyncMayTear` if the server has it, otherwise none. Nothing waits for a reply. An error comes as an event and ends the output as a lost surface.
- **Present waits** are completed by the `CompleteNotify` event of a pixmap, whatever its mode. An event also completes every earlier present of the window. Its time is not used, because on Xwayland it is not the time of a scanout.
- **FIFO.** Without options and with a target of zero, the server shows an image at the next refresh and drops an earlier one that waits for the same. Acquiring is therefore *not ready* until the `CompleteNotify` event of the last FIFO present. There are no display times.
- **Size.** A Wayland surface takes its size from the image, but an X11 window does not. `ConfigureNotify` events of Present report the window's size. While it differs from the swapchain's extent, acquiring is out of date, as with the driver.
