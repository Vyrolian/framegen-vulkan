# The frame path

This chapter follows one frame of the game from its `vkQueuePresentKHR` to the moment its outputs are in the hands of the output worker. The code is `direct/batch/pipeline.rs` (`Producer`), `direct/generation/live.rs` (`Live`), `direct/generation.rs` (`Generator`) and `direct/generation/caller.rs`.

Two threads take part:

| Thread | Owns | Never does |
| --- | --- | --- |
| **Presenting thread**: the game's own, inside `vkQueuePresentKHR` | The live profile, the generator with its history, rate control, source images | Touch a lower swapchain image |
| **Output worker**: one per swapchain, named `fgvk-present` | The lower swapchain, output copies, output times | Touch the generator, or the game's queue |

They exchange messages through two bounded channels. A packet moves the ownership of one source and one set of generated images to the worker. The reply moves the set back.

This describes all three [output routes](swapchain.md#output-routes). Only the [serial path of the probes](#the-serial-path-of-the-probes) works differently.

## Sets

The generator owns several sets of output images, so that the next frame can be generated while the worker still shows the last one.

| Case | Sets |
| --- | --- |
| Every output route | 3 |
| The same with a target rate and `FGVK_TARGET_GRID=1` | 4 |
| Serial path of the probes | 1 |

A set holds `capacity` images: the multiplier minus one, or 4 with a target rate, where a batch need not include its source. Sets are used in turn. The producer remembers for each set the compute timeline value after which its images are free again (`releases[set]`, zero at first).

## Admission

Before it handles a present, the producer collects replies:

1. Take all finished replies without waiting. Each one stores the set's release value and reports the delivery, or the failure, of its batch.
2. If nothing is outstanding, go on.
3. The last batch decides how many batches may stay outstanding, `ahead`:
   - 0 unless it has a [target rate batch](rate.md#grid-of-a-target-rate), generated outputs spread outside a cap, or a [full-rate FIFO batch](output.md#full-rate-fifo).
   - 1 if it was [behind](#early-behind-other-batches) or a full-rate FIFO batch. In the FIFO case this lets the GPU work on the next source while the driver waits for a frame callback. Keep this same limit if a late batch no longer fits inside the cap.
   - Otherwise one less than there are sets, or than the game has images if those are fewer. This also limits the two cases above.
4. If more than `ahead` are outstanding, wait until only `ahead` are left. For this admission only, keep the last slot from the final reply received in this step. A target rate batch ending on a real output supplies that slot. Other replies supply none. Without this step the producer also has no slot for the [output count](rate.md#whole-multiples).

The [separate presentation device](swapchain.md#separate-presentation-device) allows up to one outstanding batch by default in IMMEDIATE, MAILBOX, FIFO and FIFO_RELAXED. Disabling `isolated_overlap` or setting `FGVK_ISOLATED_OVERLAP=0` forces `ahead` to zero. Overlap applies to Direct and Copy, fixed 2×–5× with or without a cap, and Target FPS. A batch needs a generated image followed by at least one more output. A batch containing only generated images qualifies when it has at least two. A real frame already placed on the caller queue, a pending provider replacement or a nonzero application display target rules out the offer.

The producer checks the current mode, active profile, replacement state and application timing target again after reserving the next source. Each time a generated present returns and another output remains, the worker can grant permission to a producer already waiting for that set. If nobody is waiting, the worker continues immediately. The first grant closes the opportunity for that batch. The worker waits for the CPU submission to return before acquiring the next image. The producer gives permission back on success or error, before any cap sleep. The mutex is released during GPU submission. A producer that misses every gap or becomes ineligible waits for packet completion. Dropping the plan wakes a waiter on skipped outputs and failed delivery. The set cannot be reused until its reply has arrived.

The first error that a reply reports is final. Every later present returns it, and [failure handling](lifetime.md#failures) returns the game's image.

## One present, step by step

The order matters, and each step names the reason where it is not obvious.

1. **Check the queue.** A present on a queue that the layer did not see at device creation ends with `ERROR_OUT_OF_DATE_KHR`, so the game makes a new swapchain.
2. **Take the submission mark** of this thread and queue. It is the timeline value that the last submission before the present signals. See [waits](waits.md#tokens).
3. **Read the present's extension chain** into plain values: present ID, present mode, timing request and fence. The chain is only valid during the call. The fence is taken out here and signalled in step 7.
4. **Note the present mode.** A changed mode must reach the driver with this very frame, so a frame that changes it is not resampled to a target rate. The game's choice still determines whether it may wait for a present ID. The worker uses the [output mode](swapchain.md#mesa-present-mode-overrides) for early batches, readiness waits, catch-up and display times.
5. **[Reserve the source](#reserve-a-source)**: apply profile edits, compute the caps and decide the outputs.
6. **Record the submission mark** as a token, before any sleep of this call. The game may already wait on it from another thread.
7. **[Submit the source and its generation](#submit-the-source).** From here on the game's image and its wait semaphores are consumed.
8. **Choose the output times.** Take the target rate batch if present. For [fixed 2×](rate.md#output-times-of-a-fixed-multiplier) in IMMEDIATE or MAILBOX, leave the pair to the worker to spread when it finishes. Otherwise compute the output times inside the cap where possible. A present that is [early behind other batches](#early-behind-other-batches) also uses the spread rule. The game keeps its cap deadline in all cases.
9. **Publish the end of the batch** for spread, full-rate FIFO and target rate batches. Record whether the batch has any outputs, then publish the generator's timeline value in `published[set]`. The worker can observe every completion. Only a batch with output can trigger replacement outside FIFO.
10. **Accept the present ID**, so a wait for it is held until the worker has presented it.
11. **Send the packet** to the worker and wake it. For [full-rate FIFO](output.md#full-rate-fifo), collect all earlier replies before returning to the game. Leave the new packet outstanding. An error in those replies follows the usual failure path.
12. **Wait until the cap deadline**, if the present has to hold the game itself.
13. **Arm the release token**, after everything that this call submits. The game's next submission or its wait for this present ID follows. If the present has an ID that the game may wait for, record that ID. Otherwise arm the thread for the next signal-only submission.
14. **Hold a game that waits on nothing**, until its [release point](waits.md#when-the-game-is-held-by-its-own-wait). The token of step 13 is already registered, so that a wait from another thread is still found.

An ID counts as one that the game may wait for unless the release controller is on and the mode is IMMEDIATE or MAILBOX: DXVK gives every present an ID but waits on one only in the FIFO modes.

With [Optimize game waits](waits.md#who-holds-the-game) off, skip steps 6, 13 and 14. Steps 10 and 12 still enforce the Vulkan present ID and the effective cap respectively.

The call returns `SUCCESS`, or the error that a step reported. A suboptimal lower swapchain is reported with the next image that the game acquires.

## Reserve a source

`Live::reserve` runs once per present and returns a `Turn`: the arrival, an optional deadline for this present, the [point](waits.md#tokens) for the game's next frame, and whether the release controller is on.

With optimized waits disabled, skip the start lookup in step 3 and the limiter update in step 6. The present always owns the cap. After step 7, record the source number and arrival for rate measurement and proceed directly to step 10.

1. Apply an edited profile, see [live profiles](configuration.md#live-changes).
2. Read the target. `shown` is the target limited to the known refresh rate.
3. With an active target, optimized waits and an unchanged present mode, `started` can be a Reflex simulation marker or a [matched Anti-Lag input return](waits.md#games-that-tell-when-they-read-their-input). `exact` means the source has one of these timestamps.
4. With `exact` reset the search for the lowest multiplier. Without a target use the profile's multiplier. Without exact markers, use the [measured load](rate.md#lowest-multiplier-for-a-target) to select a divisor for the source cap. The target grid retains all provisioned images.
5. Run the [effective cap](rate.md#the-effective-cap) and log a change.
6. Tell the [Reflex limiter](waits.md#reflex-limiter) about it, multiplying the cap by `1 + target_reflex_headroom / 100` if `exact`. The percentage defaults to 8 and accepts integers from 0 to 20. When the [manual driver cap](../CONFIGURATION-REFERENCE.md#manual-pacing) is off and the start is exact, pass zero as the layer cap to preserve the game’s interval. This gives the driver room to wake the game before the beat while keeping the output step fixed. The driver cap applies only while the driver handles low latency mode. When the [layer takes over](waits.md#reflex-limiter), the beat uses the GPU forecast and keeps the application's minimum interval.
7. `interval = trunc(1e9 / cap)`, or zero. Run the [source cap](rate.md#source-cap) with the arrival as `now`.
8. Find the [holder](waits.md#who-holds-the-game) of the game. Unless that is `Present`, the present does not wait for the deadline. If the holder is `Driver`, the game [tells when it reads its input](waits.md#games-that-tell-when-they-read-their-input), or its token is [active](waits.md#when-the-game-is-held-by-its-own-wait), a present more than three intervals early still sleeps here, until three intervals before its deadline. An active Anti-Lag beat already governs the next input and skips that extra catch-up sleep. An input without an ID can use this beat while `exact` remains false.
9. `delayed` is true if there is a cap, generation is active, and the holder is `Wait` or `Present`. Then the [release controller](waits.md#release-controller) moves the release point later.
10. Decide the [target rate batch](rate.md#grid-of-a-target-rate) from `started` or, without it, from present entry before admission. Count blocked admission past the last slot only for whole outputs measured at present entry, using the time before step 8. Restart the grid when switching timestamp sources. The worker uses the reservation time to decide when outputs can leave.

The present waits for its deadline only if there is a cap, the holder is `Present`, and the deadline is still ahead.

## Early behind other batches

A present is `behind` if it has to wait for its cap deadline, at least one batch is still outstanding when it is sent, and the present mode is not FIFO or FIFO relaxed.

This happens when the GPU is full and a game hands over a frame early. The GPU still works on the frames before it, so this one cannot finish within the cap's interval. [Inside the cap](rate.md#output-times-of-a-fixed-multiplier) its [time budget](output.md#a-fixed-multiplier) would be that one interval. It would lose its generated outputs, and because such a batch is not retainable, the next present would have to wait until all of it was shown. The game would then hand over the next two frames together, and the second one would be early again. Without this rule, a full GPU can stay in that rhythm, in which every second real frame has no generated one.

So a batch that is `behind` is spread, like the batch of a present that is not early. The present still waits for its deadline: the cap holds as before. The next present may leave one batch outstanding. None would let the GPU run dry, and more would only add latency, because a game that is this fast fills every place in the queue.

In FIFO nothing is lost this way, since the worker [waits for every batch](output.md#waiting-for-the-gpu). There the rule would only let the queue grow.

## Submit the source

Normally these submissions go to the game's own queue, inside its present call. With a [separate presentation device](swapchain.md#separate-presentation-device), the same producer submits to that device's graphics queue between two semaphore handoffs. The game still supplies the queue used to track latency, and only the game device consumes its waits and signals its fence.

**The source image.** The game draws into images that the layer owns. A job for the presented image comes from the image ring. If the present has no wait semaphores, the layer first submits an empty batch that signals a binary semaphore of its own (the *bridge*), so that everything after it can wait on the game's earlier work. Each source image has one bridge, with a fence that is waited for before it is used again.

**The source copy.** One command buffer copies the game's image into the generator's input image, with a blit that converts to the generator's format. The generator has two input images and alternates between them. The very first source is copied into both, so it stands in for its missing predecessor.

The submission waits on:

| Semaphore | Value | Why |
| --- | --- | --- |
| The game's wait semaphores, or the bridge | binary | The image must be finished |
| The generator's timeline | The generator's last release | The previous generation still reads the older input |
| The pool's compute timeline | `releases[set]` | The worker must have finished reading this set's images |

Values of zero are left out. All waits block all commands. It signals the generator's timeline with the next source value, and a fence that protects the command buffer. If the driver reports out of memory, the submission is tried once more. If it fails again, nothing was accepted, and the frame is shown without generated outputs.

**The generation.** The generator then submits its own work on the same queue. For a source value `s` and `n` outputs, output `i` signals the timeline value `s + 1 + i`, so each output can be copied as soon as it is ready. A source that only feeds the history signals `s + 1`.

**The game's present fence.** If the present carried a fence, an empty submission signals it now. Everything that it covers has been consumed, because the presented image belongs to the layer.

The transport takes responsibility for that fence as soon as the driver accepts the signal, before it polls a reservation for a real frame. A later placement failure cannot send the fence a second time. Consumption of wait semaphores is tracked separately. Known device loss suppresses the fallback signal.

**The real frame.** If the profile wants [real frames copied on the game's queue](output.md#real-frames-on-the-games-queue), the batch shows its real frame and the game asks for no display time of its own, the copy follows here.

### Which samples are generated

1. If the generator is quarantined after a partly failed submission, generate nothing.
2. Poll the [replacement](configuration.md#replacing-the-generator) of the generator. While the old one drains, generate nothing.
3. If the profile is inactive, generate nothing.
4. The request is the target rate batch's samples, or a [fixed plan](rate.md#fixed-plans).
5. The [recovery state](lifetime.md#recovery) may replace the request: with nothing at all, with an empty plan that only feeds the history, or with one midpoint.
6. Submit. A refused submission enters recovery, and the frame is shown alone.
7. The target rate batch stays valid only if the generator accepted exactly its samples. Otherwise the source is shown after whatever was generated, and the grid continues from the source.

A source with an empty plan counts as history. A new generator needs three of them before it may generate, because its flow uses the previous frames.

## The packet

| Field | Meaning |
| --- | --- |
| Job | The source image and the obligation to give it back |
| Count, images, timeline values | The generated outputs of this batch |
| Times, `capped` | Output times of a fixed multiplier, and whether they were placed inside a cap |
| Batch | The target rate batch, which replaces the times |
| `per_image` | [Start scheduling with the first generated image](output.md#waiting-for-the-gpu) and check later images individually, whether the first image is direct or copied |
| Set, number of sets, `published` | Where the next batch announces itself |
| `fifo` | The output mode is FIFO or FIFO_RELAXED, where every output is shown |
| `refresh_paced` | A complete fixed 2×–5× batch matching the strict FIFO refresh rate. Limits overlap to one outstanding batch and allows submission one refresh early for slots inside the cap |
| `Screens` | The outputs that are [already in their screen images](output.md#ways-into-a-screen-image): the first generated one if it was [drawn there](output.md#acquiring-a-display-image-for-direct-generation), and the real one if it was [copied there on the game's queue](output.md#real-frames-on-the-games-queue) |
| Arrival, source number, epoch | For lateness, for the GPU predictor, and to drop cached copy commands after a replacement |
| Metadata | Present ID, mode and timing request |

[The output chapter](output.md) continues from here.

## The serial path of the probes

No game takes this path. When the layer runs without the launcher, as in the hardware probes of this repository, private queues do all the work: the graphics queue copies the source and the outputs and presents, and the compute queue generates, or the graphics queue if there is no compute queue. The presenting thread hands the complete state to the worker for each frame and takes it back before the next one, so generation and output never overlap.

- The present waits until the worker has returned from the previous frame.
- It submits the game's waits to the private queue, reserves the source, sends everything to the worker, and waits for the cap deadline. If the present carries an ID or a timing request, it also waits until the worker has presented all outputs, so the driver knows the ID before the game can wait for it.
- The worker submits the source copy and the generation itself. For an uncapped source with a known [usual gap](rate.md#usual-gap-between-frames) it waits up to that gap, at most 50 ms, for the last generated image. The moment after that counts as the end of the batch, and it computes the output times from there.
- There is no release token, no release controller, no target rate grid and no display time planning on this path.
