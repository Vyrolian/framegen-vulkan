# Diagnostics

This chapter defines what the renderer reports about itself. None of it may change the timing of a frame: a report that would have to wait is dropped. The code is `layer/surface/trace.rs` and `layer/surface/live.rs`. How to collect and read captures is in the [diagnostics guide](../COLLECT_DIAGNOSTICS.md).

## Log lines

Everything goes to standard error with the prefix `framegen-vulkan:`. At the start of each swapchain the log names the output route with its queue families and format. The model, precision and setup time appear when the [generator opens](generation.md#starting-the-generator). A discarded resize can therefore have a route without a model line. The log also reports cap changes, profile edits, generator replacements and failures. Nothing is logged per frame.

On HDR10 the first direct request can report `path=packed-capable` when lower images allow packed storage. The generator's attachment reports `packed_output=true` when it actually selects that output format. Compatibility mode can use packed private outputs without requesting any extra screen images.

The attachment reports whether GPU timestamps are available for [fixed spacing](rate.md#usual-gap-between-frames) at 2×–5× with the default G1 clock (`g1_timestamps`) or the optional Real clock (`real_timestamps`). For Target FPS, `target_timestamps` reports support for [calibrated generation times](generation.md). These flags describe the setup. An individual query or calibration can still be unavailable. `generation_gpu_trace` reports paired timing availability independently. Its G1 timestamp always refers to the first generated image, even when rate selection measures the last image separately.

The first packet sent to the output worker reports the compute transfer format, dimensions and byte count if it uses a transfer buffer. During a resize, the layer skips empty output and generation summaries for unused swapchains. Retirement checks and error reporting still run.

On a batch failure, `copies` counts worker copies and `handed` counts screen images handed over from bookings, including generated images. Neither is a source frame number. A failed placement timeline wait logs `step=timeline` with its slot and value. Failure to wait for or reset a previous presentation fence logs `step=present-wait` or `step=present-reset` with its slot and image. A failed source release after handoff reports `operation=real-placed-release`. These identify where an error surfaced. A device loss may have begun earlier.

Traces and live readings exist only in the shipped library. The probe builds that the tests use leave them out.

## Trace

`FGVK_PACING_PROFILE` with a value other than empty and `0` writes one line per event to a new file, `~/fgvk-logs/fgvk-rust-pacing-<pid>-<time>.log`. `FGVK_PACING_PROFILE_LOG` names another absolute path, or `stderr`. The folder must belong to the user and be closed to others. An existing file is never opened.

The output worker puts records into a queue of 2048, and a thread of its own writes them. If the queue is full the record is dropped and counted. On a normal close, the writer includes a nonzero drop count in the file. The file ends after two million records.

| Event | Fields |
| --- | --- |
| `source` | Source number, application entry time, Reflex frame ID and process-local swapchain key, including sources without output. An optional `anti_lag_ns` dates the end of FGVK’s Anti-Lag input wait on the host clock. Managed sources also report `separate_device` and `anti_lag_target` (0 or 1) and the cumulative `overlapped_submissions` when enabled. |
| `simulation` | Swapchain key, Reflex frame ID and the time when the game marked its simulation start |
| `reflex` | Low latency, boost and shortest frame in microseconds, as they were asked for. Only when they change |
| `wait` | What the layer's own wait knew when the source arrived, see below |
| `sleep` | Start of each `vkLatencySleepNV` call |
| `reflex-wake` | Swapchain key, matching sleep start, time before the layer hold, planned hold duration and time just after the hold |
| `output` | Source entry and admission times, scheduled slot, display time, copy begin, return of the acquire, return of the copy submission, begin and end of the present call, result, whether feedback was asked for, `application_mode` and `output_mode` as Vulkan present mode numbers, and the number of skipped generated images on the real output |
| `presented` | Time on screen, clock, refresh period, flags, sequence number |
| `output-stall` | Worker step, start and end on the monotonic clock and duration in ns. Join to `output` by context and ordinal. |
| `swapchain-hold` | A guarded call held the swapchain lock for at least 1 ms. Includes context, Vulkan command, begin, end and duration in ns. |
| `marker-stall` | A lower `vkSetLatencyMarkerNV` call lasted at least 1 ms. Includes context, marker number, Reflex frame ID, begin, end and duration in ns. The worker can use the swapchain during the call. |
| `discarded` | The compositor never showed it |
| `generation-gpu` | With `FGVK_PACING_PROFILE_GPU_SPLIT`, the source copy start and end ticks and G1 completion tick, tick period, generated count and worker readiness time |
| `copy-gpu`, `calibration` | With `FGVK_PACING_PROFILE_GPU_SPLIT`, GPU ticks of each measured copy and, when supported, pairs of GPU and host time |
| `surface-end` | Feedback that was still missing at the end |

`context` counts swapchains in the process. `source` and `ordinal` name the output, `generated` tells its kind. Host times are `CLOCK_MONOTONIC` in nanoseconds, zero if unknown.

The saved log analyzer keeps the context with the most source samples in an overlap, breaking ties by lower context ID. It keeps sequential swapchain lifetimes. Presentation timestamps on another clock break the screen timing series and are excluded from the chart, duration and displayed FPS. The game and output samples still count. When the feed did not observe a submission, `first_ns` is zero even if the estimator used the handover time.

Join `generation-gpu` to `source` by `context` and `source`. The GPU writes `source_copy_begin_ticks` before the barriers and copy from the application image, `source_copy_end_ticks` after that copy and `g1_end_ticks` after generating the first image, including a direct image. Subtract the ticks before multiplying by `period_ns`. Use `calibration` to map each timestamp to the host clock. `worker_ready_ns` is when the worker checked the completed work, which may be later than GPU completion. For a batch waiting for all outputs this is the batch observation. `count` is the number requested from the generator. Empty batches, timeouts, missing queries and unsupported paths can leave gaps. Live readings alone do not enable these queries.

On the mixed producer, `entered_ns` marks entry to the game's present before the layer waits for an output set. The existing `arrival_ns` is sampled after [admission](frame.md#admission). Their difference includes any wait and the initial bookkeeping of the call. Use `entered_ns` for the game's present cadence when available. In watch mode both times refer to the first observed present of the group.

For worker-paced output, compare `started_ns` (entry to the presentation path, including its locks) with `scheduled_ns` (the output slot). The [acquire and copy](output.md#copy-and-present) can run early, so `copy_begin_ns` and `copy_submit_return_ns` can precede the slot. The interval from copy submission to present can include a deliberate wait. A timely present alone does not establish that the compositor had a ready buffer.

With pacing logging enabled, a worker that starts at least 1 ms late or spends at least 1 ms presenting reports up to six steps lasting at least 1 ms. The timer for `slot_watch` and `slot_sleep` counts only time past the slot. Direct handoff, reservation, queue and swapchain lock acquisition, Wayland feedback and the lower Vulkan calls have separate markers. `driver_acquire` covers the reservation's image request and `driver_present` covers the lower present call after both locks. Times include any interruption of the thread. Short steps can add up to a delay without any one of them crossing the threshold.

To identify a competing call, match `reserve_swapchain_lock` or `present_swapchain_lock` to a `swapchain-hold` on the same context by overlapping time intervals. The hold begins after the caller takes the lock and ends just before it releases the lock. The record is sent after release, so use the timestamps even if the lines appear in reverse order. Time spent waiting to acquire the lock is excluded. A long hold can include a thread interruption inside the call.

`presented` and `discarded` need `FGVK_PACING_PROFILE_WAYLAND` as well. The trace then asks for feedback with every present.

For `reflex-wake`, match `sleep_ns` to the `sleep` timestamp. The interval up to `ready_ns` includes the driver's work, application time before the semaphore wait, the successful wait and matching it to the sleep. At that point the layer has released its swapchain locks. `hold_ns` is the duration requested by the [start policy](waits.md#the-beat-of-a-target-rate) at the decision time, bounded by the application's timeout. It can be zero. `returned_ns - ready_ns` measures the actual time around the layer's hold, including any scheduling delay. The remaining time to the next `simulation` on the same `chain` is separate. A failed or unrelated wait emits nothing. A wait consuming several swapchains' sleeps still uses the latest deadline and omits the ambiguous measurement. The layer takes no additional timing samples for this record when capture is off.

`wait` is written while the layer holds the game itself ([waits](waits.md)). `ready_ns` is the hand-over without the time in which the driver blocked it. `first_ns` is the first submission with commands for the source on the game's presenting queue. Work on another queue can start earlier. `dry_ns` is the latest time a submission found this queue drained, or present entry if a hold after submission ended with all tracked work complete. This is an observation time, not the exact GPU completion time. `returned_ns` is when the game went on after its wait and `release_ns` the release predicted for that moment. The values of `held` are 0 for no sleep, 1 for the predicted release and 2 for the cap deadline alone. `end_ns` is the end of the newest finished batch, which belongs to the source `behind` places before this one.

## Only watching

`FGVK_WATCH=1` makes the layer a mere observer of the presents that reach it. It then generates nothing. The device stays [native](layer.md#device), without private queues, so that a layer above finds the queues as the driver offers them. Every call goes on unchanged, and present timing is not hidden. Only the trace and the live readings follow the presents of each swapchain.

`generated` is set for a present with `VkSetPresentConfigNV` and without a present ID. It belongs to the next present without that mark, which has the same `source` number. The Reflex frame ID comes from the markers that are set around each present, or from the present ID if there are none. When the real image supplies the first ID of a group, it identifies the existing source and preserves its first arrival time.

`arrival` is the first present call of a source, because this layer cannot see when the game presented. Slot, display time and copy times stay zero.

## Keeping Reflex off

`FGVK_REFLEX=0` keeps the driver's low latency mode off, whoever asks for it, for a comparison without it. The layer passes every request on as "off", and a sleep returns at once. The driver's Anti-Lag stays off in the same way, and the layer does not hold a game in that call. This works with and without watching.

`Reflex Target FPS prediction active=true` records a successful handoff from the driver. A return to driver control reports `active=false`. The capture retains the application's mode request. During takeover, `wait` can report a predicted release and its matching simulation start.

## GPU mismatch

When a profile requires a different GPU, the layer publishes a private `fgvk-live-<uid>-<pid>-<time>.gpu` file in the Live runtime directory. The first line is `fgvk-gpu-mismatch-v1 <profile-id>`, using the same profile hash as the queue report. The next two lines give the actual and required Vulkan device names. This works independently of timing capture.

The device holds an exclusive file lock from its first successful swapchain creation until its last swapchain closes. The UI checks ownership and the lock before showing a warning for the corresponding profile. A crash releases the lock, so the UI ignores any leftover file. Normal teardown removes the marker. No per-frame polling or writing runs in the game.

## Live readings

The optional pair of `fgvk-live-submit version=1` lines follows the two statistics lines. Each carries the same context and period, an `unreliable` bit and `midpoint` and `multi` percentiles in microseconds. Submission spacing uses present call start times in ordinal order independently of presentation feedback. Incomplete groups are excluded. This measurement survives a compositor discard because the present call happened.

An optional `fgvk-live-host version=1` line for each context and period reports counts of usable displayed midpoint, multi-output spacing, real gap change and application latency samples in `mid`, `multi`, `gap_count` and `latency`. The two timing triples use the host monotonic clock. The `gap` series measures the absolute change between consecutive intervals at real present calls to the driver. The `delay` series measures the time between application present entry and the corresponding real present call to the driver. Missing or reversed entry times give no sample. Saved logs use `entered_ns` and `started_ns` directly for this measurement. Neither series estimates screen time.

An optional `fgvk-live-antilag version=2` line carries the context, period, `submit_count`, `screen_count` and the `submit` and `screen` triples in microseconds. The panel still accepts version 1 without counts. The hover details in Live readings and saved logs give known counts separately for each endpoint and period. With known counts, p95 and p99 need at least 20 and 100 observations respectively, so the upper tail contains at least one observation. Both start at the end of the layer's [Anti-Lag input wait](waits.md#games-that-tell-when-they-read-their-input). The estimates use the real output only. Submit ends at the lower present call and screen at the validated presentation time. The saved analyzer uses the source context, number and matching entry time. Neither estimate uses Reflex IDs or substitutes for simulation latency.

The writer checks feedback in request order, including the latency attached to each request. When a display time predates the request on the compositor clock or fails to increase, the writer removes the suspect display midpoint, spacing, real gap change and latency samples from both histograms. This exclusion reaches back only through the current five-second window and stops at the last change of VSync or zero-copy flags. The writer resumes display timing after five seconds without another invalid time or when either flag changes. Earlier reliable measurements remain visible as Partial.

The saved log analyzer checks monotonic display times against present start and presentation order. It applies the same five-second exclusion on both sides of each fault, stopping at changes of VSync or zero-copy flags and swapchain boundaries. Saved logs use present start times for this window. Live uses the writer's observation times, so the exact boundary may differ. Both paths retain displayed and lost counts, average FPS, feedback flags, GPU copy timing and submission statistics. Neither changes the pacing policy.

For managed swapchains, **Game** shows the application's requested mode. **Real** and **Generated** show the output mode used for pacing, including a [Mesa override](swapchain.md#mesa-present-mode-overrides) when detected. The layer infers that mode from the driver, setting and surface support. Presentation feedback alone cannot establish which mode the driver used. For example, `application_mode=1 output_mode=2` in a pacing log means the game requested MAILBOX and the worker used FIFO. Older logs lack these fields.

The renderer resolves live capture at instance creation. An explicit `FGVK_LIVE_READINGS=0` or `1` takes priority over the selected profile’s `live_readings` flag. For older configurations the launcher marks its own `FGVK_LIVE_READINGS=1` with `FGVK_LIVE_READINGS_DEFAULT=1`, so it applies only when the profile omits the flag. Live capture is independent of saved pacing logs.

With live capture enabled, the renderer keeps a small file in the user's runtime folder that the settings window reads. The writer selects the busiest swapchain in each one-second window and keeps separate histories for up to eight recently used swapchains. Changing the generation multiplier, including switching Off, resets that swapchain's history. A process that stops presenting marks its file as idle.

A managed window can also report `fgvk-queues-v1 <context> <profile-id> <gpu-id> <output> <copies> <buffer> <auto>` immediately after its pacing summary. Profile and GPU identifiers are 64-bit FNV-1a hashes of the UTF-8 names. A missing GPU name uses zero. The renderer reports the selected route, real copy queue preference after fallback and worker buffer flag (0 or 1) at swapchain creation. The low three bits of the final field indicate Auto for output, copies and buffer respectively. Individual frames can still use fallback copies. Global settings shows the latest running route if the reported profile is in this configuration, regardless of the profile open in the editor. Only a matching GPU can override a hardware preview.

An optional `fgvk-device-v1 <context> <game|separate> <off|count> <anti-target>` line follows the queue report for the same context. The count records successful submissions between presentations since swapchain creation. Zero means enabled without a successful overlap yet. The last field is 1 while the Target FPS clock controls Anti-Lag input, with or without frame IDs. Live readings and Global settings show only a matching report. Older snapshots omit these details.

Each snapshot adds a pair of `fgvk-live-stats version=1` lines for the same context, one for `session` and one for `recent`. The latter covers the last five seconds at the writer with a ceiling of 32,768 observations. The UI checks the pair and falls back to the original summaries and `fgvk-live-latency version=2` means for older renderers. Each timing field holds median, p95 and p99 in microseconds or a dash. Session histograms use one-microsecond bins through 1,024 µs, doubling the bin width every 512 bins after that. Percentiles interpolate between adjacent ranks.

FPS divides the number of intervals by the span of their timestamps. Game FPS uses source presents and displayed FPS uses compositor times. The panel distinguishes output calls, skipped generation and confirmed compositor discards. The snapshot retains the zero-copy and VSync percentages for compatibility. Live shows the most recent matched presentation in the current window as two indicators above the table. The zero-copy bit indicates direct scanout and a clear VSync bit indicates tearing. Neither is proof of a physical display state. An idle window or one without matching feedback shows dashes. The saved log table omits these live indicators. Only complete consecutive displayed real–generated–real sequences contribute midpoint errors. Longer groups use evenly spaced targets in a separate series. The absolute change in adjacent real-frame intervals follows displayed real frames. Unresolved feedback may delay ordering for up to a second. Missing records break the timing sequence without creating a loss.

If the worker skips part of a generated batch, the surviving images have their original interpolation positions. Live excludes that incomplete group from both spacing series while keeping the skip count and real-frame gaps. The skip follows its source through any outstanding feedback for earlier outputs. The real output also carries the count so a missing skip event cannot turn a partial batch into a midpoint. The saved viewer applies the same exclusion and pairs simulation markers with only one source on the matching swapchain. Old captures lack the extra fields. Live retains up to 256 expired request IDs so a late callback can count once toward displayed or lost frames without reconstructing the interrupted sequence.

The live table and the common part of the saved log table keep their row order when samples disappear, including during timing exclusions. They show medians and keep p95 and p99 rows for displayed midpoint error and real frame gap change. Hover details carry available sample counts, excluded timing warnings and additional percentiles.

Live shows latency for real frames only, keeping the simulation and application series separate. Legacy snapshots still carry both roles. The writer matches GPU query results to real output ordinals in the same context. A real copy on the graphics queue can report before its output. The writer holds those early results separately from pending worker copies and counts each real copy once. It converts the tick difference to nanoseconds using the device period. Live alone enables timestamp queries only on real copies, without host calibration or a saved capture. Collecting a query follows the existing completion check for its copy and never adds a wait. Unsupported or incomplete data stays unavailable.

The graphics and compute families must expose 64 valid timestamp bits. A separate copy queue must have 32 to 64 valid bits. Mesa transfer copy times exclude the final layout transition on compute. Its elapsed ticks use the counter width so a wrap during a copy still gives the correct duration. When calibration is available, the detailed trace places a shorter counter near the latest device clock sample. A dedicated transfer queue needs host query reset. It runs after the old copy fence signals and before each measured submission, including command cache hits. Other queues reset their queries in the command buffer.
