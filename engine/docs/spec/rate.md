# Rate control

This chapter defines how fast the game may run, how many outputs each source brings and where to sample between two sources. Each swapchain has one `rate::Rate` in `fgvk-policy`. Its caller, `Live::reserve` in [the frame path](frame.md#reserve-a-source), supplies timestamps, reads the display and performs the waits.

`Rate::limit` selects the source cap and records the source timestamps and grid limits in a `Goal`. After any catch-up sleep, `Rate::resample` consumes that same goal to plan the batch and publish the next beat. A present mode change uses the fixed route for this source and stops the beat. The explicit free grid leaves the beat alone.

Read [the conventions](README.md#conventions) first. Divisions truncate, and `a ⊖ b` is a subtraction that stops at zero.

The formulas below use the factory defaults. The profile’s [manual controls](../CONFIGURATION-REFERENCE.md#manual-pacing) change only the named decisions. In the multiplier search a manual divisor bypasses trials and is raised to the minimum required by the game cap. A zero probe interval skips downward trials. The selected cap tolerance applies to both multiplier tests and whole-source timing. With the long history or grid lock disabled, the free grid skips the ratio lock. With the short history disabled the target supplies the fallback interval. A zero hitch threshold retains only the pause test. Disabling admission correction makes the counted wait zero. Disabling rounding error decay leaves the bounded remainder intact.

## Source cap

`SourceClock` holds at most one active rate: `hz` and `next`, the earliest return of the next present.

`schedule(now, hz, change)` returns when this present may return, and by how much it is late:

```text
seconds = 1.0 / hz                      (f64)
period  = trunc(seconds * 1e9)          (ns)
if hz is not finite, hz <= 0, period == 0 or period > i64::MAX:
    forget the active rate; return (at = now, late = 0)

boundary = next                                       if hz equals the active hz
         = next + trunc((seconds - 1.0/old_hz) * 1e9) if the rate changed and change == PreservePhase
         = now                                        otherwise
at   = max(now, boundary)
next = at + period          (forget the active rate if this overflows)
return (at, late = now ⊖ boundary)
```

Consequences that an implementation has to keep:

- The first capped present returns at once.
- A late present returns at once and starts the next period from its own arrival. Missed time is never caught up with a burst.
- The phase change is one truncation of the difference of two reciprocals, not the difference of two truncated periods.

## The effective cap

`AutoCap::step` runs once per present and combines three limits: the user's cap, the display and the target rate. Without a cap at the display rate, FIFO would block the output thread, and other modes would replace images nobody saw.

Inputs: `user` (whole FPS, 0 for none), `per_source` (the least outputs that every source brings), `target` (outputs per second, if set), `eligible` (generation is active).

```text
if refresh is known:   read it again when presents >= 64 and presents % 240 == 0
if refresh is unknown: read it again when presents < 64 or presents % 8 == 0
presents += 1

shown = min(refresh, target)     if both are known
      = target                   if only the target is known
      = refresh                  if only the refresh is known and per_source >= 2
      = none                     otherwise
ceiling   = shown / per_source
automatic = eligible and ceiling exists and (user <= 0 or user > ceiling)
cap       = ceiling if automatic, else user
change    = PreservePhase between automatic caps and when crossing an unchanged user limit with an active target, otherwise Restart
```

Keeping phase avoids granting a free frame at the edge of a cap trial. With a target, if successive refresh reports round to periods within one nanosecond, keep the slower rate so that rounding noise cannot continually restart the grid and search.

A refresh rate counts as known only from 20 to 1000 Hz. [Output times](output.md#what-the-display-reports) describes where it comes from.

## Outputs per source

The multiplier is fixed at 2 to 5 without a target. With a target it follows from how the game reports its frames:

| Situation | Outputs per source | Source cap |
| --- | --- | --- |
| No target | The profile's multiplier | Display rate ÷ multiplier, or the user's lower cap |
| Target, and the game uses the Reflex sleep call | 1 to 5 | Target divided by the [whole divisor](#even-real-frame-spacing). If no divisor fits, respect the user cap as described under [the beat](#the-beat). |
| Target, without that call | [The lowest multiplier](#lowest-multiplier-for-a-target) that reaches it, 2 to 5 | Target ÷ multiplier, or the next faster cap during a trial, subject to the user limit |
| Target, and `FGVK_TARGET_GRID=1` | As many as the grid needs | Target rate |

The multiplier and the grid for a source use the same known refresh rate. Before the wait, limit the target to that refresh rate and choose the divisor once. The automatic cap can pick up a newer display limit during this present. Keep the original grid and divisor decision for this batch.

### Even real-frame spacing

Target FPS keeps the target and favors a whole number of outputs per real frame. At a target of 170 with a user limit of 82, the smallest whole multiplier that can supply the target is 3. The cap becomes 170 ÷ 3. Any game or GPU stall can still change individual intervals. Fixed multipliers and the explicit `FGVK_TARGET_GRID=1` override have their own rules.

Find the first `d` from 1 to 5 with `target <= user * (1 + target/1e9) * d`. The extra nanosecond accounts for refresh period rounding. An unset user limit gives 1. With exact Reflex starts, use `d` as the cap divisor and stay on the output beat. If no divisor fits, keep the user limit and respect the five-output limit.

When a divisor fits, the [even grid](#even-grid) reserves the last available slot for the real frame, even after a late Reflex start.

For the [multiplier search](#lowest-multiplier-for-a-target), the minimum is `max(2, d)` or 5 when no divisor fits. Immediately raise a multiplier below this minimum. Enforce the minimum after a target change, a failed raise and during trials. The whole-output clock still fills individual slow intervals and uses the existing recovery and timeout rules.

### Lowest multiplier for a target

`Lowest` finds the smallest multiplier that still reaches the target, because fewer generated outputs mean more real frames. A cap hides how fast the game could run, so the only way to learn that a lower multiplier would do is to try it.

The search uses 2 to 5 outputs per source and measures 16 intervals at a time. Allow one percent extra to match the held-cap tolerance. Define `budget(m) = m + m / 100` in floating point. `SHORT = 5` windows, `HITCHES = 2`, `PAUSE = 250 ms`, `CHECK = 3 s`, `PATIENCE = 5 s`, `LONGEST = 80 s`, `PROOF = 4` windows.

Keep the current multiplier `m` (initially 2), `since`, the window, `settling` (initially true), `probing`, an optional `raise`, `short` (consecutive windows that fell short), `refused` (no raise before this time) and `refusal` (initially `PATIENCE`). A probe is viable when `m` exceeds the minimum. Cancel any probe that has become impossible.

Call `source_capped(now, target, user)` once per source while a fixed multiplier serves the target.

1. A target change or a multiplier below the minimum resets `raise`, `refused` and `refusal`. For a lower target choose the smallest multiplier from 2 through `m` that can still cover it at the old capped source rate. Otherwise keep `m`. Call `change` with the result raised to at least the minimum. `change(m)` sets the multiplier and `since = now`, empties the window, clears `probing` and `short`, and sets `settling`.
2. An interval of zero or longer than `PAUSE` empties the window, cancels the probe and ends the step. The first source does the same.
3. Collect the interval. Continue only when 16 are there, then empty the window. If `settling`, clear it and end the step, since that window still holds frames from before the change.
4. Sort the window and take the mean of the 14 shortest intervals. The longest two say more about loading than about speed.

```text
needed = mean * target / 1e9          outputs that one source has to bring
rate   = m * 1e9 / mean               outputs per second at this multiplier
short  = needed > budget(m)
```

5. After a probe, clear `probing` and set `since = now`. If `needed <= budget(m - 1)`, call `change(m - 1)`, clear `settling`, and immediately probe again if viable. End the step on success. A failed trial keeps the existing multiplier. A `raise` under evaluation has to earn at least half of what the added outputs alone would bring.

```text
promised = raise.rate * m / raise.from
fails    = short and rate < (raise.rate + min(promised, target)) / 2
if fails and the window before also failed:
    refused = now + refusal;  refusal = min(2 * refusal, LONGEST)
    change(max(raise.from, minimum)) and end the step
raise.failed = fails;  raise.windows -= 1
if raise.windows > 0 or fails: keep at least one window left; end the step
forget the raise;  refusal = PATIENCE
```

6. Count consecutive short windows in `short` (reset by a window that is not short).
7. Raise the multiplier after five short windows if `m < 5` and `now >= refused`. Use the first higher multiplier satisfying `needed <= budget(multiplier)`, or 5. Remember `raise = (from m, rate, windows = PROOF, failed = false)`.
8. In a window that meets the rate, start a viable probe if `m > 2` and at least `CHECK` has passed since `since`. While probing, divide the target by `m - 1` for the source cap and admission correction. The plan retains capacity for `m + 1` outputs up to the normal limit. Only the worker path with target resampling relaxes the cap.

Why a raise has to prove itself: a game that waits for the very frame it presented slows down with every output in between. There a higher multiplier costs game frames and adds few outputs.

## Fixed plans

A plan is an ascending list of at most four sample times between 0 and 1, where 0 is the previous source and 1 is the current one. For `n` generated outputs the samples are `(i + 1) / (n + 1)` as `f32`, for `i` from 0 to `n - 1`.

A fixed multiplier `m` asks for `m - 1` samples, limited by the capacity of the running generator.

## Grid of a target rate

`resample::Grid` decides which outputs one source interval brings when a target rate is set. It keeps the last 33 source times and returns a `Batch`.

The source time is the frame start reported by the Reflex beat when available. Otherwise it is entry to the game's present, before [admission](frame.md#admission). Dating a steady game only after admission can turn two 11.76 ms intervals into 15.36 and 8.16 ms, producing three outputs then one at 170 Hz. A wait can also delay the next frame of a game that starts work when the present returns. [Whole multiples](#whole-multiples) account for both effects. The source cap and release controller still run on the reservation clock.

| Field | Meaning |
| --- | --- |
| `samples` | The generated outputs, as times between the previous source and this one |
| `real` | The source itself is shown after them |
| `step` | The distance between neighbouring outputs, also across batches |
| `span` | The length of this source interval |
| `early` | How far the first output lies behind the earliest one that this interval could have shown. Signed |
| `restart` | Unrelated to the outputs before it |
| `exact` | The grid uses simulation starts. A separately capped Reflex source still uses the shorter whole-output display window. |

`mean(n)` is the average over the last `min(n, available)` intervals. `target_step = trunc(1e9 / target)`.

### Restart

A source restarts the grid when the target, timestamp source or whole-output mode changes, its interval is zero, or its interval is longer than `longest`.

```text
longest = clamp(3 * mean(8), 50 ms, 250 ms)    with more than 8 arrivals
        = 250 ms                               otherwise
```

A restart forgets all arrivals but this one and all state below, and shows the real frame alone with `step = span = target_step`.

### Whole multiples

This is the normal mode without the Reflex sleep call. It also applies when a Reflex game has a separate source period. Every source ends on its real frame. `M` is the current multiplier and `D` the cap divisor, normally `M` and `M - 1` during a trial. A separately paced Reflex source uses 5 for both, measures simulation starts and ignores admission waits. `carry` starts at zero.

If [admission](frame.md#admission) blocks on a whole batch, the worker reports that batch's final scheduled slot. Count only the part of admission past that slot. Time before the slot can include genuine GPU work. The sample at the beginning of reservation excludes the later sleep for a present more than three intervals early. Without a blocking receive or a final slot, `wait` is zero.

A wait on the previous frame can explain part of a long interval. A wait on this frame can absorb part of a short one. For counting outputs, use the interval closest to `D * step` within those bounds. Otherwise a full output queue can delay the game, cause another output to be generated and keep the queue full.

```text
most    = min(M + 1, min(capacity, 4) + 1)
capped  = D * target_step
usual   = mean(32), or capped if unknown
held    = |usual - capped| < capped / 100           the cap holds the source
slowest = usual / D if held, else mean(8) / most
step    = max(target_step, slowest)

wait    = admitted ⊖ max(entered, last_slot)         when blocked with a final slot
least   = elapsed ⊖ previous_wait
most_ns = elapsed + wait                            saturating at the largest u64
covered = clamp(D * step, least, most_ns)
due     = covered + carry_before
outputs = clamp((due + step/2) / step, 1, most)
carry   = clamp(due - outputs * step, -step/2, step/2)
if held: carry -= carry / 8                         settle where jitter cannot add an output
samples = i / outputs for i in 1 .. outputs-1
real    = true
early   = 0 if held, else step/2 - carry_before
exact   = false for the display clock, including separately paced Reflex sources
```

The interval bounds use unsigned nanoseconds. `due` and the arithmetic with `carry` are signed, with division truncating toward zero. Without admission waits, `covered = elapsed`. A genuinely slow game still gets credit for every nanosecond beyond the previous wait. The measured `elapsed` still determines the history, restart, beat and batch span for readiness. The even grid and exact source times skip this correction.

A cap always holds a little below its rate. Following the measured interval instead of the nominal one keeps the display from running out of images again and again.

### Even grid

This mode lays evenly spaced points over the game's own time. It applies to Reflex starts aligned with the output beat and to `FGVK_TARGET_GRID=1`. `last` is the time of the last output relative to the latest source, so it is zero or negative before a step.

First choose the step and whether sources divide into it evenly:

```text
limited = mean(8) / M_max                             M_max is the profile's 5
if limited > target_step:  locked = true; return (limited, even)
if exact:                  return (target_step, not even)

mean   = mean(32)
whole  = max(1, (mean + target_step/2) / target_step)
error  = mean / (whole * target_step) - 1.0           (f64)
steady = steady + 1 if |elapsed - whole*target_step| <= target_step/4, else 0
slack  = 2 if locked, else 1
locked = -0.0025*slack <= error <= 0.005*slack  and  steady >= (1 if locked, else 16)
return (mean / whole, even) if locked, else (target_step, not even)
```

Then place the points:

```text
near   = step / 8
first  = last + step
points = 0                                   if span + near < first
       = (span + near - first) / step + 1    otherwise
end    = first + step * (points - 1)
meets  = points > 0 and |span - end| <= near      a point stands for the source
```

If the interval divides evenly, or it has more points than the generator can fill, end on the source and divide what is left:

```text
left  = span - last
parts = clamp((left + step/2) / step, 1, capacity + 1)
add points at last + left * i / parts for i in 1 .. parts-1
real = true;  early = 0;  last = 0;  met stays as it is
```

Otherwise use the grid's own points:

```text
add points at first + step * i for i in 0 .. points-1, without the last one if meets
real  = meets
met   = met + 1 if meets, else 0
early = clamp(first, 0, step)   unless exact and met >= 16, then 0
last  = (end if points > 0, else last) - span
```

A point is added only if it lies more than `near` after the previous source, which was already on screen, and only up to the capacity. Its sample is `point / span`.

For exact simulation starts with a [whole divisor](#even-real-frame-spacing), keep the output count, deadlines and next grid point. Leave an empty batch empty. If the last slot held a generated image, replace it with the real image and distribute the remaining samples evenly. If the last slot already held the real image, keep the grid samples for FIFO, FIFO_RELAXED or a manual cap. Otherwise distribute them evenly.

Even spacing uses the [fixed plan](#fixed-plans) for `n - 1` generated samples when there are `n` outputs including the real image. A single generated image therefore represents the midpoint even when both simulation markers arrived slightly late.

If the outputs of a batch were not shown as planned (recovery, warm-up, a refused submission), set `last = 0`: the source was shown instead.

### The beat

Normally the Reflex beat aligns game starts with the output grid. A manual limit of 1 to 3 FPS exceeds the 250 ms beat budget, so it leaves the normal limiter in charge. If no [whole divisor](#even-real-frame-spacing) fits and the user cap does not divide the effective target exactly, pace known starts at `ceil(1e9 / cap)` nanoseconds instead. The first start without a prior beat is immediate. Later starts use the greater of now and the previous start plus this period. A late start therefore does not miss a whole extra period. Use [whole outputs](#whole-multiples) to fill the display slots.

For all other sources with an active Reflex beat, publish the following schedule.

```text
origin = latest source + last            the last output on the grid
step   = trunc(1e9 / target)
least  = trunc(target / max(cap, 1) + 0.95)       beats from one frame to the next
```

In FIFO and FIFO_RELAXED with a whole divisor and exact simulation starts, remember the time from simulation start to entry into present, before admission can block. After planning this batch, if that time grew by at least one source period (`step * max(least, 1)`) at the same pace, move `origin` and `last_start` to the current present entry minus the previous duration. Restart the sampling history there for the next source. This removes the stall from the next sampling interval and delays the next game start relative to the old schedule. The current batch and earlier queued outputs are unchanged. A source restart, a missing or invalid start, a different pacing path or a start already issued for a later frame breaks the comparison.

The manual wake cutoff is measured in 256ths of a step, at most 16. Zero also suppresses the adaptive allowance. The wake advance and extra allowance can be scaled down separately after calculating their upper bounds. Turning off even interpolation retains measured sample positions for batches already ending on real frames. It leaves the frame count and deadlines unchanged.

`Beat::start(now)` uses the ordinary cutoff with `extra = 0`. For an uncapped, non-FIFO target with exact simulation markers, `start_with_markers` can accept a slightly later wake on the same beat. This only applies when `least = 1` and the user has set no base FPS limit. A game can still call Reflex sleep when its low latency mode is off.

When the [layer controls the Reflex wait](waits.md#reflex-limiter), compute the ordinary start first, including its cutoff and marker allowance. For `least = 1` on the grid, a later GPU forecast can choose a later slot. Round the distance from the ordinary grid point to the nearest whole number of steps, with ties going to the earlier point. Apply marker lead to the chosen point and keep the ideal point for subsequent frames. A proposal may only delay the ordinary start, must fit the actual wait timeout and must stay within the 250 ms prediction bound. Otherwise use the ordinary decision. A forecast never changes a failed semaphore wait into a successful one.

Measure the time from the scheduled release of a successful wait to the game's actual simulation marker. Use the shortest and longest of the last `target_wake_history` measurements at the same step (1 to 8, default 8). An incomplete window contributes zero. The [even grid](#even-grid) accepts a marker within `step / 8` of its slot. Reserve half that window for the ordinary wake cutoff and enough of the rest for the longest observed delay. Allow at most half the smaller of the remaining room and the delay common to all samples. With `target_late_grace = false` the extra allowance is zero. With `target_early_wake = false` the advance is zero. Both switches default to true.

When the successful wait comes more than a step after the previous slot and misses the cutoff, leave time for the game to reach its next simulation marker. Shorten only the portion of the hold beyond half a step, by at most the shortest measured handoff. Reduce that advance by the time the previous marker spent past its slot, within a budget of `step / 16`. Keep the full hold for a game already ahead of its next slot or without a previous slot.

```text
extra = min(shortest, (step/16) ⊖ longest) / 2     when eligible and target_late_grace, else 0
lead  = 0
if eligible and target_early_wake and last_start exists and now ⊖ last_start > step:
    lead = min(shortest, (step/16) ⊖ (previous_marker ⊖ last_start))
due = max(now ⊖ (step/16 + extra), last_start + max(least, 1)*step - step/2)
at  = the first moment >= due that is a whole number of steps from origin
if at > now + 250 ms:  forget last_start; return now
last_start = at
at = max(now, at)
return at ⊖ min(lead, (at ⊖ now) ⊖ (step/2))
```

The extra allowance is bounded by `step / 64`. At 160 FPS this is at most 97.656 µs. A newly accepted wake returns at once. A later wake still targets the next eligible beat. Both adjustments save the original beat, so neither accumulates. The display schedule and interpolation use the actual simulation marker as before. [Waits](waits.md#the-beat-of-a-target-rate) describes how the game is held.

## Usual gap between frames

`Steady` in `policy/src/steady.rs` estimates the usual frame interval from completion times. The output worker keeps one instance per swapchain. The default interval source is G1, the first generated image.

State: `at` (when the last batch finished, or unknown), the latest 32 `gaps`. Estimate the usual gap from the most recent `cadence_history` of these (1 to 32, default 4), using all available samples until the window fills. Zero disables the estimate and leaves the cap as the only source of spacing. The fallback for missing measurements uses a separate window (default four, zero disables it). Clearing observations preserves the configured window.

- **A batch finished** at `t`: if `at` is known, `gap = t - at`. A gap of zero, or longer than 250 ms, is a pause and forgets all gaps. Any other one replaces the oldest of the four. Then `at = t`.
- **A batch whose end is unknown**, or that was not finished in time: `at` becomes unknown, the gaps stay. The next batch then only sets the reference time.
- **A present without generated outputs**, or one of a target rate: forget everything.

```text
median = middle of the known gaps (mean of the middle two)
usual  = mean of the gaps that are at most 2 * median        whole numbers, cut off
```

A longer gap is a hitch and says nothing about the pace. The outlier threshold multiplies the median, with zero including every valid sample. There is no `usual` until one gap is known.

**Real interval source.** With `pacing_interval_source = 1` and history enabled, a complete fixed 2×–5× plan on the caller queue in IMMEDIATE or MAILBOX uses consecutive GPU timestamps at the end of the source copy. Both ends come from the GPU. A missing sample falls back to host observations and breaks the device pair. The first output must still be ready before scheduling. FIFO, FIFO relaxed and Target FPS keep their existing clocks.

**Which time counts.** The end that the worker saw while it waited for this batch, otherwise the one that it noted for this batch while it [showed an earlier one](output.md#watching-for-the-ends). If it has neither, the end is unknown. It must never be the time at which the worker got to the batch: in a queue that time follows the outputs, the outputs would follow themselves, and every slow output would make the next ones slower.

For a [fixed batch using per-image waits](output.md#waiting-for-the-gpu), use the worker's observations when it saw the first generated image finish on two consecutive sources. If it missed either end, use [GPU timestamps of the first generated image](generation.md) for both ends. Subtract consecutive 64-bit ticks with wraparound, multiply the difference by the device timestamp period and round to the nearest nanosecond. Apply the same pause and history rules as for host intervals. Never subtract times from different clocks. A GPU sample clears the missing-measurement counter. A timeout breaks both pairs.

When the query is unavailable, use host observations. Prefer an observed first image. An isolated missed first image interrupts the pair. If the preceding first-image timestamp was also unavailable, use a watched batch end when available. Compare only timestamps of the same kind. With alternating host observations the observation two sources back matches the current one. Use half that span. A pause or missing timestamp breaks the pair.

On the host path only, after `pacing_fallback_history` consecutive source intervals without a measurable gap (default four, zero disables), divide the elapsed producer admission time by that interval count. If the result is at least 1 ms per output and at most 250 ms in total, and the usual period is unknown or longer, replace stale history with this one estimate. Repeat over disjoint intervals until measurements resume. The lower bound is 3 ms at 3×, 4 ms at 4× and 5 ms at 5×. This fallback can shorten an estimate when a queue stays full after a load drop. The cap still sets the minimum period.

## Output times of a fixed multiplier

`count` is the number of outputs including the real one. One output alone is due at once.

**Fixed 2×.** In IMMEDIATE and MAILBOX the producer leaves a generated and real pair to the worker's spread rule below, even when the game has a cap. Shifting both times together when generation finishes late would keep the gap inside the pair constant and put all the variation between pairs. The cap still sets the game's deadline and the minimum source period for the spread. The effective output mode includes any driver override. FIFO, FIFO relaxed and higher multipliers, including their recovery midpoints, keep the rules below.

**Inside the cap.** The producer computes these times right after it submitted the generation, `now` is that moment. Used when the present arrived before its cap deadline and is not [behind other batches](frame.md#early-behind-other-batches). `hz = cap * count`.

```text
needs 1 <= hz <= 1000, 2 <= count <= 5, an active cap
interval = trunc(1e9 / hz);  span = interval * (count - 1)
source   = trunc(1e9 / cap)
needs span < source

first = deadline - span
if the last capped batch had the same hz:
    next = its last time + interval
    if next > deadline - source: first = max(first, next)
first = max(first, now)
needs first < deadline + interval
needs first later than the last time of the last capped batch, whatever its rate
```

The result is `count` times, `interval` apart, and its last time is remembered. If a condition fails, the outputs are spread instead.

**Spread.** The producer forgets the remembered batch and leaves the times to the output worker, which computes them once the batch is finished. `now` is then that moment, and `cap_interval` is zero without a cap:

```text
step  = max(cap_interval, usual) / count          usual counts as zero while it is unknown
needs 1 ms <= step <= 1 s
times = now + step * i
```

If this fails, for example before the first gap is known, all outputs are due at once. The [slots](output.md#slots) then correct the times against the last output.

The remembered batch is also forgotten when the cap goes from none to any rate, when it changes with `Restart`, when there is no cap, and when the multiplier changes. Losing an active cap clears the whole pacer.
