# Rust renderer migration

## Scope and evidence

Replace the host renderer in independently testable steps. The behavioral baseline is main at a265858b. The C++ layer remains the shipping implementation until the Rust layer qualifies independently. Keep the existing Rust UI, launcher, CLI surface, config format, layer identity, diagnostics and package paths compatible. The experimental workspace under `engine/rust` has a separate lockfile so testing policy cannot change the UI build or the installed layer.

Both backends run in the `engine/rust/backend` crate, described under [Native Lossless Scaling backend](#native-lossless-scaling-backend) and [Native optical flow](#native-optical-flow). The C++ backend behind the attached adapter remains as a fallback. Shaders, weights, precision, training, dispatch parameters and input/output conventions of optical flow stay unchanged by a translation, including local Sleet work outside main. Never use a main-only rebuild as a substitute for the installed overlay. Compare the exact same model and settings on both sides.

For each step, record observable inputs, outputs, failure behavior and invariants here before implementation. Write independent examples, then compare with the named C++ owners. Resolve differences against the contract before changing either side. Keep reference code in tests only. Run `scripts/dev.sh test-rust-renderer` for the first step with Cargo and a C++20 compiler. No game, driver or licensed DLL is required.

## Retired performance preset

Ignore old `ultra_performance` values and the `FGVK_ULTRA_PERFORMANCE` environment variable. The renderer no longer exports this key. Keep the saved Flow Scale and Performance Mode controls independent. Their ordinary changes use the existing private replacement policy. An obsolete key cannot trigger a restart or block a live change.

## Retired timing option

Ignore the former `batch_hold` key in existing profiles. Use the previous default timing for every profile, including after a reload or swapchain replacement. Apply no extra two-millisecond delay after readiness. Preserve source caps, just-in-time spacing, chained scheduling, the minimum gap after a late output and FIFO backpressure. Keep the settings window's ordinary preservation of unknown TOML keys. Renderer configuration exports and pacing diagnostics omit the retired fields.

## Ownership and sequence

1. **Fixed ordered presentation policy** owns decisions per swapchain. A safe, allocation-free crate accepts counts, timestamps and outcomes. Time is supplied by the caller in monotonic nanoseconds. No clock reads, Vulkan calls, blocking, logging, environment or global state. The detailed contract follows. This is the first implementation on this branch.
2. **Pacing and output scheduling** consume admitted timestamps and real frame deadlines. Port the real pacer and ordered timeline separately. Replay jitter, dropped feedback, discontinuities, cap changes, clock changes, FIFO and VRR. Compare every output target, wait, queue choice and preserved application ID. Only the owner of a feedback namespace may consume it. See [WSI isolation](WSI-ISOLATION.md).
3. **Profile projection** keeps requested, applied and backend startup state separate. Differentially test existing config fixtures, matching, live-off, reactivation, restart-only changes, handoff cancellation and replacement failure against [runtime transitions](RUNTIME-TRANSITIONS.md). Preserve the UI's independence from Vulkan.
4. **Layer and resources** isolate raw ABI calls at the edge. Borrow application handles for their valid scope, copy data retained by workers, and contain errors and panics at entry points. Keep one presentation owner per swapchain. Forward unmanaged calls and reject unsupported managed multi-swapchain batches before consuming any waits. Verify dispatch, layer ordering, extension negotiation, pNext preservation and partial creation cleanup with fake dispatch before hardware tests.
5. **Transport and backend adapter** own the actual images, queues and synchronization. A source copy consumes the application waits once. An attached schedule runs after that copy, a detached schedule before it. Keep backend history indexed by actual backend submissions. Preserve the existing backend through a narrow versioned interface with opaque contexts, explicit status and no cross-language unwinding. Exercise failure after each acquisition, copy and submission. Validate worker fallback and semaphore chains, including skipped copies. A Rust value going out of scope cannot establish GPU completion. Retire resources only with the completion evidence in [memory management](MEMORY-MANAGEMENT.md) and [lifecycle](LIFECYCLE.md).
6. **Qualification** uses a separate selectable layer build. Never load both implementations into the same chain. Compare paired runs on the same build inputs, driver, game replay and warmed settings. Cover native and Proton, Wayland and X11, DMA-BUF, mixed output, SDR and HDR, 0× and 2× through 5×, focus loss, resize, live changes, teardown and recovery. Record validation errors, delivered counts, output order, frame interval and latency percentiles, CPU time, GPU timings, allocations and peak memory. Establish repeatability on the reference first. Investigate differences outside its measured variation. Keep AMD, FP16 and Flatpak evidence separate. No default switch based on portable tests alone.

## Step 1 contract

Reference owners are `generated_frame_plan.hpp`, `swapchain/image_admission.hpp`, `ordered_acquire_recovery.hpp`, `inline_generation.hpp` and the call sites in `swapchain/present/{admission,delivery,generated_frames,real_frames}.cpp`. Scope starts after generation readiness. The transport must establish prior slot completion before any acquisition. Real-only decisions here describe generated work only. Preserve real presentation and distinguish a native bypass from submitting history.

### Plans and acquisition

- Accept zero to four generated samples. Fixed requests use single-precision i / (count + 1) for i from 1 through count. Explicit samples must be finite, strictly increasing and interior to (0, 1). Reject excess admission. Full admission keeps exact bits. Partial admission redistributes evenly, including an empty result. For example, admitting two of four gives thirds.
- Fixed uses the configured workload without a refresh-rate reduction. Preparing before the cap requires positive full configured capacity, enough images beyond the application minimum and no current pressure. Test headroom without unsigned subtraction wrapping.
- If headroom is insufficient, preacquire in order with zero wait until full or unavailable. Success and suboptimal each transfer one image. Timeout and not-ready stop the batch and mark pressure even on partial admission. A full opportunistic batch clears pressure. Other errors propagate with every image already acquired. Ordinary pressure never starts transport backoff.
- Otherwise acquire during delivery. Exact fit caps the shared batch budget at 50 ms. Spare capacity preserves the optional configured budget. Subtract cumulative wait before each attempt. Exhaustion stops the batch even when configured zero. Without a budget use a 100 ms safety limit per attempt. A stalled path polls only while budget remains.
- A pending probe replaces a positive request with one midpoint after warm-up, even with insufficient headroom. Apply the exact-fit cap to that single image. The current Fixed caller provides no refresh estimate, so absent a budget the probe polls. An unavailable probe returns to native drain immediately.
- A scheduled batch owns any preacquired images. Scheduling failure returns those images for retirement. Attached failure waits on post-copy, detached failure on application waits. A decision can transfer its images only once. The policy never closes, presents or destroys handles itself.

### Ordered recovery

- Only observed timeout, exhausted deadline or failed probe starts a drain. Back off for 250, 500, 1000, 2000, 5000, 15000, then 30000 ms, repeating the last delay. Before the deadline bypass without touching history. At equality request warm-up once and retain a pending probe.
- Warm-up requires three successful history submissions. Repeated readiness requests preserve partial progress. A new interruption restarts it. Empty work and warm-up cannot consume the probe. Acquiring a probe alone does not establish delivery success. Successful probe transport clears the failure series.
- A transition can arm one recreation request. Success before a failure disarms it. A failure while armed permits one signal for the lifetime of this swapchain. Resetting recovery discards pending retries and permissions but never replenishes a spent signal.
- Test the state machine with injected time, including exact deadlines, failed probes, a reset after signaling and a fresh failure after recovery. Compare decisions against the reference helpers. The comparison covers policy only, excludes diagnostic counters and makes no claim about real driver execution.

### Integration boundary

The transport creates one `Ordered` per swapchain. Call `begin` once for each eligible ordered present. A native decision does no backend work. A history decision advances warm-up only after successful submission. An acquire decision exclusively borrows policy until the caller resolves or abandons it. The transport supplies all driver calls and observed completion times. Pass non-copyable lease and wait types at integration. A returned error carries prior leases for explicit retirement. Dropping a token or a result is never proof of retirement.

Resolve a batch once through `schedule`. Supply the actual remaining wait from the transport. On success the destination contains either the preacquired leases or the remaining-wait policy for delivery. Report only generated transport outcomes to recovery. No production call sites are switched yet.

The gate builds a test-only C++ executable directly against the checked-out headers. It emits 30 timestamp cases, 3,960 pool and budget cases and ten retry transitions. Separate Rust tests cover ownership, error routes and pressure. Compile-fail examples check duplicate acquisition and scheduling. When changing the C++ baseline, review its changes before treating a passing comparison as compatibility evidence.

## Step 2 contract for the ordered timeline

The reference is `swapchain/ordered_present_timeline.hpp` and its replay cases in `tests/presentation_policy_tests.cpp`. Keep the deadline sequence separate from readiness estimation. Losing timing feedback resets the estimator without moving an already promised output. Treat source pacing as a separate producer of an optional submission deadline.

### Inputs and ownership

- One swapchain owns one sequence. Accept monotonic times in nanoseconds, output and refresh rates, a batch size including the real frame, generation state and an optional source deadline. Reject non-finite rates, rates outside 1 through 1000 Hz and counts outside 1 through 5 without mutating state.
- A source serial starts a batch once. Retain at most 16 batches of five outputs. Register only submitted outputs, after backpressure. Match legacy feedback by wrapping 32-bit ID and desired time. Match staged feedback by 64-bit serial. Separate the two record types so a legacy acknowledgement cannot retire a staged output.
- Legacy latch feedback retires an ordered prefix even if readiness data is absent. Staged acknowledgements retire individual outputs, including dropped outputs, once. Expire missing staged acknowledgements on ring reuse. Never treat a drop as a zero-duration readiness sample.

### Deadlines and feedback

- Truncate periods to whole nanoseconds. Space outputs by the slower of the output and display rates. With generation off use zero lead. Without observed batches reserve the longer of two refresh periods and a full batch. With observations use the maximum of the last four valid readiness samples and a queue reserve of one refresh when at most a batch is pending, three otherwise. Start unknown work at four refreshes. Cap observed readiness and reserves at 100 ms.
- Normally choose the later of the previous target plus one interval and now plus lead. Keep the next future slot when measured work fits and at most one batch is queued. Record only the lead actually granted for feedback. Submit one refresh before the nominal lead, clamped to the source deadline and never earlier than now. The source deadline cannot pull the display target forward.
- Each batch supplies at most one readiness sample. Staged timing uses queue completion minus that output's submission time, bounded by receipt. Legacy timing uses earliest latch minus margin relative to the first target, adding actual lead and half the margin capped to one refresh before halving. Subtract queued spacing that was not already reserved. Reject impossible clocks and samples over 100 ms.
- A clock reversal invalidates readiness. A gap over one second discards pending observations and retains the previous estimate for one generated restart. Native warm-up cannot consume that restart allowance. Growing the admitted batch beyond the previous high-water mark triggers fresh estimation. Alternating smaller and larger batches within that limit must not repeatedly prime it.

### Acceptance

Replay both implementations with integer timestamps from the same synthetic trace. Compare every submission and presentation timestamp, including the first valid call after invalid inputs. Include a wrapping legacy ID, a duplicate staged acknowledgement, a dropped first output, a full ring of missing feedback, rate changes, a pause followed by history, generation toggles and a feedback disconnect. Validate deadline arithmetic without sleeping. Measure actual worker timing separately.

### Absolute source cap

Keep the application-side clock separate from the compositor timeline. Its reference is `RealFramePacer::schedule` and `lastLateness` in `swapchain/real_frame_pacer.hpp`. Supply the returned absolute deadline to the ordered timeline when the cap owns source return. Never sleep inside the policy.

- The initial capped frame returns immediately. Early calls return the reserved boundary and advance by a single truncated period. A call at or past the boundary reports the positive excess as lateness, returns immediately and reserves the next period from the arrival. No catch-up burst follows a stall.
- A normal rate change starts a new episode. A phase-preserving rate change shifts the pending boundary by the signed difference in reciprocal rates, truncated to nanoseconds once. Avoid subtracting separately rounded periods. Disable the cap for nonpositive or nonfinite rates and clear the pending boundary. Invalid clock arithmetic must not wrap.
- Replay the full deadline and lateness pair through startup, early and late arrivals, stalls, phase adjustments in both directions, disabling and reactivation. The adaptive cadence estimator, detached output chaining and cap ownership transitions are separate work. This clock supplies deadlines only.

### Implemented boundary and test coverage

`fgvk_policy::timeline::Timeline` owns the ordered sequence and a bounded estimator. An immutable `Slot` carries its own deadlines and readiness allowance. Submission consumes the slot. Start each observed source before scheduling its outputs, and report actual submission after backpressure. Invalidate readiness on a clock change and disconnect on feedback loss. A slot from a previous source or invalidated clock cannot register feedback after the boundary, even if the same serial returns. This extra guard is tested independently of the C++ caller's normal event ordering.

`fgvk_policy::source::SourceClock` returns the cap deadline and lateness. A transport must decide whether this clock owns the current return deadline. A cap with no representable positive nanosecond period disables the clock. The observed timeline rejects timestamps without room for the 100 ms observation bound at the end of the unsigned clock range.

The portable gate replays 9,358 additional comparisons through the C++ timing helpers and Rust. These cover 3,278 scheduling attempts with bursts, stalls, feedback changes and invalid inputs, 5,600 outputs paced by application completion and 240 cap calls paired with 240 ordered submissions. The replay writes its input trace in Cargo's test scratch directory. A mismatch reports the event and byte offset. This verifies deterministic arithmetic only. Actual compositor timing and worker costs still require runtime integration and measurement.

## Step 2 contract for source cadence and output pacing

The remaining `RealFramePacer` behavior belongs to one per-swapchain pacer. Keep the cap clock, measured cadence and retained output phase separate. The transport supplies all timestamps and observed waits, including synchronous fallback completion. No policy method may query the clock. Use nanoseconds throughout. The reference call sites are `present.cpp`, `present/delivery.cpp` and `present/retirement.cpp`.

### Source observations

- Learn from application arrivals only. Distinguish inactive, direct Fixed and release-gated observation. Dropping observation clears cadence and any retained ready phase. Changing observation mode starts a new measurement. Consume output, acquire and real-ID completion waits once per interval. A completion wait makes a detached interval completion-paced. An unpaced miss retains the most recent paced delivery mode.
- Collect eight intervals at a time. Direct pacing uses the midpoint of the two middle samples. A fully detached window may adjust in either direction. A mixed or synchronous window can only shorten an existing estimate. Establish the wait-excluded work baseline only from a stable window with positive work and a measured wait in every interval.
- An interval of zero, reversed time or a gap over 250 ms invalidates the partial window. It also clears a released estimate. Direct work beyond two learned periods interrupts pacing for that interval. Eight consecutive slow intervals release the old synchronous estimate and cap ownership.
- For faster direct work use a margin of one eighth of an output slot, clamping the multiplier to 2 through 5. Two consecutive faster intervals release the synchronous estimate. Detached pacing retunes in place and requires four intervals for modest changes above three quarters of the period. A measured acquire join hiding faster work can suppress the phase hold for sixteen batches while preserving spacing. A detached game slower than its nonbinding cap can reclaim ownership after eight slow intervals without cap batches.
- Released producers may arrive in bursts. Use the full eight-sample mean. If the new mean exceeds the learned period by more than one sixteenth, wait for a second consecutive slower block before adopting the smaller of those two means. A cap supplies a minimum period during warm-up. Uncapped released output requires a qualified, uninterrupted measurement.

### Batch scheduling

- An accepted batch stores its first timestamp, uniform interval and bounded count. Derive each output by index. Reject output rates outside 1 through 1000 Hz. A readiness or released batch has 2 through 5 outputs. A cap-driven target clock may also have one. An unsuccessful schedule clears the retained output phase.
- Readiness budget is the remainder of the measured period after elapsed time and the synchronous output span, capped at 50 ms. Detached delivery needs no synchronous span. Refuse readiness pacing on interruptions, unqualified work, backwards time or cap ownership except for a previously detached producer continuing detached delivery.
- Detached batches can inherit the last output's phase. Limit a positive sub-slot hold to the interval minus its integer quarter. A full missed slot suppresses holds for sixteen further batches. Just-in-time delivery takes no hold and preserves the suppression counter. Count changes start a fresh phase. Shift the retained tail by actual readiness displacement, then rebase only for overshoot beyond half a measured slot.
- Cap-paced outputs must span less than one source period. Honor the prior phase at equal rates across changing target counts. A detached Fixed batch may rephase at readiness up to, but excluding, one slot beyond the source deadline. Never compress overdue slots. Cold Fixed cap ownership starts immediately. After qualification it takes eight consecutive cap batches to win ownership. Rate changes clear cap ownership and ordinary restarts clear output phase.
- Compare learned period, readiness budget, absolute deadline, lateness and every scheduled output against the C++ pacer. Include startup, jitter, stalls, mode switches, measured waits, lost readiness, count changes, release gating, completion shifts and rate changes. Use independent examples with integer clocks for the qualifying windows and the exact hold and deadline boundaries.

### Implemented cadence boundary

`fgvk_policy::pacing::Pacer` owns a `SourceClock`, the measurement window and exactly one output phase. The transport calls `cap` for the application boundary, records waits before `observe`, and chooses `capped`, `released` or `ready` according to its established pacing owner. It must report actual paced delivery through `output_wait`, including an unpaced miss, and feed completion shifts through `complete`. An `OutputBatch` exposes exactly the admitted target sequence, including the final real frame.

The pacer comparison runs 9,600 synthetic application presents through both implementations across six delivery paths and four configured multipliers. It checks the cap return time, lateness, learned period, synchronous and detached readiness budgets, acceptance, output interval and all output targets on every turn. The Rust implementation also rejects timestamp overflow. The test-only C++ reader takes integer observations from Cargo's `pacer.trace` file and never sleeps.

## Step 3 contract for live profile changes

This boundary starts with a matched, validated profile. The parser, game matching, launcher, backend implementation and UI stay outside it. Follow [runtime transitions](RUNTIME-TRANSITIONS.md) and the reference owners `profile_update.hpp`, `runtime_transition.hpp`, `instance.cpp`, `swapchain/profile.cpp` and `swapchain/resources.cpp`. Treat backend choices as input identity only. No shader or model changes.

### Projection and live changes

- Preserve the save independently of what can apply now. Project provisioning, image-count compatibility and backend identity from startup. Keep the current GPU selection during live edits and reuse the backend's GPU on swapchain recreation.
- Represent only validated multipliers 2 through 5. Reserve multiplier minus one outputs while provisioned. Active demand and effective cap are both zero when generation is off. Compare the model and scale directly for resource equality. Only one pacing enum value exists in this baseline.
- Classify pending process and swapchain changes independently of live changes. Merge unrelated edits, including pacing correction, without resetting unrelated state. An effective model or scale change, or capacity growth, can prepare privately when the backend, images, format and pool permit. Lower headroom is returned images beyond the application minimum. Existing capacity always fits. Keep incompatible fields at applied values. Enabling without resources is deferred.
- Match the call site for resets. A changed effective cap or enable switch resets the pacer. Multiplier or effective cap changes clear transient acquisition pressure and recovery. Enabling starts three history submissions and disabling cancels warm-up. On ordered transport only enabling or an active multiplier change arms the one-shot transport permission. This last rule follows `Swapchain::updateProfile`, which is narrower than the general recovery description for cap-only changes.

### Private replacement and recreation

- Coalesce each distinct private shape for 500 ms using reserved capacity. Equivalent requests retain their deadline and any prepared candidate, and use the latest revision. Cancel superseded work, including a reversion or a request that outgrows the pool. Return superseded leases to the owner. Preparation failure keeps the active resources and retries after five seconds.
- Keep the candidate while the old backend or any application-device render slot remains busy. Switch only after both are idle. Apply just the committed resource fields to the latest live profile. Reset scheduling and recovery and warm three history submissions on commit. The transport must provide real completion evidence and retire replaced leases.
- For growth requiring game-owned recreation use active demand in the key. Only a compatible context with retirement enabled may arm a resource request. After 500 ms, one successful or suboptimal retirement-protected lower present may consume it. A repeated key preserves the original revision and cannot signal twice. A distinct key starts a new quiet period. Reversion cancels it. A swapchain created disabled has a separate live-enable request, cancellable before signaling and spent permanently once signaled.
- Compare the projection, applied fields and decision flags to the C++ helpers across mixed edits. Exercise replacement, cancellation, retry, delayed completion, reversion and both recreation permissions with injected time and non-copyable test leases.

### Implemented profile boundary

`fgvk_policy::profile::Runtime` owns the applied profile, private leases, ordered recovery and real pacer. The configuration owner projects each request onto the process baseline before calling `edit`. The swapchain borrows startup strings only. A temporary reload can expire while the candidate is being prepared. The transport supplies a non-copyable resource lease, build callback, drain evidence and retirement-protected presentation results. Neither a clock nor a Rust destructor establishes GPU completion.

The comparison covers 16,384 combinations of projection, resource availability, capacity and simultaneous edits. Independent tests exercise the transport contract with synthetic leases. They do not establish real Vulkan retirement safety.

## Renderer configuration input

The renderer reads configuration without writing the user's file. The settings UI and launcher keep ownership of editing and activation. Use a separate standard-library crate for TOML, the shared exclusions registry and process identification. Keep all parsing and allocation outside the per-output policy. See [configuration](CONFIGURATION.md), [field definitions](CONFIGURATION-REFERENCE.md) and the C++ owners `fgvk-common/src/configuration/config.cpp` and `detection.cpp`.

- Require integer format version 2. Read profiles in declaration order. Accept string or string-array activation and ignore unknown fields. Inherit missing DLL, FP16, optical flow and real-present lead from the legacy global table. Empty DLL clears the legacy value. Normalize an empty GPU selection to automatic. Reject invalid multipliers, base caps, non-finite or out-of-range scales and unknown pacing methods. The Rust reader deliberately rejects malformed numeric bounds rather than admitting wraparound or NaN.
- Resolve the mapped Windows executable before the native executable for launcher exclusion only. Compare just its basename with ASCII case folding and either slash type. A launcher cannot activate through an override, fallback or environment. Otherwise prefer environment mode, exact override, native suffix, Windows suffix, exact process name, named fallback and opted-in global default, in that order. An unknown name falls through. An empty match set leaves the game inactive.
- Capture process identity from a supplied procfs directory. Look for a mapped executable only under Wine or Proton, using the first path ending in .exe without case sensitivity. Process name comes from comm. Keep process lookup separate from environment selection so previews can omit overrides. Resolve configuration paths in the order FGVK_CONFIG, XDG_CONFIG_HOME, HOME and system fallback.
- Environment mode reads one static profile and never watches a file. An explicit DLL selects Lossless. Honor the existing flag conventions, including the inverted FP16 control. Validate numeric inputs as complete values. Creation of a missing file, UI editing and changing optical flow itself are outside this component.
- Limit ordinary reload polls to once per 250 ms. Forced checks may bypass that interval at swapchain creation. Do not read unchanged files. Keep the active snapshot and timestamp on failure. Suppress retries of the same failed timestamp for 50 ms. A distinct edit can be retried immediately on the next check. Never retain a borrow of a discarded snapshot in a pending resource transition.

`fgvk-config` owns read-only snapshots. Clone the startup entry once to retain its strings, then borrow each new selection only while projecting the update. `Watch::open` reports a missing file to the caller. It never creates defaults or overwrites a malformed configuration. The Rust gate builds the parser and the standalone policy tests from a locked workspace. The first build may fetch the TOML and JSON readers. The policy crate itself still has no dependencies.

## Step 4 contract for queue presentation dispatch

Start with the synchronous boundary in `fgvk-render/src/entry/present.cpp` and fence ownership in `swapchain/retirement.hpp`. Build a Rust library exercised by a fake dispatch table. Do not export an installable layer until loader negotiation, instance and device setup, registry lifetimes, command interception and teardown are ready.

- Borrow the caller's present description, wait array, image indices, optional result storage and extension chain for the call only. Keep raw pointer access in the ABI adapter. The caller supplies valid Vulkan memory, synchronized queue access and a stable registry snapshot. No allocation on the normal path. A deferred owner must copy its metadata before return.
- Resolve the entire batch before consuming waits. A native batch goes intact to the next layer exactly once on the same queue. Preserve the original pointer, unknown extensions, optional results and lower return value. A missing first mapping is an initialization failure. If any entry in a multiple-swapchain batch is managed, reject the whole batch before forwarding any waits. Write `VK_ERROR_UNKNOWN` to each supplied result, and issue an empty submit for each known swapchain's non-null application fence. Skip unmapped and absent fences.
- For one managed entry hand the transport its image index, wait slice and borrowed extension chain exactly once. Its fence remains the dispatcher's responsibility until an explicit handoff to lower presentation, internal-image handling or a worker. Early errors before handoff signal an unforwarded fence once. After handoff no dispatcher path may signal it again. Mirror the returned managed result to the optional result cell. Convert Rust unwinds into an error at the ABI boundary.
- Test pointer identity on forwarding, unmanaged and mixed batches, an unknown extension before an application fence, a shorter fence array, absent results and waits, missing mappings, early failure, panic before and after handoff, and failure of an empty submit. Confirm no driver calls, GPU execution or loader installation are required by these tests.

### Acquisition after deferred presentation

Compare the sequence in `acquireAfterDeferredPresent` with fake queue and clock observations. Direct acquisition preserves the original timeout. Poll retained completion first. Propagate hard errors immediately. While work is pending, try a spare image with timeout zero before any join. Overlap waits receive only the remaining caller budget and poll nonblocking. The ordinary retained-tail join takes the original timeout and the final image acquire subtracts total elapsed time. Preserve an infinite timeout. Promote successful acquisitions to suboptimal only when the corresponding completion reported suboptimal. Never hide a lower error.

### Loader negotiation and object creation

Follow the loader ABI in `vk_layer.h` and the creation paths in `entrypoint.cpp` and `entry/device.cpp`. Keep the dispatch functions specific to each instance or device. No global mutable pointer to the last layer that called us.

- Reject null negotiation input, unknown structure types and versions below 2 before initializing. After successful idempotent startup, advertise version 2, install the layer's instance and device resolvers, clear the physical-device resolver and preserve the extension pointer. Failure must leave the caller's outputs untouched.
- Search past unrelated extensions and loader records. Consume only the first matching link, after validating its required resolver. Advance that one cursor before calling down. Instance creation resolves the lower create function through the link with a null instance. Device creation uses the owning instance's create function and also requires a non-null device loader-data callback anywhere in the chain. Missing parent dispatch must fail before consuming the device link.
- Forward the prepared creation description, original allocator and the loader's actual output slot, which may already hold loader state. Never read an output from an unsuccessful creation. Return lower errors unchanged. After success, publish the new handle and its own dispatch together. If publication fails or unwinds, resolve the matching destroy function through that handle's resolver, destroy once with the same allocator and clear the slot. If the next layer violates the contract by omitting destroy, retain the handle and report failure. Publication must leave no partial registry entry on error.
- Exercise all paths with fake resolvers, including repeated negotiation, missing functions, loader callbacks preceding a link, failed lower creation with a prefilled output and rollback after private setup. Cross-check structure layout against the pinned 64-bit loader header. This boundary takes already prepared extension and feature requests. It does not yet export an entry point or load a driver.

### Instance extension negotiation and surface support

Follow `Root::modifyInstanceCreateInfo`, the instance creation path, `swapchain/retirement.hpp` and `supportedSwapchainMaintenance1Extension`. Treat driver capabilities and the application's requested extensions separately.

- An unprovisioned instance skips enumeration and forwards its original description. When provisioned, use only the supplied loader global enumeration function. A missing function, failed enumeration or incomplete list means no optional support. Never resolve global enumeration through an uninitialized lower instance.
- Copy the application's extension pointers in order. Append absent names by exact spelling. With surface capabilities2 available, request surface and capabilities2. Require both to be advertised before adding either surface maintenance spelling. Add supported KHR then EXT variants. Always request physical device properties2 and the external memory and semaphore capabilities when provisioned. Leave the application structure and name array unchanged. Keep the temporary array alive through lower creation and publish the support flags only on success.
- A shared dispatch across instances may use only the intersection of negotiated support. For a provisioned presentation device, select KHR swapchain maintenance before EXT, requiring the matching instance spelling, device advertisement and a positive feature query. Skip the feature query without a matching pair. Device feature-chain construction and resources are separate work.

### Live swapchain ownership

The reference owners are `swapchain/live_registry.hpp`, `LiveSwapchain`, `entry/present.cpp` and `entry/retirement.cpp`. Use one registry for each application device. A native registration has no renderer context. A managed registration owns exactly one mutable context. Publish only after construction, refuse duplicate keys and return rejected resources to the owner.

- Present pins its chosen record under the registry lock, releases that lock and serializes managed access under the record's own mutex. A callback may consult the registry or change an unrelated swapchain. Never call a driver, join a worker, destroy a resource or wait for a context while holding the registry lock.
- Removal first unpublishes the record, then waits for active use to finish and takes the context exactly once. A stale pin cannot access a detached context or a replacement using the same handle. A panic poisons only the affected context. Further use fails closed and removal still returns the context for explicit recovery. The transport remains responsible for proving GPU completion before destruction.
- Live profile updates snapshot managed pins before visiting them. Avoid a temporary heap allocation for one entry. A visitor may encounter a detached entry. It must never visit a newly published replacement through an old pin. Application-level synchronization of lower handle lifetimes remains a caller obligation.

### Application and private queues

Use `entry/state.hpp`, `entry/device.cpp`, `swapchain/private_present_queue.hpp` and the family selection in `entry/swapchain.cpp`. Keep the application's original requests separate from the private queues added for lower device creation. The transport must check support for the actual surface before selecting an output route.

- Freeze the AMD reservation setting at startup from provisioning, worker demand and compute output. For AMD only, scan the returned family prefix in order. After exactly one single-queue graphics family with 64-bit timestamps, hide one queue in the first compute-only family with 64-bit timestamps if it has at least two queues. Stop on a conflicting graphics family or the first eligible compute family. Apply the same rule to legacy and extended queries. Use the original driver counts when creating the device.
- Only a presentation device can select a work family. Choose the first nonempty ordinary graphics request in application order. Only a provisioned presentation device adds queues. If all requests for that family together leave room, append one ordinary graphics queue at the old ordinary count. Copy the last priority exactly and leave every application index, priority, flag and extension chain intact.
- With 64-bit work-family timestamps, NVIDIA and AMD may reserve private output. Outside Gamescope either compute presentation or DMA-BUF can request it. AMD additionally requires compute presentation. In Gamescope require both worker demand and compute presentation. Choose the first compute-only family with 64-bit timestamps, no flagged requests and spare capacity. Extend an existing request by one as for graphics. For an unused family request one queue on AMD or up to two on NVIDIA, all at priority 1, taking the last as the worker. Only native NVIDIA graphics family 0 and worker family 2 may request DMA-BUF, and only with all seven extensions present.
- Retain application family and flag information independently of private requests. For other families, skip those excluded by concurrent sharing and those known to lack surface support. Unknown support, a presenting flagged queue or a presenting alternate family with exclusive ownership forces native presentation. When an alternate family presents, require concurrent sharing with the work family, its surface support and a private queue. Otherwise use the caller. Test the decision for all three support states without calling a driver.

The queue gate adds 1,728 comparisons against the C++ route helper, including the exact family query order. It compiles the checked-out header with C++20 and Vulkan headers. The compiler searches `FGVK_VULKAN_HEADERS_INCLUDE_DIR` if set, otherwise the local packaging cache for the revision in `engine/vulkan-headers-revision.txt`, then its system include path. No Vulkan library, physical device or display is needed. These tests model AMD queue counts and NVIDIA DMA-BUF prerequisites without validating either driver.

### Device interop features and borrowed creation chains

The boundary follows `Root::modifyDeviceCreateInfo`, `swapchainMaintenance1Enabled` and the device creation path. Supply existing backend-specific feature requests unchanged. Only the transport's timeline semaphore and swapchain maintenance bits are owned here. An application device is eligible for presentation only when its extension list includes `VK_KHR_swapchain`.

- Preserve extension order and append each missing name once. Append the seven DMA-BUF prerequisites only for a qualified private worker. A provisioned process requires external memory, memory FD, external semaphore, semaphore FD and timeline semaphore extensions. Enable the selected maintenance spelling only for a provisioned presentation device. Preserve an upper layer's enabled maintenance contract even without a new request. Count maintenance as enabled only with both the extension and its feature bit.
- Consume the original loader link once before making any private copies. Never write a feature bit or a chain pointer into the application's storage. Enable timeline semaphores in the existing Vulkan 1.2 or standalone feature node. Never add the standalone node alongside a Vulkan 1.2 node. Use the existing maintenance feature node for either spelling. Prepend missing feature nodes only as needed.
- Copy just the prefix through the last bit that must change, preserving all unrelated fields, padding and the original tail. Use the pinned Vulkan-Headers registry and a 64-bit layout probe to derive exact node sizes. Reject an unknown layout in a required prefix before lower creation. An unknown node in the untouched tail must be forwarded unchanged. No 32-bit layout is inferred.
- Publish device state only after lower creation and queue setup succeed. Register the work family's first queue and every other ordinary application queue exactly once. Never retrieve flagged queues through the ordinary getter. A missing work queue or failure to set application queue loader data aborts setup and rolls back the device. Discard only the affected private queue on a missing handle or loader-data error. A surviving compute worker can be the only private queue. DMA-BUF requires a live compute worker. Use fake loader calls to verify order, ownership, rollback and input immutability.

`fgvk_dispatch::device::Setup` accepts the original driver family counts, vendor, advertised extensions and instance negotiation results. A caller supplies the feature query and publishes the fully bound device. This boundary does not yet query physical devices itself, set up backend or timing-specific features, create private timelines or install layer hooks. Regenerate the 64-bit device chain size table with `python3 engine/scripts/generate-device-create-sizes.py --rust <Vulkan-Headers checkout>`. Run `scripts/dev.sh check-device-create-sizes` to compare both languages with the pinned checkout, including its registry XML.

### Physical device discovery and headless queue probe

Resolve physical-device entry points from the owning instance. On Vulkan 1.1 and later try the core spellings for properties2 and features2 first, then the KHR aliases. On Vulkan 1.0 use only the enabled KHR aliases. The original queue counts come directly from the lower instance. Reject an empty family list or an impossible returned count. Missing properties2 leaves the vendor unknown, disabling vendor-specific reservations. Missing features2 disables new maintenance requests.

For full device extension discovery use the count and data queries from `lowerDeviceExtensions` in `entry/device.cpp`. Pass a null layer name. Accept a shrinking list, retry an incomplete data query up to three attempts, reject more than 4,096 entries and propagate hard errors. Do not publish partial capability lists. Query the maintenance feature only for matching device and instance support. Keep discovery separate from the application's queue-count projection.

An opt-in headless example may create a temporary Vulkan instance and device via the system loader, request one application graphics queue and the Rust plan's private queues, verify distinct non-null handles, then destroy both objects. Do not submit commands, create a surface, load the renderer explicitly, process optical flow or change an installation. Report driver discovery and queue creation separately from rendering evidence. Normal renderer tests must not link the system loader.

Run the optional example from the repository root with `VK_LOADER_LAYERS_DISABLE='~implicit~' cargo run --locked --manifest-path engine/rust/Cargo.toml -p fgvk-dispatch --features driver-probe --example queue-probe`. It links the Vulkan loader and uses the first physical device. The initial RTX 4060 Laptop GPU run on driver 620.85.02 reported six families, 292 device extensions and three distinct queue handles. The application queue was 0/0, private graphics 0/1 and private compute 2/1. A repeat with `VK_INSTANCE_LAYERS=VK_LAYER_KHRONOS_validation` confirmed validation was loaded and reported no validation errors. This exercised the Rust discovery and queue request code with direct Vulkan device creation. The layer link, interop feature modifications, worker synchronization, presentation and optical flow were outside the hardware probe.

### Private queue synchronization

The reference is `DeferredPresentQueue`, `submitPrivate` and the idle paths in `entry/device.cpp`. Use one host mutex for both private queues of a device. Only the private presentation queue signals its tail. A compute-only worker may also be that presentation queue. Create a timeline semaphore starting at zero when enabled. A failed creation leaves normal submission available and disables tail-dependent acquisition. Destruction consumes the owner and requires external completion evidence.

- A private submit preserves the fence, commands, waits, wait values and all existing signals. Append one tail signal with the next positive value when the chain is empty or contains just a timeline submit node with zero or matching signal value count. Supply zero values for pre-existing binary signals without values. Preserve any other chain and the original submit pointer unchanged. Reserve stack space for two original signals and a tail. Use fallible allocation for larger lists. Refuse signal-count or timeline overflow before submitting.
- Publish the tail value only after lower success, using release and acquire ordering for readers outside the mutex. An unsuccessful submit leaves the next value available to retry. An unmodified submit cannot advance the counter. A published value proves submission only. The transport must query actual completion before recycling anything. When profiling, keep the last sixteen successful augmented submissions with their tags and fences.
- Drain device contexts before idle waits without holding the queue mutex. A device idle wait holds that mutex through the lower call. A recognized application queue wait first idles the private presentation queue and then a distinct compute queue under the mutex. Stop at the first failure. Release the mutex before waiting on the application queue. Unrecognized queues pass directly to the lower wait.
- The headless queue probe remains submission-free by default. An explicit `--tail` mode may enable Vulkan 1.2 timeline semaphores and make two empty submissions on a private queue. Verify the actual counter after idling, then destroy the semaphore and temporary device. This checks synchronization in isolation without creating a swapchain or processing frames.

With `-- --tail` appended to the Cargo command above and the Khronos validation layer active, the RTX 4060 Laptop GPU reported two submitted and two completed signals. The probe waited for the private and application queues, read the timeline counter and retired the semaphore. No validation errors were reported. Separate tests use four concurrent producers with 128 fake submits each to check that every value from 1 through 512 is used exactly once. Neither test establishes frame delivery or image retirement.

## Step 5 contract for application image reuse

Reference owners are `swapchain/internal_images.hpp`, `internal_images.cpp`, `image_copy.cpp` and `installInternalSwapchainImages` in `entry/swapchain.cpp`. The application sees exactly its requested minimum, raised to two. Reject more than eight or a smaller nonzero surface maximum. Require at least two lower images. Additional lower images stay private. Match the first failing eligibility reason, including matching extents and formats, one array layer, allowed swapchain flags, a view list for mutable formats, blit capability and support for the requested image usage.

- Each swapchain has one FIFO of free indices. Reserve the oldest free image before signaling acquire. Only a successful signal exposes its index. A zero timeout polls, a finite timeout waits against one budget and an infinite wait wakes on release or failure. Hold no registry, queue or image lock during a driver callback. Wake all blocked acquirers on a terminal error. Keep the first failure and consume a pending suboptimal report only on a successful acquire.
- A release list is atomic. Reject duplicate, absent, pending or out-of-range indices without changing any state. Explicit release retains the last GPU dependency. A presented index belongs to one non-copyable worker token until its copy or release is submitted. Losing a token without submitting must stop reuse and wake blocked calls.
- Keep three independent signal sequences for private graphics, application and compute. Each belongs to one signaling queue. Serialize submissions on a given sequence, advancing its counter only on lower success. Record the exact sequence and value before exposing a freed image. A failed submission makes the ring unusable without manufacturing a completed value. A free index carries a dependency on a submitted operation and implies no GPU completion.
- Compare gate outcomes and deterministic acquire, present, release and completion traces against the live C++ helpers. Independently test contention, blocked acquire wakeups, a deferred error during signaling, callback failure, abandonment and reuse across all three timelines.

The image gate and ring add 4,096 combinations of refusal conditions and 7,168 operations replayed against C++. The Rust owner adds a reserved state while signaling, and rejects all new acquires after an error even if a free index remains. A signal already accepted during a concurrent failure still returns its index to the application. Worker tokens keep the ring alive independently of the registry.

### Image acquisition, release and copy submissions

Connect the image ring to the private queue owner. Allocate one release semaphore for each participating timeline at zero and destroy partial allocations on error. A worker token holds the originating image pool. Only that pool may resolve its release stamp. Keep the pool and all image resources alive through actual GPU completion. Retire the timeline handles explicitly after draining, including on teardown after a submission failure.

- An application acquire may signal its binary semaphore with a temporary SYNC_FD import of fd -1 only without a fence, with counter and import support and a private tail. Check the image's release counter and the published tail counter against their submitted values. Do not query zero values. A failed read or short counter requires a queued signal. A failed import permanently disables host signaling on the shared device owner, including for other swapchains, and falls back on the same acquire.
- The queued path takes the private queue lock and submits no commands. Wait only on the selected nonzero release stamp at ALL_COMMANDS, with the caller's semaphore and/or fence as outputs. Do not signal the private tail here. A failed submission leaves the index unexposed and wakes blocked acquirers.
- A real copy takes binary source waits and the lower acquire semaphore once each. Wait at ALL_COMMANDS before the recorded copy, signal the lower image's copied semaphore and the release timeline, and pass the lower slot fence. Only an ordinary private queue submit also advances the private tail. Each caller or compute timeline has one fixed queue. Never manufacture an application queue lock.
- An unused pending image may instead be released on the private queue after its outstanding binary waits, with no commands and the application fence if present. Retry a fenced release once on host or device allocation failure with the same waits and signal values. Other failures are terminal. Keep at most three waits on the stack and use fallible storage for longer lists.

### Direct copy recording and offscreen reuse probe

Port the direct, matching-format transfer path in `swapchain/image_copy.cpp`. A recorded copy covers one complete color layer at mip level zero. Require same-family or concurrent sharing and external ordering of source writes and destination acquisition. Transition the private image from GENERAL to TRANSFER_SRC_OPTIMAL and back to GENERAL. Discard the old lower contents. The production destination ends in PRESENT_SRC_KHR. A diagnostic destination may instead end in TRANSFER_SRC_OPTIMAL for readback. Do not use this recorder for a format conversion, scaling, external ownership transfer or DMA-BUF.

The opt-in `--reuse` probe uses an ordinary offscreen destination and a host-visible transfer buffer. Hold one of two ring indices and reuse the other across application, private graphics and compute queues. Write a different RGBA8 color per turn. Carry synchronization between turns through the release timeline and application acquire. Do not idle between copies. After a final device wait, compare every returned pixel and every release counter before destruction. For this test the probe supplies the lower acquire signal itself. It exercises no surface, WSI, backend or optical flow.

With `-- --reuse` appended to the Cargo command, `VK_INSTANCE_LAYERS=VK_LAYER_KHRONOS_validation`, `VK_LAYER_VALIDATE_SYNC=1` and implicit layers disabled, five RTX 4060 Laptop GPU runs completed six copies each. All 122,880 pixels matched. Each run checked six fences and final release values of 3 on private graphics (including the parked index), 2 on the application queue and 2 on compute. No synchronization hazards or validation errors were reported. The presentation layout and real lower acquisition remain untested.

### Application swapchain calls

Follow `entry/swapchain.cpp`, `entry/present.cpp`, `noteInternalPresentWaitError` in `entrypoint.cpp` and `acquireHold` in `swapchain/low_latency.hpp`. Publish the immutable application image list and its pool together with the managed context. Bind exactly one distinct non-null handle per index. The resource owner retains a reference through removal and GPU retirement. Access to this list, explicit release and reporting a present wait error must not depend on the mutable presentation lock.

- A count query returns the application count. An array query returns the number actually written and INCOMPLETE on a short array. Never expose a lower handle for an internal swapchain. KHR and EXT release share the same atomic validation. Without private images, forward enumeration and release to the requested lower function with the original pointers, including for unregistered handles.
- Both acquire forms require a live mapping. Require the optional acquire2 function before handling its call. Preserve device mask and extension chain when adjusting a lower timeout. Reject retired managed swapchains with OUT_OF_DATE. Native acquisitions bypass pacing. A zero timeout never sleeps. Charge the requested release hold once against finite waits, return TIMEOUT when it exceeds the budget and preserve infinite waits. A managed lower acquisition uses the deferred join contract if work is retained. Otherwise unlock before calling the driver.
- For internal acquisition, observe and poll deferred work once without joining. Propagate hard errors immediately. Release the context lock before waiting on the ring or signaling. Only a successful or suboptimal signal writes an index. A lower present wait reporting OUT_OF_DATE, SURFACE_LOST or FULL_SCREEN_EXCLUSIVE_MODE_LOST must wake blocked internal acquisitions with that error. Other wait results pass through without poisoning the pool. Never redirect an in-flight operation to a newly registered swapchain.

### Explicit layer integration probe

Test the loader boundary through a private 64-bit diagnostic shared library with its own explicit manifest. Keep both out of packages and installation paths. Only the probe executable links the system loader. Export the interface negotiation command and return internal function pointers for the layer entry points. Give each live instance and device its own lower resolver and destruction command. Find a physical device's parent by its loader dispatch key. Hold no table lock across a lower call. Release table storage after final teardown. Contain panics at every foreign entry point.

Use an ordinary headless client requesting the surface and swapchain extensions and one graphics queue, with no request for extra queues or timeline semaphores. The diagnostic layer exercises the provisioned device creation path with private graphics and compute requested, without optional surface maintenance or DMA-BUF. Confirm real loader callbacks, distinct queue handles, timeline enablement, successful downstream calls and paired teardown. Keep a second instance live during destruction of the first and repeat device creation on the survivor. Repeat with validation above and below the diagnostic layer. Run the offscreen reuse probe through the same chain with its original device requests. Disable implicit layers and never load the shipping renderer alongside the probe. These checks do not create a surface or establish presentation support.

Run `engine/rust/dispatch/test-layer-probe.sh` with the system Vulkan loader, Khronos validation and a device supporting the requested private graphics and compute queues. It builds the two release examples separately under the Rust target directory, checks the layer's dependencies and verifies both layer orders from the loader log. On the RTX 4060 Laptop GPU each order completed two overlapping instances, three device lifetimes, four application queue checks and a real create, read and destroy of a timeline at zero for each device. Each order also passed the six offscreen copies and all 24,576 pixel checks. No validation errors or synchronization hazards were reported. This diagnostic layer requires both private queues so an unsupported device fails the test.

### Native swapchain integration probe

Extend the explicit layer to follow a real native swapchain from lower creation through destruction, using one registry per device. Resolve device commands through the matching next layer. Only wrap a swapchain function if the lower query returned a function. Support both instance and device lookups. Keep the lower device dispatch reachable from application queues through the loader dispatch key. Preserve the application's chosen queue, waits, image index, extension chain, results, creation parameters and allocator. Do not introduce a private copy, change the present mode or request compute presentation in this path.

Publish a native entry only after lower success. Roll back an unpublished swapchain with its original allocator. Unpublish before lower destruction and never wait for the driver under a table lock. Count completed enumerations, successful or suboptimal acquisitions and accepted presentation calls in the diagnostic build. Exercise the path with a bounded Vulkan test client under a separate headless Gamescope server. Require application-side acquisition and presentation counts to agree, paired swapchain and device teardown, and no synchronization hazards or validation errors. This checks native forwarding to a real WSI implementation. It establishes neither physical scanout nor delivery of generated frames.

Honor the application's requested API version when loading physical device queries. For an omitted application descriptor, version zero or Vulkan 1.0, use the enabled KHR properties2 and features2 names only, even if a lower resolver exposes core 1.1 pointers. Exercise both aliases with a regression test and an actual Vulkan 1.0 client.

Run `engine/rust/dispatch/test-layer-probe.sh --wsi` to add six 60-frame vkcube runs under headless Gamescope with its own WSI layer disabled. The child checks its X display or Wayland socket differs from the desktop before starting. Keep the compositor's original parent environment. Removing both display variables caused Gamescope 3.17.3 to crash at shutdown even in a validation-only control. The original Vulkan 1.0 run also exposed an invalid core properties2 query, now covered by the API-version test. With the fix and guarded displays the RTX 4060 Laptop GPU accepted all 360 native presentations across XCB, Xlib and Wayland with Khronos validation both above and below the Rust layer. Every run paired swapchain creation and teardown, with no validation errors or synchronization hazards. The tests used the diagnostic layer and ordinary driver images.

A repeated Wayland run stalled after first swapchain creation with a Gamescope XWM warning. The test now waits half a second before launching the Wayland client. Both subsequent complete runs passed (720 acquisitions and 720 accepted presentations in total). This delay applies only to the test harness. The cause of the stall is unresolved.

### Private image layout translation

Follow `swapchain/present_layout.cpp` and the pinned Vulkan resources and synchronization chapters. An application may name PRESENT_SRC_KHR for a swapchain image. A privately allocated backing image instead uses GENERAL between application rendering and transport copies. Register private images by device, in complete sets. Remove membership before destroying a handle. A failed registration must not change any prior set. Membership alone grants no right to retire GPU work.

- For legacy barriers, synchronization2 image barriers and host transitions, substitute GENERAL only for PRESENT_SRC_KHR in either layout field of a registered image. Preserve every other image, stage, access, range, queue family and extension pointer. Never mutate application arrays. Forward untouched arrays by their original address. Check for active private images before scanning, delay the object lock until a present layout occurs, and release it before calling down. Keep up to eight changed-array entries on the stack.
- For a wait on multiple events preserve the number and order of dependencies. Copy only the image arrays requiring substitution. Keep all scratch storage alive for one synchronous lower call. Do not split an event wait. Return allocation failures directly from host transitions. On void commands preserve structural recording and remember the first failure per command buffer until end, giving the driver error precedence. A fresh begin clears the old error.
- Validate pointer identity on unchanged paths, mixed native and private arrays, large lists, per-device isolation, nested dependencies, handle retirement and reentrant lower callbacks. Run the offscreen readback test with simulated application present layouts on the write side. Render pass variants and implicit transitions are separate work.

### Synchronous private copy to a real swapchain

Use an explicit diagnostic opt-in and a separate Xlib client under the guarded headless server. Require a single application graphics queue, a distinct private graphics queue of the same family, Vulkan timeline support and enabled swapchain maintenance fences. Limit the first probe to matching SDR color formats, transfer-destination usage, exclusive sharing, a single layer, explicit image barriers and no application presentation extensions. Reject unsupported requests. Keep the previous native tests unchanged.

- The caller draws into two to eight ordinary device-local images with transfer source usage added. Publish their layout registration, image list, acquisition pool and mutable owner together after initialization. Lower image handles remain private. Release images explicitly before presentation in one client test and verify the resulting reacquisition.
- One reusable copy command slot waits for its previous copy fence before resetting the pool or reusing its lower acquire signal. Acquire one real image, wait for the previous maintenance fence on that index, then record the full direct copy and transition the destination to PRESENT_SRC_KHR. Consume application and lower acquisition waits once on the private graphics queue, publish its release value and signal a binary semaphore belonging to that lower index. The application queue presents with just this semaphore and a maintenance fence. Do not wait for device idle between frames.
- Before copy submission, failure releases the pending application token with the original waits. A failed submission or presentation stops further acquisition. Never queue a second present for the same image. Track copy completion separately from presentation fences. Drain before releasing any recorded resources. For this isolated single-threaded test allow terminal idle and blocking fence waits at destruction. A failed wait without completion evidence cannot authorize reuse or destruction.
- Check application enumeration and short buffers, both acquisition forms, alternating legacy and synchronization2 transitions, explicit release, accepted copies and presentations, timeline completion, retirement and recreation. Validation below the layer checks the real backing resources. This exercise covers no frame generation, render pass variants, asynchronous worker, scaling or format conversion.

In the private diagnostic client only, optionally interrupt the fourth frame of the first swapchain immediately after lower acquisition or after a successful private copy. Return OUT_OF_DATE to the client and verify the result array. In the first case release the source with its original waits. In the second case the copy has already consumed those waits. Keep a lower acquisition fence for the case where no copy is submitted, and explicitly release the unpresented lower image after draining. The first swapchain must show three completed presentations and four release signals in either case. Create a second swapchain and require all 24 frames to succeed.

The `--wsi` script now builds the separate `private-probe` example and runs it in both layer orders under Xlib. Private routing requires the diagnostic layer, `FGVK_RUST_PROBE_PRIVATE=1`, the exact probe application name and Vulkan 1.3. The normal run does two 24-frame cycles. The interruption runs select `FGVK_RUST_PROBE_FAULT=acquired` or `copied`. On the RTX 4060 Laptop GPU the six private runs presented 204 frames and confirmed 204 maintenance fences. Four interrupted calls each returned one unpresented lower image. All four replacements completed 24 frames. Synchronization validation reported no errors. These results measure accepted queue calls and resource retirement, without measuring scanout.

### Verifying the lower image contents

Keep the first private cycle on the direct presentation path. On the replacement only, request transfer-source capability as well, and verify a different solid color on each of 24 frames. Read every pixel from the actual lower image into a single reusable host-coherent buffer after the private copy and before transitioning it to PRESENT_SRC_KHR. Use a transfer-to-host barrier and inspect only after the corresponding copy fence or terminal drain, including the last frame. Compare native RGBA or BGRA bytes and the expected frame number. Reject skipped, stale or corrupted output. Keep this additional transfer and mapping entirely within the diagnostic layer. This measures the image passed to presentation, before composition.

On the RTX 4060 Laptop GPU each of six replacement swapchains returned all 1,382,400 expected pixels across 24 frames at 320×180, for 8,294,400 matching pixels total. A separate negative control changed only the final frame's blue channel in a temporary client. The check reported the first pixel of frame 23 and only 23 verified frames despite all 24 successful presents and retirement fences. Use the full test script to enforce the count, since a diagnostic observed at swapchain destruction cannot change a completed present result.

### Three in-flight copy slots

Allow three submitted copies before the host must recycle a command pool. Each slot owns its command buffer, lower acquisition semaphore and fence, copy fence and optional readback buffer. Select slots by successful copy ordinal. Before reusing a slot wait for both of its fences, verify that ordinal's pixels and reset only that slot. Keep the presentation wait and maintenance fence with each lower image, independent of slot rotation. A slot count measures outstanding host bookkeeping and does not establish simultaneous GPU execution.

Remember the exact acquisition slot and lower image until presentation consumes the image. Interruption before submission leaves no copy fence to wait on. Interruption after submission advances the ordinal and leaves a final copy to verify. Drain remaining copies oldest first, including a partial rotation, and release any unpresented image after its acquisition fence completes. In both validation orders require 21 slot reuses and three final copies for each 24-frame cycle. Enable readback on the interrupted cycles too, requiring one reuse and two or three final copies respectively. Retain one full normal cycle without readback.

On the RTX 4060 Laptop GPU all eight full cycles reused slots 21 times and drained three copies at shutdown. The four interrupted cycles each reused one slot and drained the expected two or three copies. The probe checked 8,294,400 replacement pixels and 806,400 interrupted-cycle pixels in the two validation orders, with all 204 submitted presentations retired.

### One deferred presentation per private swapchain

The opt-in worker test keeps caller-side copy submission. Accept a frame for deferred presentation only after submitting its original waits and the lower acquisition wait. Hand an owned lower swapchain, image index, copied semaphore and maintenance fence to one persistent thread. Build the presentation structures there and call the downstream function on the same-family private graphics queue under the private queue mutex. Keep all application arrays, result storage, extension chains and application queues out of the worker. Preserve the synchronous path as a control.

Allow one unanswered request. Internal acquisition polls completion without waiting for a reply. Resolve the previous request before acquiring another lower image. Distinguish an operation rejected before the lower call from an enqueued presentation returning OUT_OF_DATE. Only enqueued work owns a presentation fence. Publish delayed hard failures to subsequent acquisition and retain suboptimal feedback until observed. Never repeat an uncertain call or release an image without knowing whether it was presented.

Drain replies before taking private queue locks in application queue and device idle calls. A completed host call alone cannot retire presentation resources. Join the thread before teardown, wait for pending fences and release any unpresented acquisition. Exercise a queue idle in mid-cycle, a device idle at the end and a new swapchain on the same device. Interrupt a fourth handoff on the worker before it enters the driver. Require four accepted handoffs, three presentations, four copies and a failed next acquisition, followed by a healthy replacement. Test with Xlib thread support and both validation orders. This stage does not dispatch generation work or defer consuming application waits.

Also render the fifth source before handing off the fourth in a separate cancellation run. The fifth present must resolve the fourth reply, release the already rendered fifth source with exactly its own waits, and return OUT_OF_DATE through the call and its result cell. Require five release signals, four copies, three retired lower images and one unpresented acquisition. Submit no fifth lower request. Exercise this ordering directly without a sleep or an intervening idle call.

Test the other side of the handoff by injecting feedback after a successful lower present on the fourth frame. A synthetic OUT_OF_DATE must leave four fence retirements and no explicit lower release. A synthetic SUBOPTIMAL must survive an intervening queue idle, reach the fifth acquire once and allow all remaining frames through. Preserve real driver errors. These injections check layer behavior with real synchronization objects and do not simulate a compositor resize.

The portable gate now enables the diagnostic layer feature for worker tests without loading a driver. It checks nonblocking polling, a second handoff while busy, a disconnected thread, shutdown with an unread reply, feedback after an empty poll and classification of lower errors. The headless script sets `FGVK_RUST_PROBE_WORKER=1` for the worker, cancelled, ahead, enqueued and suboptimal cases. The enqueued test initially missed its injection on a real SUBOPTIMAL result. Both SUCCESS and SUBOPTIMAL accept the presentation. The test now injects after either and records the original result. Other frames may independently emit genuine warnings, so the portable ring test verifies single consumption.

On the RTX 4060 Laptop GPU the full script in both layer orders checked 360 worker handoffs, including four deliberate cancellations, and 204 synchronous lower presentations. All 560 enqueued presentations retired. Across the direct and worker cases 422 readbacks matched all 24,307,200 pixels. The two enqueued error cases exercised both original lower results. All ten replacements after interruptions completed 24 frames with no validation errors or synchronization hazards. These counts measure synchronization and content before composition. They do not measure scanout, latency or throughput.

### Allocation failure during deferred presentation

Follow the [deferred failure rules](WSI-ISOLATION.md) and the private release sequence in `internal_images.cpp`. Retry the same deferred lower presentation once on host or device allocation failure. Neither allocation error has consumed the copied binary semaphore or associated its presentation fence. Send all other results through the normal classification without replay. Keep the synchronous control unchanged.

After two allocation errors report the last error to the source ring and stop further acquisition. Drain the already submitted binary signal on the private queue with its untouched maintenance fence, no commands and the next private release timeline value. Allow the drain one allocation retry as well. Do not recycle another application image. Publish a value and associate the drain fence only if accepted. In all cases retain the unpresented lower image for explicit release at teardown, with the original copy still covered if even the drain failed. Keep this fence separate from the count of enqueued presentations.

Inject allocation failures before the fourth driver call, without exhausting real memory. Verify a single failure still yields 24 lower presentations. With two failures require three presentations, four copies, a fifth private timeline signal, a completed drain fence and the original allocation error on the next acquire. Verify a successful replacement. Use the portable fake driver to check exact retry arguments and unsuccessful drain handling.

The `retry` and `drain` cases passed in both validation orders on the RTX 4060 Laptop GPU. All four cases retried exactly once. Both repeated rejections completed the separate drain fence and explicitly released the unpresented image. The final 20 private runs handed 512 frames to the worker, retired 710 lower presentations including the synchronous controls, and verified 30,297,600 pixels across 526 readbacks. The 12 replacements after injected failures each completed all 24 frames. No GPU memory was exhausted by the tests.

### Fixed batches on the private graphics worker

Exercise `Pacer::cap` and `Pacer::capped` on real Vulkan submissions, using the detached Fixed route from `real_frame_pacer.hpp`. Use an explicit diagnostic client with two through five independently painted application images per group. These inputs stand in for already produced outputs, ending with the real slot. They exercise scheduling, synchronization and transfer only. They do not exercise interpolation or backend admission. Keep the ordinary one-image controls and their exact error behavior.

- Share one bounded handoff implementation for individual presentations and complete batches. Separate source wait consumption, copy submission and lower presentation. The worker takes exclusive ownership of the mutable output state for a batch and returns it with its reply. No second worker, application pointer, application queue access or lower acquisition on the producer while a batch is active. Internal image acquisition must still be able to poll without blocking for the worker.
- Require enough private source images for a complete group. Submit each client wait once on the private graphics queue at ALL_COMMANDS with its own readiness fence. Keep the pending source index until the worker copies or releases it. Wait for the group's fences outside the queue mutex. All copies are later submissions on this same queue. Acquire and present one lower image at a time. Never wait for the GPU, sleep or join a worker while holding the private queue lock.
- Use one monotonic origin per swapchain. Reserve a source return deadline for a complete group. Hand the group to the worker before waiting for that deadline on the producer. After GPU readiness, schedule the whole group with a 60 Hz output rate and a source rate of 60 divided by group size. Wait on absolute output targets, retaining the last output across batches. If readiness misses an entire slot and the policy rejects the plan, restart spacing from readiness without a catch-up burst. Measure worker dispatch separately from caller return and physical scanout. No busy waiting.
- Idle and teardown drain a partial group as well as an active one. No deadline for an incomplete source. On terminal failure release every still-pending source exactly once, report the error and retain all existing lower image and fence evidence. A missing worker reply cannot authorize cleanup.
- Check both validation orders, individual colors, deadline order, source return, readiness, per-image release counts, lower fence retirement and replacement. Inject a late group, an interruption within a batch and an idle with a short group. Verify clock arithmetic using deterministic timestamps independently of hardware timing.

The headless script selects `FGVK_RUST_PROBE_BATCH=2` through `5` with the private worker. Each case runs twice per validation order on fresh swapchains. Each group member is a separate call with one supplied wait. The client checks the elapsed source budget on full groups. An idle call after four inputs forces a short group for sizes three and five. The four-input test delays the second readiness observation by two output intervals past its source deadline. The failure test stages six sources in two groups of three and stops after the fourth copy. It requires six release signals, three presentations, one explicit lower release and a healthy replacement.

On the RTX 4060 Laptop GPU the ten scheduled runs delivered 438 fenced lower presentations. The worker used 132 full plans, restarted the two deliberately delayed groups and drained 16 partial groups. The shortest measured interval at the worker dispatch point was 16,671,023 ns. Scheduled readbacks matched 14,284,800 pixels. Across all 30 private runs, 1,148 lower presentations retired and 44,582,400 pixels matched, with no validation errors or synchronization hazards. This diagnostic uses a full output interval as the spacing floor, so sleep overshoot can accumulate. The measurements are taken before acquiring the queue mutex and do not establish scanout timing or game performance.

### Attached backend on a borrowed device

Before combining interpolation with WSI, exercise the attached provider independently on the Rust client's device. Use only the public attached API in `fgvk-backend/fgvk.hpp` and the borrowed Vulkan wrapper. Supply the matching headers and prebuilt archives explicitly. Keep all backend sources, shaders, weights and defaults untouched. Restrict this experiment to 64-bit Linux, the built-in provider, FP32 and RGBA8 SDR. No licensed DLL, external memory, installed layer changes or implicit plugin discovery.

- Use a versioned C ABI with a size check, opaque context, Vulkan status results, borrowed handles and caller-provided proc resolvers. No exceptions may cross the boundary. The caller owns queue synchronization. Bind each schedule to its actual queue and keep the provider and wrapper alive until explicit close after GPU completion.
- Use two alternating source images, three sets of up to four destinations and one timeline starting at zero. A submitted source signals one past the previous release. A history turn calls the history API and adds one. A generation turn passes the Rust plan's exact samples and adds the sample count. A rejected schedule that submitted no work needs explicit abandonment and consumes just the source value. Reject out-of-range sets and capacity, and stop before any counter wrap.
- Run history, generation at 2× through 5×, set reuse and a rejected schedule followed by continuation. Initialize both sources and use known uniform colors to test every generated pixel. Check the exact semaphore value, completion query and host readback before reusing each set. Bound the wait and terminate the isolated client if GPU completion is uncertain. Require clean synchronization validation. This serial diagnostic measures exchange correctness only.

Run `engine/rust/dispatch/test-backend-probe.sh ENGINE_SOURCE ENGINE_BUILD VULKAN_INCLUDE` with the engine directory containing both public include trees, its matching build containing both static archives and the Vulkan headers' include directory. The script builds a private adapter with no loader dependency and enables synchronization validation on the probe process. It requires a graphics and compute queue, timeline support and extended storage image formats.

The RTX 4060 Laptop GPU passed using the prebuilt local Sleet archives. After rejecting an invalid ABI size, the probe ran six history turns and six generated batches. A deliberately invalid output set after the third batch was rejected before provider submission. Abandonment and continuation reached the expected final timeline value of 37. All 1,105,920 pixels of the 18 generated 320×192 images matched the corresponding uniform input within one byte value per channel. This checks output selection and reuse across colors. Motion quality and equality with a C++ run remain separate tests.

### Generated outputs on the private presentation worker

Join the attached provider to the scheduled explicit layer in a separate headless test. Only the controlled client opts in. Bind the trusted adapter's absolute path at diagnostic build time. Use the layer's downstream resolvers and loader callback, with a graphics and compute queue in the application family. The client enables extended storage image formats. Check blit support for the surface and exchange formats. Treat RGBA and BGRA as different channel orders.

- One application present hands off one pending source. After its wait is consumed, copy to the provider source and signal the exchange timeline. Submit the provider on the same private queue under its existing mutex. Wait for completion outside the mutex. Use one output set, proving all prior reads complete before reuse.
- Present each generated image through its own lower acquisition, copy fence, semaphore and maintenance fence. Follow them with the real image. Only that last copy releases the application image. On interruption before the real copy the abort path still owns exactly one release. Keep the provider alive through worker join and device drain, including failed setup and interrupted groups.
- For a deterministic pixel oracle, alternate one history turn and one generating turn on matching colors, changing colors after each pair. A fresh 24-input swapchain at multiplier M must submit 12 history turns, 12 full groups, 12 × (M − 1) generated frames, 12 × (M + 1) lower presentations and exactly 24 source releases. Check both validation orders, replacement, readback and pacing. Keep separately painted batches available as controls.

Also exercise 5× continuously on a static asymmetric color with one history frame followed by 23 full groups. Require 116 lower presentations and timeline value 117 per swapchain. The client requests its ordinary image count, independent of multiplier. Interrupt a separate 4× run after copying the third generated image, before presenting it or copying the real frame. Expect two application releases, four verified copies, three retired presentations, explicit lower release, deferred failure and a complete replacement.

Run `engine/rust/dispatch/test-layer-probe.sh --generated` after the offscreen test. The controlled Xlib client runs in a separate headless Gamescope session. The script checks synchronization validation above and below the Rust layer. Resolve only the required physical-device queries through the next instance resolver. Requesting all global loader commands through this resolver caused a crash with validation above the probe during development.

The first twelve generated runs on the RTX 4060 Laptop GPU passed with the local FP32 provider. The worker processed 532 source inputs, generated 926 images and retired 1,454 lower presentations. In each deliberately interrupted run it withheld one generated image and its real frame. The checked swapchains matched 45,619,200 pixels. All four continuous 5× cycles retired 116 lower presentations using only three application images. The static and paired-color checks establish transport and reuse on this setup. They cannot distinguish the individual interpolation timestamps within a group of identical colors.

### Attached failure classification and recovery

Preserve negative driver results carried by typed Vulkan exceptions across the C boundary. Keep host allocation failures distinct from device allocation failures and use an unknown error for untyped exceptions. Have the offscreen client inject a failed command pool creation through a device resolver, require the exact device allocation error and verify successful attachment immediately afterwards. Never exhaust device memory to exercise this path.

After a successful source submission, reject one 4× generated batch before the provider can submit work. Require explicit abandonment at the copied source value. Deliver only the real frame, with the single original wait already consumed, and resume history and generation on the same context. The first pair contributes two real frames, followed by 11 normal pairs. Check 57 lower copies, 24 releases and a final exchange timeline value of 69. The replacement must complete all 60 outputs. Never assume a failed provider call was free of partial submissions.

The offscreen probe received `VK_ERROR_OUT_OF_DEVICE_MEMORY` exactly once from the injected command pool failure and successfully attached on retry. With the rejected batch added, all 14 generated runs passed in both validation orders on the RTX 4060 Laptop GPU. Each rejected batch abandoned source value 3 and resumed on the same context, followed by a successful replacement. Across 28 swapchains the provider generated 1,064 frames from 628 inputs. The two intentional interruptions accounted for the four skipped outputs. The lower swapchains retired 1,688 presentations and the readback checks matched 59,097,600 pixels. No synchronization hazards or validation errors were reported. The largest measured delay between worker target and dispatch was 12.05 ms. This serialized diagnostic still waits on the full generation timeline and uses a single output set.

### Live profiles on the attached route

Use an explicit test configuration path and the existing Rust parser and identity matcher. Share a settings owner across swapchains on the same diagnostic device. Parse immediately and force a fresh check on each swapchain creation. During presentation poll for file changes at most every 250 ms by a monotonic clock. Keep the last valid selection on read or parse failure. A valid file that no longer matches the client must be distinguishable from a broken update. Reuse owned snapshots on unchanged frames.

- The attached test uses the device's built-in FP32 provider with no external DLL or GPU selector. Match the real client executable. Capture process and device settings once and project later edits against that baseline, including on recreation. An unmatched valid reload suppresses generation while retaining the last resource shape. Unsupported initial profiles must not silently select a different provider.
- Drive active, disabled and reactivated frames from `profile::Runtime`. Warm up with three successfully submitted history frames at startup, after reactivation and after context replacement. Multiplier edits within capacity do not restart history. Disabled frames present the application source exactly once without advancing the backend timeline. Apply the source cap only while active and derive output targets from the applied multiplier and cadence. Keep the fixed 60 Hz test controls independent.
- Resolve a pending resource edit after a 500 ms quiet period. Allocate a complete independent attached exchange and its own timeline. The last real-copy fence and provider completion must both be proven before replacing or freeing the old context. Keep running the old context on failed allocation. Use real frames only if a candidate is prepared and the old resources are busy. Release superseded candidates and both active and pending allocations on teardown.
- Exercise startup at 5×, reduction to 2×, disable, reactivation at 3×, malformed TOML, restart-only changes, cap edits, a scale change and a replacement swapchain with unchanged application image count. Use a private directory for the test config. Never edit user profiles.

Run `engine/rust/dispatch/test-layer-probe.sh --live` after the offscreen adapter test. On the RTX 4060 Laptop GPU both validation orders passed. Each editing cycle retired 44 presentations from 24 application frames, including four real-only frames while off or unmatched. The malformed update retained the active profile. An FP16 request stayed pending while the source cap changed. A scale change replaced the attached exchange with a fresh timeline and three warm-up frames. Each replacement swapchain retired 66 presentations at a 20 Hz source cap. Across both orders 12,672,000 checked pixels matched. The original 14 generated-frame runs also passed.

### Independent client on the attached graphics queue

Allow an explicit opt-in client with an exact executable path and an explicit profile file to exercise the Rust layer without a special Vulkan application name. The initial control uses Vulkan 1.3, one graphics presentation family and a supported SDR swapchain. It uses explicit barriers and transfer usage. The render pass and color attachment cases below expand that coverage. Preserve other application queue requests and take a separate private graphics queue. This route supports the graphics queue at index zero and a single swapchain per present. Keep the ordinary forwarding controls separate. Never enable diagnostic pixel comparisons or fault injection on this route.

- Use surface maintenance extensions that were enabled on the parent instance. Check physical support for device maintenance, timeline semaphores and extended storage image formats. For the attached device enable the extended format bit through the appropriate legacy or Features2 feature block. Preserve application memory, unrelated fields and the untouched tail. Advance the real loader link before making any required private prefix copies. Refuse ambiguous requests or uncopyable prefixes.
- Use an independent, unmodified Vulkan program with multiple application queues, prerecorded commands, a transfer-destination and color-attachment swapchain, and synchronization2 submissions. Run only on the isolated headless display. Require the correct history, generation, release, acquisition and presentation counts and validation in both layer orders. A native pass-through run cannot qualify as frame generation.

When the caller supplies an old swapchain, drain its pending worker and stop future private acquisitions before passing it to the driver. Keep the old mapping, images and fences until explicit destruction. The old chain remains retired even when lower creation fails. An already acquired private image may still arrive at presentation. Consume its wait and release it with an out-of-date result without attempting a new acquisition on the retired lower chain. Exercise the handle replacement and a subsequent independent swapchain on both validation orders.

### Application presentation IDs

For the independent client also accept the present ID 2 and present wait 2 swapchain flags. Preserve the application's entire ID namespace. Accept only a single ID structure from either KHR generation for one swapchain. Copy the scalar ID and retain its original structure tag and null-array semantics. Reject unsupported chains before staging a source. Attach the ID to the first output of the batch, see [Which output carries the ID](#which-output-carries-the-id). Retain the layer's maintenance fence on every output. No generated frame consumes an application identifier.

Resolve a group carrying caller IDs before returning to the producer, so a subsequent application present wait always addresses an already submitted ID. Preserve the ordinary deferred path for calls without metadata. Application wait commands continue to reach the driver. Test with an independent client that requests ID2 and WAIT2, uses monotonic IDs and waits for earlier presentations during the run. Verify teardown and replacement.

### Replacement with an outstanding application image

Provide a checked-in reproducer for the original KHR presentation IDs and waits. Use the independent route with an exact executable path and a temporary 3× profile. Submit five real frames on each of two chains, including generated groups after warm-up. Wait on the exact nonzero application ID immediately after each identified present. On the old chain, pre-render a sixth image before the fifth present and omit metadata on the fifth so the worker may still be active during replacement. Replace the chain, then present the sixth image to the retired handle with an ID. Require out-of-date from the call and its per-chain result, a release on the old timeline, and no submission of the sixth ID. Restart the ID sequence on the new chain. Retire both under validation with all application waits accounted for.

### Independent client results

After building the offscreen adapter, run `engine/rust/dispatch/test-layer-probe.sh --replace` for the checked-in Xlib reproducer. The RTX 4060 Laptop GPU passed both synchronization validation orders. In each order the client completed nine immediate KHR waits using IDs above 32 bits. The old chain retired nine presentations for five submitted frames and released the sixth acquired image with out-of-date feedback. Its release counter reached six. The replacement restarted its ID sequence, completed all five waits and retired nine presentations with release counter five. No readback or injected errors were enabled.

The optional `engine/rust/dispatch/test-layer-probe.sh --client PATH` runs a compatible local test executable. The executable must accept FIFO mode 2 as its first argument, use the harness environment for its 112-frame replacement sequence and log the completed frames. Both tested executables are external test inputs. They exercise three requested application queues, synchronization2, ID2 and WAIT2 on a 1280×720 SDR surface. The script selects a temporary 3× profile at 40 Hz and requires both display sockets to differ from the parent session.

On X11 and mapped xdg-shell, each validation order completed three chains per client. Across twelve chains the clients submitted 1,344 frames, the provider generated 2,616 outputs, and 3,960 lower presentations retired. Each client waited on the ID two frames back starting at frame three, for 1,320 successful waits in total. A separate Wayland surface without a shell role stalled after its first FIFO frame both with and without the Rust layer. The native Wayland result covers mapped windows only.

These probes check ownership, counts and completion. Pixel comparisons run separately on controlled inputs. Timing with synchronous ID publication, motion quality, game compatibility, detached transport and mixed-output performance still require qualification before a shipping switch.

### Implicit presentation transitions

Support applications that use render pass initial and final layouts on private images. Follow the compatibility rules in the pinned Vulkan render pass chapter and the behavior of `swapchain/present_layout.cpp`. A render pass can predate the first swapchain and can be used with different compatible framebuffers.

- Keep the original pass and create it with the caller's allocator and untouched description. For passes naming PRESENT_SRC_KHR, own the arrays, nested references and supported input extension chains required for later creation. Never retain application storage or replay output feedback. Unknown nodes leave the original usable on native attachments. Fail recording explicitly if a required private variant cannot be built.
- Track private views and their indices on ordinary framebuffers. For imageless framebuffers resolve the actual views at begin. Select a compatible pass for the intersection of private and presentation attachments. Change only their PRESENT_SRC_KHR initial and final layouts to GENERAL. Keep all other layouts, subpass references, clear values, contents, handles and extension data intact. Cover legacy, core 2 and KHR 2 creation and begin commands. Skip lookups on inactive devices and avoid allocating during ordinary cached recording.
- Keep ownership per device, account for repeated handles, and destroy cached passes with their own allocator after the last matching destroy. Keep lower calls outside the device object table lock. Roll back successful lower creates on failed publication. Record selection failures through the existing command-buffer error path and forward a complete begin so end calls stay paired.
- Check mixed attachments, different private subsets, reuse, destruction, unknown chains and invalidated caller storage. Exercise real render-pass clears, including imageless attachments, on a generated-frame route with both layer orders. Confirm actual lower pixel values, validation, presentation counts and cleanup. Preserve the existing explicit-barrier controls.

### Application wait lists and per-present modes

The independent attached worker must accept empty, single and multiple binary waits on the selected application queue. Stage all waits exactly once at ALL_COMMANDS before handing off the source, preserve inline storage for normal lists and report allocation failure before consuming waits. An empty list still orders preceding work on the application queue before the private worker reads the source. Preserve the existing private diagnostic paths. Cover waits supplied with rejections after replacement.

Support an independent swapchain that declares a maintenance1 compatible present-mode list. Preserve the lower create chain and own the allowed modes. Accept a single per-present mode alone or with either KHR presentation ID structure in either order. Apply an explicit mode switch to the first output of its group so subsequent outputs inherit it. Keep IDs on the final real output and private fences on every output. Preserve the normal synchronous publication guarantee for IDs and the deferred behavior of mode-only calls. Reject duplicate or unrecognized metadata, unusable counts and undeclared modes before consuming waits. Exercise exact scalar capture, order, retries and mode routing under both validation orders.

### Color attachment swapchains

Accept a client requesting only COLOR_ATTACHMENT for its swapchain. For private rendering query the original surface's transfer-destination capability and add TRANSFER_DST to the lower create description only when supported. Preserve all other fields, the allocator, the caller's create description and native forwarding. The source image may privately require TRANSFER_SRC. Keep the original application usage on its image views unless the caller already supplies an explicit view usage. This preserves the inherited usage required by imageless framebuffers. Test both color-only rendering and color plus readback with ordinary and imageless attachments.

Check the image format limits for both added usages before requesting them, including the exact extent and sample count. Validate the private route's flags and creation chain first. On a rejected replacement the old swapchain still retires. Pass the original valid request to the driver for that retirement, discard any successful unpublished replacement, then allow a fresh chain on the same surface while the retired handle is still live. Exercise this with a deferred-allocation replacement outside the supported subset.

Destroying an independent swapchain synchronizes its private queues and presentation fences. It must not require idle access to unrelated application queues. Track completion of each application-queue signal used to stage an empty wait list, including when the following private submission fails. Preserve application-requested idle call semantics.

### Render pass and presentation results

Run `engine/rust/dispatch/test-layer-probe.sh --passes` and `engine/rust/dispatch/test-layer-probe.sh --modes` after the backend probe. Both passed on the RTX 4060 Laptop GPU with synchronization validation above and below the Rust layer.

- Across both orders the render pass client recorded 96 source frames, evenly split across legacy, core 2 and KHR 2 commands. Half used imageless framebuffers. The worker presented all 96 sources and 96 generated frames. The first cycle in each order used only COLOR_ATTACHMENT. The second requested TRANSFER_SRC as well and verified 5,529,600 pixels across the two orders. Neither requested TRANSFER_DST.
- The mode client switched between FIFO and IMMEDIATE on two swapchains per order. Each order submitted eight mode requests and completed nine application ID waits across 18 lower presentations. It supplied zero, one, two and seventeen semaphore waits. Before a zero-wait present the client waited on a submission fence to complete its layout transition. A rejected replacement retired the old chain, a fresh create succeeded and a stale image returned out-of-date without forwarding its ID or mode.
- These checks cover generated clears, metadata routing and retirement. They do not measure latency, exercise concurrent application submissions during destruction or inject a lost device between a bridge signal and its private wait.

### Provisioning independent clients

For an opted-in Vulkan 1.3 client requesting a surface without either surface maintenance extension, negotiate the missing capabilities through the loader's global enumeration command. Keep the library handle alive through that call without adding a link dependency on the Vulkan loader. Use only advertised names and the matching device feature. Keep clients that already request maintenance on their original extension path. Private diagnostic and forwarding controls skip this optional lookup.

Use the original KHR ID and wait replacement client as the independent control. Request surface and Xlib at instance creation, omit explicit timeline and maintenance device extensions and features, and retain the application's synchronization2, ID and wait requests. Require the same generated outputs, immediate waits, old-image release and retirement under both validation orders. Keep explicit EXT maintenance in the mode-switch control.

The RTX 4060 Laptop GPU passed the revised `--replace` test in both validation orders without explicit maintenance or timeline requests. Each order produced eight generated frames, retired 18 presentations, completed all nine waits and released the stale image. The `--modes` control still exercised the application's explicit EXT path. The layer binary had no direct Vulkan loader dependency.

### Attached queue overlap and recovery

For the private provider controls, keep the existing provider and one logical device. Prefer an available private compute family, then a second private queue in the graphics family, then the private graphics queue for both. Preserve application indices and priorities. Only the exchange images use concurrent sharing when the two private queues belong to different families. Use the private provider queue during setup and scheduling. Serialize host access to each queue. The single output set remains sufficient when the next source signal follows every read of the previous set on the presentation queue.

- In the private controls, stage caller waits once on the presentation queue. Queue the source copy after them and after the previous provider release. Signal its source value to the provider. Use alternating source command buffers with per-slot completion evidence. Avoid host waits for the staged application render, previous real frame and entire generated batch on the ordinary path.
- For a source value S and N outputs the provider signals S+1 through S+N. Submit the copy of output i waiting for S+i+1 and the acquired lower image. History alone releases S+1. A proven pre-submit rejection abandons exactly S. A submission of unknown extent must never be treated as an abandoned source. Preserve the real image release and caller ID ordering on every path.
- Prevent reuse while a reader is pending. Replacing a live exchange requires completion of both the provider and the last source and output transfers. Drain both private queues on retirement. Check rejection, retry, interruption, live edits, replacement and multiple clients under synchronization validation. Report evidence of early copy submission separately from GPU execution timing.

If both attempts to enqueue the source copy fail for lack of memory, no provider submission occurred. Keep the source cursor unchanged, deliver the real image and apply the existing recovery delays. After the delay submit three history frames and one midpoint probe. A successful lower presentation group re-enables the full multiplier. Exercise this on a 3× live configuration with two swapchains and a single injected failure on the first one.

For provider failures, allow the adapter to ask the backend whether the copied source can be abandoned after a standard scheduling exception. Only success authorizes advancing by that source and entering the normal delayed recovery. On refusal, quarantine the exchange for the rest of the swapchain. Continue real copies and do not wait for a missing output value, reuse the exchange or free it during live replacement. After both private queues drain, destroy the owning provider directly if the last batch failed. Its last completion fence may never have been submitted. Propagate explicit device loss results. Inject failure at the first provider submit and again after a successful prepass in separate controlled runs. Verify a healthy replacement in each case.

Use a dedicated overlap measurement at 1280×720, 5× and two validation orders. Sample whether the first generated copy fence signals while the provider timeline is still below its last output. This bounded diagnostic wait belongs only to this measurement. Do not sample these counters or wait for measurements in independent clients. Check a forced shared queue, explicit FP16 and a user-supplied DLL independently.

Repeat the first-copy measurement with the local FP32 Lossless profile at 5×. Count all presentation fences and model loads independently of the offscreen pixel comparison. Exclude readback transfers from this timing control. Limit diagnostic first-copy waits to 50 ms and count timeouts separately.

### Attached color and precision

Use the format and color space pairs in `color_pipeline.cpp`. Preserve 8-bit SDR, high precision SDR, HDR10 PQ and linear scRGB semantics across exchange creation, copies and live replacement. Keep high precision data in RGBA16F regardless of the shader precision choice. Do not guess HDR semantics for ambiguous pass-through surfaces. Validate format features before creating images.

Match the Wine exception in the existing color policy. Require both a mapped Windows executable at instance creation and a live surface created with vkCreateWaylandSurfaceKHR on the same instance. Only then interpret PASS_THROUGH packed 10-bit as PQ and RGBA16F as linear scRGB. Remove origin information before destroying a surface. Preserve normal SDR interpretation elsewhere and check the full exchange image usage against device limits.

Select the backend once from the device startup profile. Preserve its DLL path through hot reload and recreation, report a restart for backend changes and never substitute optical flow for a requested Lossless provider. Treat the DLL only as a local user-provided input. Pass the selection and color encoding through a versioned attached adapter. Require advertised and enabled shaderFloat16 for FP16 requests. Preserve core 1.2 and standalone feature requests without duplicates, prefix mutation or changes to unrelated flags. Test the feature chain, invalid DLL handling, local provider selection and offscreen color controls separately from surface presentation. No edits to optical flow, shaders or provider sources.

### Attached validation results

The 64-bit opt-in layer ran with Khronos synchronization validation above and below it on the RTX 4060 Laptop GPU. The provider used family 2 and private graphics copies used family 0. Installed implicit layers were disabled. Rebuild the v2 adapter with `test-backend-probe.sh ENGINE_SOURCE ENGINE_BUILD VULKAN_INCLUDE --extended --lossless PATH` before running the layer controls. The adapter links the existing local provider and reads the licensed input in place.

- `test-layer-probe.sh --overlap-lossless PATH` retired 432 lower presentations at 5×. The first generated copy completed before the last timeline value in 84 of 84 batches in the first run and 81 of 84 in the repeat. No measurement waits timed out. The built-in `--overlap` control queued copies early but recorded no early first-copy completions across 92 batches in either run. Its readback chains verified 213,811,200 pixels per run. The observations establish ordering. They cannot establish simultaneous shader execution or a latency gain.
- `--recovery` injected two rejected source attempts, a rejected provider prepass and a failed first synthesis submission after the prepass. All 642 lower images in the final run matched across 12 chains. The two recoverable failures resumed at a midpoint after three history frames. The broken context delivered the remaining 19 frames as real images and its replacement completed 66 presentations. `--shared` passed on the single private graphics queue.
- The offscreen controls checked 1,105,920 pixels each for SDR8, built-in FP16, high precision SDR, scRGB and HDR10 PQ. The local FP32 DLL reproduced all 1,105,920 pixels on a fresh context. Against flat inputs, four outer-edge pixels exceeded a 12-level absolute error, with the largest channel difference of 145 at the bottom right. Interior channel maxima were 1, 4, 2 and 6. Require exact replay, no interior error above 12, at most 32 edge outliers per frame and a mean absolute error of at most 0.1 per channel in each frame. This checks repeatability and gross corruption on these inputs.
- `--fp16` and `--lossless PATH` each passed the independent replacement control. The available DLL lacks the native FP16 model. A separate `--lossless-fp16 PATH` request reported missing resource 304 and no supported relocated table. No fallback was used.
- `--client PATH` passed on X11 and mapped Wayland. An initial `--client-high PATH` Wayland test stalled after its first frame. Native controls completed, and two subsequent 10-bit SDR runs completed both validation orders, each retiring 1,980 presentations. The initial stall has no confirmed cause. HDR transfer functions were checked offscreen. The Wine surface rule has portable tests. Physical HDR scanout, game performance, AMD and Flatpak remain unverified.

### Native Lossless Scaling backend

`engine/rust/backend` holds models that run on a borrowed device. It has no Vulkan loader, window system or knowledge of presentation. `graph.rs` describes a model's images and compute passes as plain data, so tests check the ordering rules without a GPU. `gpu.rs` allocates and records a graph. `context.rs` runs it on the attached timeline. `lossless/` reads the user's DLL, validates and translates its shaders, and builds the graph. The dispatch crate's `backend/native.rs` opens it with the same request the C++ adapter receives, so the renderer and its recovery rules do not change.

- Read the DLL as untrusted input. Bound every offset, count and total size, and check each shader's exact bindings before the driver sees it. Keep translated shaders for the process, keyed by file identity. Never write DLL content to disk. Only the driver's compiled pipelines go to the cache file below.
- Record all commands when the context opens. A running batch only writes its timestamps to mapped memory and submits once. That call accepts the whole batch or none of it, so a refused batch can always be abandoned unless the device is lost. An abandoned source advances both the timeline and the history position, as in C++.
- Wait at most 250 ms for the oldest of three batches in flight. Timestamps live in a slot for each phase and output, so changing them needs no idle GPU.
- Fill every history slot from the first source. C++ samples a slot it has never written for its first output, which therefore depends on old memory content. This is the only intended difference in output.
- Use the DLL's own Vulkan stages, in FP16 if requested and present, otherwise in FP32. Translate its DirectX stages only when it has no Vulkan ones. Each table must prove its precision. With the DLL of the `lsfg-vk` branch (SHA-256 `626b196d…`), Vulkan FP32 and translated DirectX outputs were identical on an RTX 4060 Laptop GPU, in SDR and HDR10 and in both quality modes.
- The shaders that convert HDR10 to linear light and back have a Rust copy. `engine/scripts/generate-color-conversion-spirv.py` writes it with the C++ header, and its check compares both.

Build `parity-probe` with `cargo build --release -p fgvk-dispatch --features driver-probe,backend-probe --example parity-probe`. It feeds the same moving pictures to both backends, including history-only batches, two to four outputs per source and three output sets. It fails on any differing byte after the first output, and when overlapping batches change a result.

On the RTX 4060 Laptop GPU with the local DLL, 20 of 21 outputs were identical in each run. The runs covered all four encodings, both quality modes, motion scales from 0.5 to 1.0, and even and odd sizes from 640×360 to 3840×2160. The first output differed for the reason above, and with the history fill disabled all 21 matched in the two modes tried. Two runs under core and synchronization validation reported nothing. In sustained runs of 600 batches the two backends differed by at most 1%, for example 3.39 against 3.41 ms at 2560×1440 in quality mode. Setup with warm caches took 61 to 74 ms against 106 to 111 ms in C++. All `test-layer-probe.sh` modes except the client and FP16 ones passed. The DLL here has no FP16 or SPIR-V stages, so those paths and the RADV pipeline split have only portable tests. No game, AMD GPU, HDR display or Flatpak was tested.

### Native optical flow

`engine/rust/backend/src/flow.rs` selects a model by the same rules and environment overrides as C++. `flow/sleet.rs` and `flow/portable.rs` build the graphs of Sleet and of the portable and local models. The shaders and weights are not copied. `build.rs` reads them from the C++ headers that `generate-optical-flow-spirv.py` writes, so both renderers run the same code.

- `FGVK_FLOW_SHADERS` names another source tree's `optical_flow` shader folder at build time. `stage-renderer.sh` sets it to the provider's source, because the current Sleet shaders live on their own branch. Without it the crate embeds the shaders of its own tree.
- Check every shader against the bindings of its passes before use. If a model's shaders are missing or belong to an older version, log the reason and use the C++ adapter. With this branch's own shaders, Sleet takes that path.
- A history-only batch computes only the brightness pyramid of its source. Fit motion once for each source pair, before its first output. The first batch must be history-only.
- Sleet has a separate shader for an output exactly halfway. Record both variants when the context opens and pick one for each output.
- Clear state that one batch leaves for the next. This includes the brightness images of the older source, which C++ leaves undefined until the first batch has written them.
- Compile pipelines on up to four threads, largest shader first, and keep them in `fgvk_rust_pipeline_cache.bin` in the user's cache folder. Every game shares the file. Replace it whole, ignore one over 64 MiB, and start again if the driver rejects it. Lossless Scaling uses the same file.

`flow-probe` (feature `flow-probe`) generates frames from a list of raw frames and times without the C++ adapter. `FGVK_FLOW_OVERRIDE` names a folder with compiled shaders to try in place of the embedded ones. Only this probe's build reads it.

`parity-probe` accepts `flow` or `sleet` instead of a DLL, a number of outputs and `fp16`. `PICTURES` names a file of raw frames. On the RTX 4060 Laptop GPU every output was identical to C++ in 48 configurations:

- Sleet in Fast and Quality mode, FP32 and FP16, with one, two and four outputs, on two parts of a recorded 2560×1440 game clip with fast camera turns.
- The local model at 1280×720 and 2560×1440, and the portable model in all four encodings, with one to four outputs, motion scales 1, 2, 4 and 8, and sizes from 200×150 to 2560×1440.

Four of these also ran under core and synchronization validation without a message. In runs without other load, batch times were within 1% of C++, for example 2.70 ms for both with Sleet Fast FP16 at 2× including the copies. Starting Sleet at 2× in the layer took 276 ms without the cache file and 18 to 25 ms with it. The first start of a new game, with an empty driver cache, went from 1.06 s to 0.06 s. No game, AMD GPU, HDR display or Flatpak was tested.

### Waits on present IDs

`swapchain/ids.rs` records, for each swapchain with a shared output worker, the newest ID accepted from the application, given to the driver, and finished by the worker. IDs only grow, so three numbers are enough.

- Hold `vkWaitForPresentKHR` and `vkWaitForPresent2KHR` until the driver has the ID, then forward the wait with the time that is left. A poll returns `VK_TIMEOUT` while the worker holds the ID. An ID the layer has never seen goes straight to the driver.
- When a newer frame replaces an image before any present, its wait completes in the layer. The specification allows this: a replaced image's wait may complete no later than its replacement's.
- When the worker stops, waits on IDs it still held return its error.

Before this, every present with an ID blocked until its whole batch had been shown. DXVK gives every present an ID. In the headless Gamescope client at 2× that cost 120 to 84 FPS under a light load and 103 to 41 FPS with the GPU saturated. With the registry both are back to the rate without IDs. Waits on the ID of the current present, one back and two back gave the same rate as C++ within 0.3 FPS in mailbox mode. In FIFO, waiting on the current present gave 57.8 FPS against 60.0 in C++, one run each. Validation reported nothing for IDs, waits and replacement in that client. Under headless KWin only the known `VUID-vkQueuePresentKHR-pSwapchains-01292` message remained.

### Present wait in plain FIFO

`VK_KHR_present_wait`, `VK_KHR_present_wait2` and their ID extensions reach the application as the driver offers them, with and without commit timing. The layer only makes sure that the driver has an ID before a wait on it arrives. Under headless KWin at 240 Hz without commit timing, a GPU-bound client at 2× ran at 74 real FPS without waits, 75 waiting one present back and 74 waiting two back. Waiting for the frame it just presented gave 53, and without the layer 76 instead of 102. One run each.

### Which output carries the ID

The first output of a batch carries the application's present ID. That is when the frame would have been shown without frame generation. A present with explicit timing keeps its ID on the real output, because timing is read back by ID.

D3D12 games wait for shown frames when VSync is on: VKD3D-Proton gives each FIFO present an ID and lets the game continue when that frame is on screen. The real output is held back by half the source interval at 2×. With the ID on it, the wait included that hold. The interval then grew by the hold, the hold grew with the interval, and the game settled far below its own rate. C++ 1.6.0 behaves the same way.

The test client under headless Gamescope at 2560×1440 and 240 Hz, with Reflex on, FIFO and about 11 ms of GPU work per frame, in real FPS:

| Waits for | ID on the real output | ID on the first output |
| --- | --- | --- |
| The current present, 2× | 32 | 60 |
| The current present, 3× | 22 | 60 |
| One present back, 2× | 86 | 95 |
| No wait, MAILBOX, 2× | 93 | 93 |

With lighter work and a slow stretch in the middle, waiting on the current present, the rate went 80, 40, 80 with the ID on the first output. With it on the real output it went 48, 20, 40 and did not recover within the run. One run each on the RTX 4060 Laptop GPU. About one start in twenty stalls at the second present in this setup, before and after the change, when Gamescope discards the first image before it knows the window.

### Presentation timing needs commit timing

`VK_EXT_present_timing` lets an application say when a frame should be shown. That needs a compositor with commit timing. There, the application gets the extension as the driver offers it, and its display times are followed (see [the application's own display times](#the-applications-own-display-times)).

Without commit timing the driver still offers the extension, with reports only. While a launcher profile applies, `vkGetPhysicalDeviceSurfaceCapabilities2KHR` then reports no support, for every engine, output route and present mode. VKD3D-Proton and DXVK pace themselves by waits on present IDs instead.

A present with a timing request does not block the application. It used to wait until the real output was out, which put our own hold into the game's present call. In Cyberpunk 2077 at 2×, turning VSync on in a running session took the game from about 80 to 40 real FPS and from about 30 to 100 ms between simulation and display.

### FIFO shows every output

In FIFO and relaxed FIFO the worker waits for a generated batch until it is finished, and it does not catch up by dropping generated outputs. Other modes keep their bounded wait. At about 17 real FPS in the test client, FIFO used to show none of 60 generated images and now shows all of them. C++ 1.6.0 showed none there either.

A queue that filled up during a hitch stays full while the source runs at half the refresh rate, because source and display then move at the same speed. Each queued output adds a refresh of latency: in the test client at 60 Hz with Reflex, the median time from present to screen was 56 ms, against 87 ms in C++ 1.6.0. Below that rate the queue empties by itself. This is how FIFO works, and nothing in the layer acts against it.

Rejected: a 4% lower cap until 50 outputs later, which rested on two chosen numbers, delaying one source by a computed number of refreshes, which repeated refreshes when the number was wrong, and holding the game's present until `wp_presentation` reported at most one output as not shown. The last one worked (29 ms) but made Wayland and X11 behave differently, because X11 has no such report.

One run each on the RTX 4060 Laptop GPU.

### Commit timing in FIFO

A compositor with `wp_commit_timing_manager_v1` can hold an output until a given time. The driver then reports absolute times in `VkPresentTimingSurfaceCapabilitiesEXT`. In that case, and if the application's device enabled `VK_EXT_present_timing` with `presentAtAbsoluteTime` and `VK_KHR_calibrated_timestamps`, the lower swapchain is created with the timing flag and every FIFO output carries the time at which it should be shown (`swapchain/direct/aim.rs`). VKD3D-Proton enables both, DXVK does not, so this covers D3D12 games. The application sees the same support.

Times are only used on a display with a fixed refresh. The compositor's `wp_presentation` feedback says when an output was shown and how far refreshes are apart, and one output per source asks for it. `policy/src/vblank.rs` then gives each output its own refresh:

- The last output of a batch is due at its slot plus one output step. It gets one of the first two refreshes from then on: the one that keeps the usual distance to the batch before it, in whole refreshes, or else the closer one. A source can be early or late by up to about one refresh without moving an output.
- The generated outputs are spread evenly over the refreshes before it. If that is not possible, the shorter gap is the one before the real output.
- The time sent is half a refresh before the chosen one. Compositors show an output at the first refresh from its time on, so small clock errors change nothing there.

This costs up to one output step plus two refreshes of latency. The worker sends each output as soon as it is finished, and the compositor holds it until its time. Generated outputs are sent once they are ready either way, and the real output gets one output step more notice. The slots stay the basis of the plan, so the next batch does not move. If the compositor needs longer, the output is shown as soon as it can be, as without a time. The pacing log records the time sent as `target_ns`. With VRR the compositor reports no refresh, and outputs carry no time. `FGVK_VRR_DISPLAY_TIMES=1` gives them one for a comparison: the slot of the output plus one output step, sent once it is finished. One Cyberpunk 2077 benchmark each way with VRR on KWin 6.8.4, at 2x and about 84 real FPS, was worse with times: midpoint error median/p95/p99 85/521/782 µs against 68/314/616 µs, and simulation to screen median/p95 33.8/41.8 ms against 30.5/37.6 ms. Neither lost an output. The option stays off by default.

The time is converted to the swapchain's own time domain with `vkGetCalibratedTimestampsKHR` for each output. The driver's extension is used instead of the Wayland protocol, because a surface accepts one commit timer only and the driver may already own it. DMA-BUF output is unchanged, as it does not run in FIFO.

#### The application's own display times

VKD3D-Proton asks for a time on every FIFO present, one or more refreshes after the frame before. A sync interval above 1, such as VSync 60 at 240 Hz, is enforced this way.

- The time is a limit: the batch is not shown before it. It is converted to `CLOCK_MONOTONIC` from the time domain the application chose. If it asks for the nearest refresh, up to half a refresh earlier is fine. A relative time counts from the first output of the batch before.
- If the plan is earlier than the limit, the whole batch moves, and the next ones follow. The outputs keep their distance. Without a fixed refresh the worker waits until then instead.
- The requested report goes with the present ID, on the first output of the batch, in the application's time domain. The limit applies to the same output, so times derived from reports stay consistent. The real output follows by up to the hold.
- A full report queue costs that one output and does not stop frame generation.

`client/rx-game.c` in the test bench asks as VKD3D-Proton does. One run each in the hidden KWin at 240 Hz on the RTX 4060 Laptop GPU, 2× unless noted, with no other limit on the source:

| Asked for | Real FPS with timing withheld | Real FPS now | Real FPS without the layer | Outputs evenly apart now |
| --- | --- | --- | --- | --- |
| Every 4th refresh, nearest | - | 60.0 | 60.0 | 100% |
| Every 4th refresh, 0.5 ms early | 119.9 | 61.7 | 61.7 | 94% |
| Every 4th refresh, nearest, 4× | - | 59.9 | - | 100% |
| Every 3rd refresh, nearest | - | 80.0 | - | 1 or 2 refreshes |
| Every refresh, 84 FPS source | - | 84.0 | - | 1 or 2 refreshes |

Not yet tested in a game.

KWin 6.8.4 offers the protocol only with `KWIN_WAYLAND_SUPPORT_COMMIT_TIMING_V1=1` in its environment. The log then says `commit timing available, FIFO outputs carry their display time`.

The test client in FIFO under headless KWin at 240 Hz, one run each on the RTX 4060 Laptop GPU, with 3 to 4 ms of random unevenness in the source:

| Run | Times | Distance between outputs, in refreshes | Distance between real outputs, in refreshes |
| --- | --- | --- | --- |
| 60 FPS, 2x | Off | 2 in 86% | 4 in 74% |
| 60 FPS, 2x | Unaligned, before | 2 in 83% | 4 in 67% |
| 60 FPS, 2x | Whole refreshes | 2 in 99.8% | 4 in 99.6% |
| 84 FPS, 2x | Unaligned, before | 1 or 2 | 2, 3 or 4 |
| 84 FPS, 2x | Whole refreshes | 1 or 2 | 2 or 3 |
| 60 FPS, 4x | Whole refreshes | 1 in 100% | 4 in 100% |
| Target 120 | Whole refreshes | 2 in 100% | 4 in 95% |

Every output was shown at the refresh it was given, except at 4x, where all of them came one refresh later. 240 outputs per second leave no free refresh to catch up in. The first version for whole refreshes still sent each output at its slot. In a Cyberpunk benchmark with VSync 60 at 240 Hz with VRR off, 96.7% of its outputs were two refreshes apart, against 87% before, with none lost and a midpoint error of 166, 1964 and 2444 µs against 197, 2296 and 2637 µs. Sending early is not yet tested on a real display.

84 FPS cannot be even at 240 Hz. A batch is 2.86 refreshes long, so the middle between two real outputs is often half a refresh off.

The rest of this section describes the unaligned times used before, which were the slot plus one output step. The test client in FIFO under headless KWin at 60 Hz, one run each on the RTX 4060 Laptop GPU:

| Run | Timing | Midpoint error median, p95, p99 | Send to screen, median |
| --- | --- | --- | --- |
| 30 FPS, uneven load | Off | 0, 8.33, 16.67 ms | 12.0 ms |
| 30 FPS, uneven load | On | 0, 8.33, 8.33 ms | 43.0 ms |
| 40 FPS | Off | 8.33, 8.33, 8.33 ms | 10.4 ms |
| 40 FPS | On | 8.33, 8.33, 8.33 ms | 33.5 ms |
| 60 FPS | Off | 0, 0, 0 ms | 43.5 ms |
| 60 FPS | On | 0, 0, 0 ms | 45.2 ms |

40 FPS cannot be even on a fixed 60 Hz display. No output was skipped, and validation reported the same messages with and without it.

Cyberpunk 2077 benchmark on the real 240 Hz display, one run each, FIFO on Umbriel and on KWin 6.8.4. All ran at 83 to 84.5 real FPS except the 4x run, which the cap holds at 60. Two plain KWin runs with VRR in an earlier game session are left out. They reached only 81.8 and 81.4 FPS with a p99 of about 1045 µs, and a restart of the game ended that:

| Run | Midpoint error median, p95, p99 | Simulation to screen, median | Outputs not shown |
| --- | --- | --- | --- |
| Umbriel, plain, VRR off, 2x | 1835, 2338, 2781 µs | 31.8 ms | 0 of 10730 |
| KWin, plain, VRR off, 2x | 1922, 2375, 2764 µs | 37.0 ms | 28 of 10790 |
| KWin, timed, VRR off, 2x | 1944, 2388, 2849 µs | 37.7 ms | 50 of 10852 |
| Umbriel, plain, VRR on, 2x | 76, 322, 592 µs | 30.9 ms | 0 of 10680 |
| KWin, plain, VRR on, 2x | 74, 320, 565 µs | 30.3 ms | 0 of 10830 |
| KWin, timed, VRR on, 2x | 102, 430, 848 µs | 34.4 ms | 0 of 10832 |
| KWin, timed, VRR off, 4x | 72, 298, 2258 µs | 43.8 ms | 119 of 15356 |

The driver passes each time to `wp_commit_timer_v1.set_timestamp` unchanged, next to the FIFO barrier. The rest happens in KWin:

- **Lost outputs.** KWin clears the FIFO barrier when it has painted an output, not when the display has shown it. Without VRR it lets two painted frames wait for the display, and `DrmCommitThread::optimizeCommits` merges them if the first one missed its refresh. The first is then never shown. In the logs all but one of the lost outputs had their refresh directly before that of the output after them, which fits. With VRR only one frame may wait, and none was lost. KWin loses plain FIFO outputs in the same way, and in both modes it lost 15 to 20% of them in the first 30 seconds of a session at up to about 225 outputs per second. `VKD3D_DISABLE_EXTENSIONS=VK_EXT_present_timing` turns the times off for one launch.
- **When it loses them.** It paints an output about 4.5 to 8 ms ahead of its refresh and hands the one before it to the display 1.5 to 3.5 ms ahead of that one's refresh. So only outputs on neighbouring refreshes can meet, which needs more than half the refresh rate. A Cyberpunk benchmark with 120 outputs per second at 240 Hz lost 1 of 7680. Whole refreshes keep 120 outputs two refreshes apart. Not yet confirmed on a real display. With VSync off and without tearing, a newer output replaces one that still waits, so losses near the refresh rate are expected there.
- **Accuracy.** With a fixed refresh, KWin showed 91 to 95% of the outputs in three benchmarks at the first refresh from their time on and nearly all others one later.
- **Early outputs with VRR.** KWin holds a painted output until its time, but commits it ahead by its safety margin and accepts up to 0.5 ms less (`DrmCommitThread`, `DrmAtomicCommit::isReadyFor`). A display with VRR shows it at once instead of at the next refresh. The outputs appeared 1.47 ms early in the median, 1.62 to 1.16 ms from the 5th to the 95th percentile. That constant part does not hurt the pacing. Without a time KWin showed them 1.19 ms after their slot, 1.06 to 1.44 ms, in a later run.
- **Why VRR was worse with times.** The times themselves had a midpoint error of 96, 346 and 767 µs, close to the slots with 81, 320 and 701 µs, and the screen 102, 431 and 848 µs. Removing the output step, which varies between batches, from the shown times does not help (110, 434, 826 µs). Outputs with more notice were not steadier either. What remains is the larger spread in KWin. This was the first version, one run. Times with VRR have not been tested since.

The times added about 0.7 ms of latency without VRR and 4 ms with it. Without VRR they did not change the midpoint error, and with VRR it was higher with them. Plain FIFO with VRR on KWin matched Umbriel.

### Vulkan 1.2 application baseline

Accept independent clients requesting Vulkan 1.2 when the physical device also reports at least 1.2 and supports the required features. Use the existing timeline and legacy submit path. Preserve the existing 1.3 application tests and leave Sleet's additional requirements alone. Use the same replacement, acquisition and presentation ID control in both validation orders with a 1.2 application that requests neither synchronization2 nor explicit maintenance and timeline features. Require actual generation and retirement.

On the RTX 4060 Laptop GPU, `test-layer-probe.sh --vulkan12` and the original Vulkan 1.3 `--replace` control each completed both layer orders. Each order generated eight images, retired 18 presentations, completed nine application waits and released one stale image. This checks a Vulkan 1.2 application on a newer driver. A device limited to Vulkan 1.2 was unavailable.

### Local launcher contract

Stage a separate 64-bit development layer and attached adapter below `engine/rust/target/attached`. A single command opts into this prefix through the existing `fgvk` frontend and private launch helper. An ordinary `fgvk` invocation keeps the installed renderer. Do not register a public manifest, replace installed binaries, change the profile file or load both renderers. Keep the explicit diagnostic layer and its fault controls separate.

Select a profile from the normal environment or configuration watch once per eligible Vulkan instance. Honor process exclusions, profile overrides, executable and Wine matching, launcher defaults and provisioning. Use the current physical device only when its name matches any explicit GPU choice. Keep the startup backend and device fixed across reloads, applying the existing full-scale, standard-quality rule for built-in flow. Pass through unmatched instances, non-presentation devices, unsupported GPU choices and unsupported swapchain descriptions before changing their corresponding requests. Retain strict errors in diagnostic runs.

Verify the launcher with a native control and a generating client under validation. For a game, require evidence of delivered generated frames with the existing profile, keep saves isolated and distinguish any startup or validation failure from success. This milestone excludes detached rendering, DMA-BUF, Flatpak and changes to the provider.

### Application presentation metadata on the launcher path

Accept a single NVIDIA latency creation node alongside the compatible mode list in either order. Pass the original chain through to the lower swapchain. Accept the EXT timing flag and copy the scalar timing request while the caller owns its array. Attach it only to the real presentation, and finish submitting it before returning to a timing query. Keep generated outputs outside the caller's timing records. Count a full timing queue as an enqueued wait for retirement.

For one managed swapchain, accept a single application maintenance fence alongside IDs, timing and mode changes. Signal it exactly once. On mixed output forward it with the final real present, as `DeferredPresent::submitOutput` does, in place of the layer's own fence for that lower image. A skipped real or stale image release signals it on the private queue, and a failure signals it once if no operation has consumed it. A rejected present that drains its waits passes the fence to that drain. The graphics fallback submits it with the operation that consumes the application's waits. The application may reset or destroy a forwarded fence once it signals, so never wait on that handle or keep it after the present call. Reacquiring the lower image, or idling the private queues at destruction, proves that the presentation retired. Other lower images keep the layer's own fences, which are drained before destruction. Test fence completion and immediate destruction, rejected stale images, both creation node orders, malformed nodes and scalar ownership.

Allow the launcher to consume waits from any application queue belonging to the selected graphics family. Keep queue-family ownership unchanged. If no private graphics queue or maintenance support is available, create the original device without requesting extra features or queues. Keep probe errors strict.

### Running the staged build

This section is about running a development build from the checkout. Packages install the same renderer as the ordinary `fgvk`, see [Building from source](BUILDING-FROM-SOURCE.md).

From the checkout, run `engine/rust/stage-renderer.sh`. It needs only Cargo. Run `engine/rust/test-launcher.sh` for a headless Gamescope check using the installed frontend, vkcube, the replacement client and synchronization validation.

Use `engine/rust/run COMMAND [ARGS...]` or the absolute path of that script followed by `%command%` in Steam. The script uses the local user installation of `fgvk` when available and otherwise searches PATH. To switch back, replace the script with the ordinary installed `fgvk`. The helper rejects a missing stage and Flatpak launches. This is a development path for native 64-bit Linux and Proton clients. The renderer requires Vulkan 1.2, swapchain maintenance, supported attached images and a private queue. With compute output the optical flow runs on the presenting queue of the application, and copies and presents on a private compute queue, so no spare graphics queue is needed. Without one, a swapchain that cannot use compute output stays native. Detached rendering and DMA-BUF remain deferred.

Check stderr for `Rust profile=`, then `Rust delivered generated batches=` at 1, 60 and 300 groups per swapchain. A profile match alone cannot establish that generation ran. A native fallback reports the reason when a profile or GPU does not match. The application and the lower presentation stream have different frame counts.

### Launcher verification on the RTX 4060 Laptop GPU

- The checked-in launcher test kept vkcube native and delivered eight generated outputs across two 3× swapchains. Nine ID waits and one stale image completed. The mode control passed both validation orders with application fences on every present, including the stale one.
- An independent X11 client matched a temporary 3× profile by executable and retired 990 presentations. Unmatched and wrong-GPU controls stayed native. With the existing GPU-specific 2× profile selected by name, both the native client and Steam Linux Runtime 4 retired 663 presentations from 336 inputs and 327 generated outputs. The runtime container check used loader traces. The native checks used synchronization validation.
- A local control on the second application graphics queue combined latency creation, compatible modes, application fences, ID2 waits and EXT timing queries for the queue completion stage. An initial client request supplied an unqueried time domain and triggered validation. After querying the swapchain's time domains, three chains retired all 63 presentations with no validation errors or synchronization hazards. The client requested 36 real frames. This test covered metadata delivery and fence completion. It did not measure latency or check physical display timing.
- No game was launched. Actual Cyberpunk 2077 performance and Proton compatibility, AMD and Flatpak remain unverified. The installed renderer, configuration, optical flow implementation and 32-bit installation are unchanged.

### Matched provider, queue roles and Wayland observations

The first two Cyberpunk runs used different providers. The installed build used Sleet Fast and the staged Rust bridge used local24k. Compare against the provider revision actually installed, identified by its build fingerprint and the matching 64-bit library digest. Build only the existing provider archives and enable the existing implementation through the borrowed device wrapper. Keep all flow algorithms, inputs, weights and shaders unchanged.

On the launcher path, permit Sleet for built-in flow on Vulkan 1.3 with NVIDIA 32-lane compute subgroups supporting basic, shuffle, relative shuffle and arithmetic. For FP16 also verify the Vulkan memory model, device scope, shader float16, cooperative matrix compute support and a non-saturating subgroup FP16 16×16×16 shape. Enable the required extension and features in private copies of the application device request. Preserve the ordinary path on Vulkan 1.2, absent capabilities, incompatible images and DLL profiles. Let the existing provider own the extent, encoding, capacity and Fast selection rules.

Prefer the presenting graphics queue for synthesis and a separate private compute family for presentation and buffered transfers of matching RGBA8 UNORM and RGBA16F on the launcher path. Check actual surface support and share virtual images across both families. When only graphics advertises presentation and no exception applies, copy on compute and present on graphics after the copy semaphore. Never issue graphics blits on compute-only queues. Use the existing route when a format conversion or surface requires graphics. Both choices must share the device's private queue lock. Log the queue roles chosen at swapchain creation.

Use launcher pacing settings to collect bounded, asynchronous, per-output diagnostics with context, source ordinal, generated index, monotonic submission time and status. For native Wayland, request presentation feedback before each lower present, dispatch only a private queue and pair compositor timestamps and discards to the output. Keep the connection borrowed, never wait for feedback on the hot path, cap outstanding feedback and count missed observations. Drain pending events before surface teardown. Report actual display timing separately from host submission when unavailable. Validate control and matched paths, queue sharing, timing, fallback and swapchain replacement. No detached output or DMA-BUF.

Match the documented NVIDIA exception in [WSI isolation](WSI-ISOLATION.md#mixed-graphics-and-compute-output). A successful negative answer may select compute presentation only on 64-bit proprietary NVIDIA, graphics 0 and compute 2, for native Wayland or enabled Gamescope WSI. Preserve both documented opt-outs, report the exception at runtime and keep the public query unchanged. A failed query never qualifies. The exception intentionally violates VUID-vkQueuePresentKHR-pSwapchains-01292 and may fail or cause device loss. Validate the conforming routes separately.

For uncapped, cadence-qualified launcher batches, observe the final generated timeline signal on the presentation worker before acquiring any lower image, as in `present/generated_frames.cpp` (`beginDeferredPresentBatch`). Each GPU copy still waits on its own signal. Use the actual output count after recovery. At 2× the first and final signal coincide. Warm-up and native turns carry no generated spacing. Never wait for the GPU on the producer to compute these targets.

### Matched launcher checks on the RTX 4060 Laptop GPU

The installed C++ library matched the local build at `361d1c11`. The staged adapter used that revision's unmodified `fgvk-backend` and `fgvk-common` archives. The 2560×1440 RGBA8 test selected Sleet FP16 Fast at 2×. Keep the launch command unchanged for the next game comparison. With `FGVK_PACING_PROFILE=1`, inspect `~/fgvk-logs/fgvk-rust-pacing-<pid>-<ns>.log`. Add `FGVK_PACING_PROFILE_WAYLAND=1` for compositor observations. Pair records by context and ordinal. A generated index of zero denotes a real output. Use only consecutive, complete real/generated/real triplets from one clock domain to measure 2× midpoint error.

- The 64-bit native and Steam Linux Runtime 4 controls used a headless 120 Hz Gamescope compositor with Gamescope WSI and the NVIDIA exception disabled. Family 0 ran synthesis and presentation, family 2 ran copies. Each completed run retired 663 outputs from 336 inputs across three swapchains, with 662 compositor timestamps, one pending at shutdown and no discards or writer drops. The native run also passed synchronization validation with `FGVK_COMPUTE_PRESENT=0` and graphics copies. One native repeat timed out after the first input with Gamescope reporting `waylandres but no win`. Three consecutive repeats passed with a one-second compositor startup delay. The cause of the timeout remains unconfirmed.
- Excluding the first twelve inputs of each swapchain, the absolute host submission midpoint error across 300 triplets fell from a median of 0.365 ms before the readiness change to 0.030–0.037 ms in the last three native runs. The 95th percentile increased from 1.009 ms to 1.169–1.349 ms. Compositor midpoint error remained zero for the 299 complete triplets in each run. These observations describe the fixed-refresh headless test. Physical scanout and the new Cyberpunk frame rate remain unmeasured.
- The 3× launcher control checked traces across replacement including suboptimal presents. Vulkan 1.2 and mode controls passed with both layer orders. Fake dispatch tests checked the unadvertised compute presentation choice, queue handles and shared lock. Hardware tests did not invoke that unsupported path. BGRA and packed HDR conversion still require graphics copies. AMD and Flatpak remain untested.

### Device loss during the first matched Cyberpunk launch

The 64-bit Rust launcher used compute WSI on family 2 despite a successful negative surface query. After 3,093 generated batches on the third swapchain, the driver logged Xid 13 for the game process. The game reported device removal and the layer reported device loss during cleanup. This sequence does not identify the faulting GPU command. Keep the same documented compute presentation exception and opt-outs as the working C++ control.

For direct mixed output, submit both the source copy and the attached provider on the application's presenting graphics queue inside its call, as in the installed renderer. Restrict that borrow to a validated caller of the provider family. Never store a caller queue on the worker. The source copy consumes application waits, the prior provider release and the compute release covering the previous use of the selected destination set. Pass the generated count and the accepted source timeline point to the worker, which retains private ownership of acquisition, output copies, readiness waits, pacing and lower presentation. A history-only submission must not schedule twice. Drain any partially submitted failed provider operation before losing caller queue access. Preserve private scheduling for the other routes and test controls.

Record the failed worker operation before cleanup. A readiness timeout still leaves the GPU wait intact. Treat explicit device loss as terminal across all surface views of that logical device. Avoid additional batch releases and swapchain creation on a known lost device, allow teardown, and start a newly created device with independent state. A suboptimal or outdated swapchain must remain replaceable.

The RTX 4060 Laptop GPU control alternated two application graphics queues every input on a single 2560×1440 mailbox swapchain under synchronization validation. With FP16 Sleet Fast it retired 6,797 outputs from 3,400 inputs, including 3,397 generated frames. A three-swapchain FIFO control with presentation IDs and waits retired all 663 outputs both natively and under Steam Linux Runtime 4. These tests covered caller submission, compute copies and graphics presentation. The launcher replacement test and private provider recovery probes passed, including injected first and partial submission failures in both layer orders. No GPU fault was deliberately induced. The next native Wayland game run should show both `route=compute-wsi` and `generation_queue=caller`. The game crash remains unconfirmed on the revised build.

### Matching the attached output worker

Both the migration baseline `a265858b` and the installed `361d1c11` set `acquireAtDeadline` in `present/retirement.cpp`. Follow the [worker contract](RENDERER-ARCHITECTURE.md) and `DeferredPresent::prepareOutput` for ordinary attached output. The earlier instruction in `64cc6b5c` to queue a copy before readiness was wrong. The Rust worker at c20192d3 acquired and submitted the next copy immediately after the previous present, then waited before the next present. That allowed a real copy to complete several milliseconds before its slot.

For a live batch, perform the applicable readiness check before acquiring any lower image. Use the resulting schedule to wait before starting each acquisition and copy. Follow the copy submission directly with that output's presentation, preserving the GPU semaphore dependency, lower index and retirement fence. Keep the previous actual present start separate from the slot. For ordinary slots preserve absolute deadlines until the previous start was more than half an interval late, then allow a full interval from that start. For compressed batches preserve the real slot and quarter-interval guard. Keep the scripted fixed-clock controls separate.

Record the start of copy preparation and the return from submitting it on the monotonic clock when pacing capture is enabled. Record the output's scheduled slot and the return of its lower acquire as well. The fields are `scheduled_ns`, `copy_begin_ns` (the wake), `copy_acquire_return_ns` and `copy_submit_return_ns`. An output without a slot records zero for the first. For GPU split capture on mixed output, add a bounded pair of timestamp queries per in-flight copy slot. Reuse the existing fence observation, with no extra wait or submission. Keep GPU ticks distinct from monotonic time. Include calibration samples and their maximum deviation only when the device already exposes the command and both domains are supported. Join copy records by context and ordinal, including the final slots at retirement. Preserve compute WSI selection, application settings, and provider code.

### Attached worker audit against the installed C++ renderer

The Cyberpunk 2077 comparison used 2560×1440, native Wayland, 2× Sleet Fast FP16 and complete consecutive real/generated/real triplets. Median absolute display midpoint error was 55.5 µs in the installed run (5,346 triplets) and 82 µs across the two Rust runs in one session before this correction (10,807 triplets). The C++ calls began a median 4.8 µs after generated copy submission returned and 5.7 µs after real copy submission returned. GPU copies typically finished after the present call began. The older Rust log lacks copy timestamps. The code shows why a copy could run early, but attributing the display difference to that change requires another matched game capture.

This audit compares the installed renderer with the attached Rust launcher. The mixed route combines graphics generation and compute output. The private probes and graphics fallback still use serial delivery. The retired batch hold and performance preset stay out of scope.

| Area | Reference behavior | Rust launcher today |
| --- | --- | --- |
| Concurrent batches | The worker can retain multiple batches. At batch start it can skip a stale, replaceable batch if a newer one is ready in IMMEDIATE, MAILBOX or FIFO_LATEST_READY. A started batch completes. | Mixed output allocates three destination sets and allows up to three released batches, including the active batch. The worker checks the immediately following batch once at readiness. Explicit timing, identified presents and mode changes retain the real. The ID wait registry remains open. |
| Readiness and backpressure | `present/delivery.cpp` and `DeferredPresent::waitForBatchReadiness` use the remaining deadline budget and one bounded extension for eligible released batches, at most 50 ms total. The worker applies the release limit and skip rules and polls for lower images. | Mixed output uses the remaining deadline, bounded extension and release limit, skips unacquired generated images on a miss, and polls for lower images. Its lower acquire has a semaphore and no fence, as in the reference. The graphics fallback still uses the serial readiness check and a blocking acquire. |
| Lower image count | The lower request can grow for two-image chains and ordered FIFO. | The lower create retains the application count. |
| Cap and caller return | The [release gate](WSI-ISOLATION.md#release-point-source-cap) accounts for the application’s release point and FIFO backlog. | The producer waits on its cap deadline. Identified or timed requests join the worker. Nothing drains a FIFO backlog, see [FIFO](#fifo-shows-every-output). Full release-point handling remains open. |
| Copy commands | `image_copy.cpp` caches real commands by application and lower image pair. `resources.cpp` prepares generated commands per pass and lower image. | Mixed output caches transfers by image pair within each rotating copy slot. This keeps the slot’s profiling queries disjoint. Record on first use and invalidate at a provider change. The graphics fallback still rerecords each transfer. |
| Generated output ordering | `deferred_copy.cpp` waits for staging, acquisition and any preceding copy. A continuation semaphore also covers skipped work. | The worker waits directly on the provider timeline and acquisition. Compute transfers share a queue and buffer barriers. |
| Other output formats and fallback | `generatedTransfer` can stage packed ten-bit output and eligible BGRA8 output through graphics conversion before compute transfer. The graphics-only real path uses a blit when compute output is disabled. | Mixed transfers currently cover matching RGBA8 UNORM and RGBA16F only. Other formats use graphics output with an image copy for the real frame. |

The ordinary deadline replay in `dispatch/tests/slots.cpp` calls both C++ helpers for 512 sequences, covering odd and even intervals, exact half-interval lateness, one nanosecond beyond it and repeated misses. The Rust test compares all 2,048 subsequent slots. The launcher test checks acquisition and submission relative to the preceding present for both the second generated output and the real at 3×. The replay verifies deadline arithmetic and the launcher verifies call ordering. Neither measures physical scanout.

For latency from the start of the game's frame, join `event=simulation` to `event=source` by `reflex_id`, then `event=source` to the outputs by context and source. Games without Reflex markers have neither record.

For GPU split captures join `event=copy-gpu` to `event=output` by context and ordinal. With a nearby same-context calibration, estimate the monotonic copy end in nanoseconds as `monotonic_ns + (end_ticks - gpu_ticks) * period_ns`. Subtract integer ticks before converting to floating point. Report the calibration deviation and allow for clock drift. Without calibration, only compare GPU durations. GPU retirement, compositor feedback and display timing are distinct observations.

On the RTX 4060 Laptop GPU the corrected worker retired 663 outputs at 2× FP16 across three chains, 990 at 3× FP32 across three chains, and 6,797 at 2× FP16 alternating caller queues. Every output had a matching GPU timestamp pair. Native synchronization validation reported no errors. Steam Linux Runtime 4 also retired 663 outputs at 2×. These headless tests used compute copies and graphics presentation. The mailbox compositor discarded 1,501 of the 6,797 outputs and three feedback requests were still pending at teardown. The tests verify submission and resource retirement only. The native game’s compute presentation path still needs a matched run.

### Restore caller source submission and virtual acquisition

Follow `Swapchain::submitSourceCopy` in `present/real_frames.cpp`, `InternalImages` in `swapchain/internal_images.cpp` and `submitPrivate` in `swapchain/deferred_present_queue.hpp`. Keep the [mixed output route](WSI-ISOLATION.md#mixed-graphics-and-compute-output), optical flow and slot arithmetic unchanged.

- Record source commands in the caller’s graphics family on mixed output. Submit the application waits with the source copy on that call’s validated graphics queue, followed by the provider on the same queue. Keep caller handles and borrowed waits on the calling thread. Preserve the previous provider release dependency even on alternating callers. Protect each destination set until its preceding private output reads have completed. Use GPU timeline dependencies, without introducing a per-frame CPU wait.
- A successful source submission consumes the application waits exactly once. Order later real copies and cancellation releases after the source signal, including history and provider rejection. Bypass and pre-submit fallback must still consume the original waits. Keep the presentation fence and empty-wait bridge valid. Retire caller source fences before freeing the exchange.
- Enable the existing host acquire implementation when the device supports temporary SYNC_FD import, unless `FGVK_HOST_ACQUIRE=0`. Share the private graphics completion value across all views of that queue. Publish only accepted signals from work on private graphics. Track compute releases independently, as detailed below. Never append the tail to the queued acquire. Keep fence requests, failed imports and incomplete counters on the queued path. Destroy each tail once after draining its queue.
- Check alternate callers, history, 2× and 3× delivery, teardown and replacement. Count actual caller submissions and successful host signals. Verify queued acquire with the switch disabled, and compare both paths under synchronization validation.

The first game capture after moving the copies to their deadlines (`94bc5d22`) held 84.18 FPS but median absolute display midpoint error rose to 480.5 µs across 5,409 triplets. Median generated and real copy timestamp spans were 117 and 937 µs respectively. Those spans include GPU scheduling and synchronization. The previous Rust capture did not measure them. Early real copies could have hidden that asymmetry. The source queue was unchanged between those two Rust runs. The installed C++ control used the host fast path on all 5,346 benchmark acquisitions. Recheck the effect of restoring both behaviors in a matched capture.

At swapchain retirement `caller source copies=` counts successful submissions on the borrowed graphics queue. `virtual acquire host=` and `queued=` count the two successful signal paths. A queued acquisition is expected for a requested fence or an unfinished release or queue tail. The real and generated output copies remain on the selected output queue.

On the RTX 4060 Laptop GPU the 2× FP16 control retired 663 outputs from 336 caller copies, both natively and under Steam Linux Runtime 4. All 336 acquisitions used host signals. Forcing `FGVK_HOST_ACQUIRE=0` queued all 336 acquisitions in the native control. The 3× FP32 control retired 990 outputs. Alternating the presenting graphics queue on each of 3,400 inputs produced 3,400 successful caller copies, 3,363 host signals, 37 queued signals and 6,797 retired outputs. These headless runs used compute copies and graphics presentation. Native synchronization validation and the private provider recovery controls passed. No game result for these changes is implied.

### Match the compute output transfer

Use the installed `361d1c11` implementation of `allocateScratch` in `swapchain/image_allocation.cpp` and both `copyCommandFor` and `recordGeneratedTransfer` in `swapchain/image_copy.cpp` as the reference. The source copy into the provider is a separate operation. Keep it on the graphics caller. Keep queue selection, timing policy and provider code unchanged.

- For each swapchain using compute copies, allocate one exclusive device-local buffer with both transfer usages. Use a dedicated allocation at offset zero. The logical size is the full output extent times the [output texel size](MEMORY-MANAGEMENT.md), checked before allocation. Reject unsupported formats and failed setup, releasing partial resources. Retire the buffer after its last submission.
- Use that same buffer for every real and generated copy on the private compute queue, including graphics presentation after a compute copy. Keep the existing image transitions. At the transfer stage order the previous buffer read before the next write, copy image to buffer, order the write before the read, then copy buffer to image. Keep the rows tightly packed. Add no queue submit or CPU wait.
- Match the profiling stages. Start the real copy timestamp at transfer, the generated one at top of pipe, and finish both at bottom of pipe. Compare copy completion against presentation independently of the start stamp.
- Verify reuse with distinct image contents and byte readback. Exercise swapchain replacement and multiple generated outputs with synchronization validation. Check the actual command path for both kinds of output, including buffer size. Keep noncompute graphics conversion and the caller source path separate.

### Keep graphics and compute completion separate

Trace `entry/device.cpp::initializePrivateQueues`, `image_copy.cpp::submitCopyLocked`, `deferred_copy.cpp::submitGeneratedWork` and `internal_images.cpp` through their actual submit branches. The tail used by host acquisition belongs to private graphics. Real compute copies signal their own release timeline and generated compute copies signal their output semaphore and fence. Neither advances the graphics tail. Check the acquired image's own release stamp and the private graphics tail, independent of which queue presents. The queued acquire runs on private graphics and waits on that stamp. A bypass that consumes binary waits on graphics must carry a completion dependency into its compute copy. Keep the compute release of each render slot as the guard for its next use.

### Record the attached source blit

Follow `present/real_frames.cpp::submitSourceCopy` and `fgvk-common/src/vulkan/command_buffer.cpp::blitImage`. Blit the full source extent with nearest filtering on graphics even when both images are RGBA8. Transition at the transfer stage, where C++ names the top of the pipe. That stage is empty in a first scope, so it would not order the transition after the submission's waits. Finish from transfer to bottom of pipe, restoring the source to GENERAL with memory read access. The Rust exchange seeds both history images on the first input. Keep the source in transfer layout across those two reads. Subsequent inputs update one history image. Verify the recorded commands for both cases.

### Evidence for the transfer and acquisition changes

The last Cyberpunk run before these changes (`a1a5525b`) averaged 83.05 real FPS. Median absolute display midpoint error was 542.75 µs and the 95th percentile was 1,437.125 µs. The main swapchain logged 7,902 host and 7,808 queued acquisitions over its lifetime. Neither these totals nor the generated and real timestamp spans isolate the cause of the display error. The real copy start stage has since changed. Compare display feedback and calibrated copy ends across revisions.

The command recorder tests check the source blit, both directions of the compute buffer transfer, image layouts and buffer reuse between two generated outputs and a real one. On the RTX 4060 Laptop GPU the readback probe checked 24,576 pixels in each validation order. The 2560×1440 headless tests used a 14,745,600-byte transfer buffer per swapchain, compute copies and graphics presentation.

- The 2× FP16 test retired 663 outputs, the 3× FP32 test retired 990, and the 2× alternating-queue run retired 6,797. All three had a GPU timestamp pair per output. Alternating callers used 3,400 host signals and zero queued signals. Disabling host acquisition queued all 336 acquisitions in the 2× FIFO test.
- A separate 2× run waited for an application presentation fence on each of 336 inputs. Turning generation off and back on in the 3× test exercised 183 bypassed inputs across three swapchains. Native synchronization validation reported no errors. Steam Linux Runtime 4 also retired 663 outputs in a separate 2× run.
- These checks cover submission and retirement. The alternating-queue compositor discarded 1,501 outputs and three feedback requests remained pending. The native NVIDIA compute presentation exception and Cyberpunk display pacing still need a matched game capture.

### Overlap on the attached mixed route

The repeat C++ Cyberpunk run at 10:23:40 used build `361d1c11`. All 10,864 benchmark outputs reached Wayland feedback, with 84.55 real FPS, median absolute midpoint error 49.25 µs and P95 267.725 µs. The corresponding Rust run at 10:19:40 on `ec3a8a17` showed 10,636 outputs, 82.77 real FPS, 79.5 µs median and 341.575 µs P95. The median absolute error at the start of the lower call was already 44.81 µs versus 61.51 µs. The P95 real copy timestamp span was 546 µs versus 683 µs. These statistics measure different stages and their percentiles cannot be added. Neither run isolates one cause.

Use the installed worker's `present/admission.cpp::prepareRenderFence`, `deferred_batches.cpp::retainedBatchesLocked`, `present/delivery.cpp::paceOutputs`, `deferred_present.hpp::waitForBatchReadiness` and the [destination ring](MEMORY-MANAGEMENT.md) as the contract for released mixed output. C++ recorded 5,431 of 5,432 source arrivals before the previous real present returned, by a median 7.15 ms. Rust recorded none. Check the producer timestamp at actual staging, never on worker dequeue.

- Keep two provider history images and one ordered provider timeline. Rotate three independent render slots, each with a source command and a full set of destinations. The caller submits the next source and generation while the worker finishes older batches. Order history reuse after provider release. Guard each destination set against its own last reader, without waiting on the immediately preceding real just because it used another set.
- Retain at most three complete batches including the one being delivered. Collect completed replies without waiting. At capacity wait only for the oldest. Submit already-owned job and metadata values, the exact output images and timeline points, and the source timing plan. Keep one lower image and presentation owner. Do not retain caller waits or queue borrows. Join before resource retirement. Replacement requires completion evidence for all outstanding readers.
- Preserve application waits, fences and explicit timing. Presents with explicit timing stay synchronous. Identified presents return at once and use the [ID wait registry](#waits-on-present-ids). Never reuse a live context after device loss. Release every pending source once on failure. Keep uncapped output pacing on the worker, relative to actual readiness. Use the remaining three-period release budget and one extension of at most one period, with 50 ms total. Skip unacquired generated outputs on a readiness miss. Protect the real image even on that path.
- Exercise saturation, rollover, different multipliers, partial failure, profile changes, and both layer orders. Verify actual source overlap, per-set image reuse and retirement separately from compositor display pacing.

For mixed output, follow `image_copy.cpp::copyCommandFor`, `resources.cpp` and `internal_images.cpp::tryAcquireLowerLocked`. Reuse recorded transfers for identical source and lower image pairs. Keep query indices private to each in-flight copy slot and retire the slot before resubmitting a cached command. Invalidate commands when a replacement context changes the generated images, including handle reuse. Poll the lower swapchain with zero timeout under the private queue lock, sleeping 250 µs outside that lock when no image is available. Acquire with a semaphore and no fence. If no copy consumes an acquired image, retirement submits one wait on that semaphore and observes its fence before releasing the image. The graphics fallback keeps its acquisition fence.

The Rust caller owns the live provider, its two input images and all three output sets. It gives the worker an immutable description of each submitted batch. The worker returns a compute release point after submitting the real copy. This conservatively covers every earlier generated read on the same queue. A later source waits on the point for the set it is reusing. The producer collects replies in order and requires every outstanding reply, compute release and provider retirement before replacing the exchange. The serial probes keep a single set.

The 2560×1440 headless burst tests used 360 inputs per run, alternating application graphics queues, with generation on the caller, copies on compute and presentation on graphics. With FIFO at 2×, 3×, 4× and 5× the worker retired 717, 1,074, 1,431 and 1,788 outputs respectively. All four reached three pending batches. Each had 351 of 359 subsequent source arrivals before the prior real present returned. In the 2× mailbox burst, three unstarted batches were replaced and 711 outputs retired. Each submitted output had one matching pair of GPU timestamps. These are host submission and retirement checks under deliberate backpressure. They do not measure game throughput or scanout latency.

At 2× with 3,400 evenly spaced inputs, the worker reused 6,786 of 6,797 compute transfers and used 3,400 host acquire signals. A 3× to 2× to 3× live profile change kept its provisioned capacity and retired 588 outputs from 244 inputs without rebuilding the provider. The separate presentation-fence, forced queued acquisition, enable toggle and swapchain replacement controls passed synchronization validation. Steam Linux Runtime 4 retired 663 outputs. The NVIDIA compute presentation exception still requires a new native game capture to evaluate FPS and displayed midpoint error on this revision.

### Complete the application's presentation fence

Until this change the Rust producer consumed each application presentation fence through an extra private graphics submission that waited for the source. This advanced the graphics tail on every fenced frame and held it open until the source finished, so an application that acquired soon after presenting took the queued path. vkd3d-proton attaches a fence to every present. Earlier Cyberpunk runs recorded between 5,987 and 7,902 host signals against 7,808 to 8,807 queued ones, and one recorded 3,177 against 12,648. The C++ capture had 11,261 against 15.

The next revision forwarded the fence with the final real present on the worker, as C++ does. The current rule replaces that.

- Submit the caller's fence inside its own `vkQueuePresentKHR` and name it in no later command. The application may wait on it, reset it or destroy it as soon as the call returns, and `vkQueueSubmit` and `vkResetFences` declare it externally synchronized.
- When the caller's queue made the source copy, follow that copy with an empty submission carrying the fence. It advances no private tail, so the next acquire can still use a host signal. Otherwise the fence goes with the private submission that consumes the waits.
- This is early enough. The presented image belongs to the layer, and the submission has consumed every wait semaphore. Destroying the swapchain still drains the layer's own work.
- Lower presents always use the layer's own fence.

The measurements below belong to the forwarding revision. With the current rule the same client used 449 host signals against 1 queued below the cap and 445 against 5 at a saturated GPU. FPS and input to GPU completion match C++ at both loads.

A headless 2560×1440 mailbox client presents 400 frames at 84 FPS with a ring of eight presentation fences, acquiring immediately after each present. At two GPU loads the previous Rust build used 1 and 2 host signals. This revision and the installed C++ renderer used 400 at both loads. An uncapped client can still take the queued path, because the image's own compute release may be unfinished.

Synchronization validation covered 2× and 3× mailbox, 2× FIFO, forced queued acquisition and destruction without fence waits. Faults injected locally after a real or generated acquire, and in place of a real or generated present, released the image and signaled all eight fences. Validation reported only a threading warning when the client waited on a fence that the worker was presenting. The C++ renderer produces the same warning with a ring of one or two fences. These checks do not measure game FPS or displayed midpoint error, and the slower generated copies seen in the game did not reproduce here.

Two Cyberpunk benchmark runs on that revision used 17,466 and 15,093 host signals against 87 and 73 queued ones. Generated copies above 600 µs fell from 15.6% and 17.1% to 1.4% and 1.3%, against 1.3% to 1.5% in two C++ runs. The median displayed midpoint error fell from 62.5 and 65 µs to 51.5 and 54 µs, against 50 µs in three C++ runs. Average FPS was 83.61 and 84.84, against 84.45 to 84.64. That spread between runs of one build is as large as any remaining FPS difference.

### Retire the copy slot before the deadline

In a compressed batch both renderers place the generated slot midway between the previous real's actual start and the next real's slot. The offset from the midpoint at submission is therefore close to the generated output's delay after its slot minus half of the real's delay. Work done between the wake and the generated copy moves the displayed frame.

The Rust worker waited on the reused copy slot's fence, read its timestamps and reset its fences after that wake. `Direct::recycle` now does this before the wait. In six headless runs of each build the median time from wake to acquire fell from about 45 to 36 µs for generated outputs and from 39 to 31 µs for real ones. The midpoint offset itself did not change measurably, because the generated wake varied from 7 to 43 µs between runs. In the game the offset at submission fell from between 47 and 49 µs to between 43 and 48 µs, but the median displayed midpoint error did not improve.

### Automatic source cap

Follow `UncappedAutoCap` and `Swapchain::prepareSourceCap`. The cap bounds output to what the monitor can show. It says nothing about GPU load.

- While generation is active, use the refresh rate divided by the multiplier. A profile cap at or below that value wins. Without a known refresh the profile's own cap applies unchanged. Keep the value fractional.
- Accept a refresh between 20 and 1000 Hz. On Wayland use the period from presentation feedback. Under variable refresh that period is zero, so read the output modes once over a private connection, on a detached thread, and use the fastest. Never bind `wl_output` on the application's connection. The compositor names every output object of the client in `wl_surface.enter`, and Wine increments a counter in the user data of each one, which corrupts the heap when the object is not its own. On X11 query RandR once for the monitor under most of the window, on a detached thread that never delays swapchain creation. When Xwayland's output has a `wl_output` of the same name, prefer its exact rate.
- Ask for feedback on every eighth real present until a rate is known, then on every 240th. This does not need a pacing capture.
- Moving between two automatic values keeps the source boundary. Any other change restarts it.
- Space outputs inside the cap interval only when the source arrives before its deadline. A slower source keeps its learned cadence. Previously any nonzero cap selected cap spacing.

`fgvk_policy::refresh` holds the rules and `layer/surface/refresh.rs` and `x11.rs` the sources. The refresh reported by an application's own present timing is not used. The X11 query has unit coverage only and has not run against a real X server.

### Output at a target rate

`target_output_fps` replaces the fixed plan with evenly spaced outputs. `policy/src/resample.rs` holds the policy, and only the shared output worker uses it. `Grid` runs on the application's thread and `Display` on the worker.

Even motion comes first, then the most real frames.

#### Frames on the beat

What a frame shows is as old as its start. `policy/src/beat.rs` therefore starts the application's frames on the beat of the output, and `Limits::exact` makes `Grid` generate every other output at its own time. Timing and motion are then both exact, and every real frame is shown.

- It needs a game with Reflex. The game calls `vkLatencySleepNV`, waits for the semaphore of that call and begins its frame. `Swapchains::woke` in `swapchain/reflex.rs` holds the return of that wait until the next beat. The game has not sampled input by then. The call is enough, whether or not the game turned the low latency mode on: Cyberpunk 2077 with Reflex off in its settings still started its frames on the beat.
- `SIMULATION_START` with the present ID gives the time that the grid uses for the source, instead of its arrival. A frame without a held start or marker falls back to its arrival and restarts the grid.
- The game's frame gets the first beat that it can reach, up to a sixteenth of a step late. No schedule on the beat starts more frames, because an earlier start never delays a later one. `policy/tests/beat.rs` compares this with every possible schedule for 32,768 orders of five frame costs.
- `Grid::beat` gives the beat back after each source, so a frame that slipped is replaced by a generated one at the exact time and the next frame is on the beat again.
- The driver's own limit is 8% above the target, so that the game wakes before its beat. Two beats are not forced: a game that reaches the target by itself gets no generated frames.
- `Display` keeps the delay that its longest interval needs. It looks at 16, 32, 64 and then 128 batches before it gives some back, and starts over after a hitch.

RTX 4060 Laptop GPU, headless Gamescope, Reflex client, 400 frames each. Motion is the change of the delay from simulation start to present between neighbouring real frames. Rounded is the policy of the next section. Latency is from simulation start to the present of a real frame.

| Target | Real frames per second | Rounded | Motion, median and p95 | Rounded | Latency | Rounded |
| --- | --- | --- | --- | --- | --- | --- |
| 150, light load | 91.5 | 75.1 | 0.02 and 0.36 ms | 0.03 and 0.17 ms | 24.6 ms | 20.6 ms |
| 150, heavier load | 57.1 | 62.7 | 0.02 and 0.34 ms | 2.74 and 4.46 ms | 39.3 ms | 34.0 ms |
| 150, heaviest load | 45.3 | 49.9 | 0.02 and 0.42 ms | 0.11 and 0.81 ms | 57.3 ms | 37.8 ms |

The heaviest load is just at three beats per frame. Many frames miss them and take four, which costs real frames and delay. No game has run this mode.

#### Whole multiples

Other applications get a cap of the target divided by a whole multiplier. Every source then ends on the grid, so every real frame is shown and motion error stays in the generated ones. A source that cannot hold the cap still shows every real frame, and some sources get one more output to keep the target.

- `policy/src/lowest.rs` picks the lowest multiplier. It rises when the faster 14 of 16 source intervals average more than 0.1 outputs above the multiplier, five windows in a row, so a hitch does not lower the cap.
- `Limits::whole` makes `Grid` end every batch on its real frame. `Display` still spaces the outputs evenly, so the jitter of the source does not reach the screen. That costs about 1 ms against the fixed scheduler.
- Below the cap, `Grid::whole` rounds each source to the nearest whole number of steps and carries the rest over. Filling every step and showing every real frame then costs at most half a step of motion error. No assignment that shows them all can guarantee less: a source that meets `q` evenly spread phases needs a spread of `(q - 1) / q` steps. `policy/tests/resample.rs` checks both on the code, the bound with 418,177 sequences of six intervals.
- Within 1% of the cap the step follows the source instead, because a cap holds slightly below its rate.
- The extra output delays real frames by up to one step. `Batch::early_ns` tells `Display` how far a batch runs ahead of its source.
- After a hitch, batches queue up, and an even display would show them all late for seconds. When the next batch has finished before this one begins, the worker shows only its real frame. The next four batches then measure what delay is left.
- A long source interval gets at most one output more than the multiplier. The GPU is usually busy then.
- It queues three batches like Fixed. The even grid below needs four and one more application image.
- `FGVK_TARGET_GRID=1` leaves the source uncapped and shows only the real frames that meet the grid. The rules and tables after the following one describe that mode.

RTX 4060 Laptop GPU, headless Gamescope, a source of 95 FPS without a cap, 400 to 500 frames each. The neighbour column is the 95th percentile of the change between neighbouring gaps at the present call. Latency is the median from arrival to the present of a real frame.

| Target | Mode | Source FPS | Outputs per second | Real frames per second | Neighbour | Latency |
| --- | --- | --- | --- | --- | --- | --- |
| 144 | whole | 71.9 | 143.8 | 72 | 0.14 ms | 19.3 ms |
| 144 | grid | 94.3 | 144.0 | 21 | 0.22 ms | 24.5 ms |
| 240 | whole | 79.8 | 239.4 | 80 | 0.17 ms | 21.1 ms |
| 240 | grid | 89.6 | 239.8 | 21 | 0.14 ms | 26.2 ms |

The same client under heavier GPU loads at a target of 150, 350 frames each. Before is the policy that divided a slow source by its multiplier.

| Source FPS | Outputs per second | Before | Real frames per second | Neighbour | Latency | Before |
| --- | --- | --- | --- | --- | --- | --- |
| 74.9 | 149.8 | | 75 | 0.21 ms | 18.5 ms | |
| 62.5 | 150.0 | 126 | 62 | 0.18 ms | 31.8 ms | 27.4 ms |
| 49.7, capped at 3× | 149.3 | | 50 | 0.14 ms | 35.7 ms | |

Cyberpunk 2077 ran the earlier policy at 150 for 386 s: 75 FPS held for 266 s, 71 on average in 94 s and 66 in 26 s. No game has run the carried remainder.

- Lay points one target interval apart over the arrival times of the game's frames. Each source interval shows the points inside it, each generated at its own position between the two frames. A point within an eighth of a step of the source shows the real frame. Otherwise that frame is not shown.
- Ignore the profile's `multiplier`. The spacing alone decides how many outputs a source gets, so it is never more than the target needs. The models can make at most 5 outputs per source. When the source is too slow even for that, end every interval on its real frame and divide it evenly, as Fixed does. Do the same when a steady source divides into whole steps, so 60 to 120 shows every real frame.
- After a pause, or a gap far beyond the usual interval, show the real frame at once and start again from it.
- Cap the source at the lower of the target and the refresh. A lower `base_fps_cap` wins.
- Show each output a constant delay after its time in the game. That delay must cover a whole source interval and the GPU work, so motion lags a fixed multiplier by about one output interval. Every 16 batches, take back what the slowest of them had to spare. Drop a batch only when it is late by more than it would show and its successor is finished.
- A batch without a real frame releases its generated images with its last generated copy. Otherwise the next batch in that set could overwrite an image that is still being read.
- A batch without a real frame gives its application image back when the worker starts it. The application's timing, and an ID that comes with timing, go to the last output. An ID alone goes to the first. A batch without outputs completes its ID in the layer.
- Waits on present IDs do not change the pacing. Until 23 December 2026 a game that waited for one of its last 64 IDs got the fixed scheduler and an earlier raise of the multiplier. That dates from when the ID sat on the held real output. VKD3D-Proton waits in FIFO for every frame, so with VSync on and a target of 150 a client that could make about 60 real FPS stayed at 3× and 50 in four of four runs. Without the rule it made 56 to 63 in runs of a few seconds, like a client that does not wait. Over 15 seconds and more it holds 60 when it makes the Reflex sleep call, so that the source follows the beat. Without that call it settles at 3× and 50 after about four seconds, like any other game that cannot hold the cap. A client that waits for the frame it just presented lost real frames: 39 instead of 50, two runs each. `policy/src/lowest.rs` starts at 2×. The cap hides whether the game could run faster, so after 5 seconds it tries one multiplier lower. Each failed try doubles that wait, up to 80 seconds. A game that waits for the very frame it presented slows down with every added output. A raise therefore has to bring at least half of the outputs it promises, or half of what is missing to the target, or it is undone after two windows that fall short.
- A target needs room for four generated images in each batch, the most that the models make. The uncapped grid also needs four batches instead of three, and one more application image. At 2560×1440 in SDR that is 16 images or about 236 MB, where Fixed 2× needs 3. Changing between Fixed and a target rebuilds the private resources. A target set in a running game has no extra application image until its next swapchain, so it keeps three batches at most.

The low-latency release needs the time at which each batch ends. The worker no longer waits for most batches here, because it still shows the one before. While it waits for an output time it therefore watches the next batches finish.

The shared worker holds one lower image at a time, so neither a target nor a higher multiplier needs spare driver images. Both now apply in a running game.

Unit tests simulate steady, uneven, changing and bursty sources, hitches and sources above the target. On the RTX 4060 Laptop GPU, headless Gamescope at 2560×1440 and 240 Hz with a maximum of 4×, single runs of 450 frames measured the following. Spacing is between presents, and latency is from input to the end of the game's GPU work.

| Source | Target | Outputs per second | Spacing, 1st to 99th percentile | Median latency |
| --- | --- | --- | --- | --- |
| 76 FPS, paced | 120 | 120.2 | 7.54 to 9.13 ms | not limited by the GPU |
| 76 FPS, paced | 144 | 144.2 | 6.18 to 7.66 ms | not limited by the GPU |
| 107 FPS, GPU saturated | 144 | 144.4 | 6.45 to 7.42 ms | 10.8 ms (Fixed 2×: 11.0 ms) |
| 46 FPS, GPU saturated | 120 | 120.1 | 7.47 to 9.20 ms | 23.8 ms (Fixed 4×: 24.1 ms) |
| 45 FPS, GPU saturated | 165 | 165.2 | 5.92 to 6.20 ms | 23.9 ms (Fixed 4×: 24.1 ms) |

A saturated source just below the target is the weakest case. At 108 FPS and a target of 120 the median latency was 10.8 ms, but the 95th percentile was 17.4 ms.

With only the target set, the automatic multiplier measured the following in runs of 200 to 300 frames. A game that waits for its frames is the fallback above.

| Source | Waits for | Target | Outputs per second | Multiplier |
| --- | --- | --- | --- | --- |
| 76 FPS | nothing | 120 | 120.4 | average 1.6× |
| 72 FPS | nothing | 165 | 166.4 | average 2.3× |
| 69 FPS | nothing | 240 | 241.5 | average 3.5× |
| 60 FPS | previous frame | 120 | 120.0 | 2× |
| 55 FPS | previous frame | 165 | 165.1 | 3× |
| 31 FPS | previous frame | 120 | 118.9 | 4×, then 3× as a try |
| 27 FPS | this frame | 120 | 64.3 | 2×, a raise to 4× undone |

The last case cannot reach its target. At fixed multipliers it gave 61 outputs at 2×, 67 at 3× and 81 at 5×, while the game itself fell from 30 to 16 FPS.

Lossless Scaling, FIFO and a live change of the target also ran. Eight runs with synchronization validation at targets from 90 to 240, with and without IDs, waits and Reflex, reported nothing. No game and no real display has run this mode, and the image quality of its timestamps was not measured.

### Prompt wake-ups of the output thread

The `fgvk-present` threads sleep until an output is due. When every core has work, a waking thread queues behind the running one for up to that one's scheduler slice. So each of these threads asks for a slice of 0.1 ms with `sched_setattr`, which lets it run first (`direct/output/wake.rs`).

- Only the slice changes. The policy and nice value stay, a real-time thread is left alone, and the application's own threads are not touched. No privilege is needed.
- Linux before 6.12 ignores the request. A refusal is logged once and presentation continues.
- `FGVK_WAKE_SLICE=0` skips the request, for comparisons.

Measured with the independent client at target 150 on 16 hardware threads, slice off against on, alternating. With 20 other busy threads (seven runs each) the thread woke 1.13 to 1.29 ms late at p95 without the slice and 0.08 to 0.19 ms with it, and the p95 error of a gap between present calls fell from 1.23-1.46 to 0.41-0.76 ms. Without other load (six runs each) there was no clear difference. The client's frame rate did not change in either case.

### Low-latency source cap

Follow `release_gate.hpp` and `low_latency.hpp`. Sleeping in the present call stalls every later submission of a D3D12 queue thread. Hold the application's own wait before its next frame instead.

- A present registers a token: the first signal-only `vkQueueSubmit2` that follows it on the same thread and queue, its present ID, or the timeline value that the thread last signalled on that queue. A successful `vkWaitSemaphores` or `vkWaitForPresent` for the token returns at the release point. A point past the caller's timeout keeps the token and returns `VK_TIMEOUT`.
- Two consumed tokens activate the gate. More than six outstanding ones deactivate it, and presents hold the cap again. An application that waits on no token has its next acquire held instead. No hold exceeds 250 ms.
- With a cap and generation, the release point follows the deadline by a delay that settles where presents arrive one margin early. It is also no earlier than the predicted end of the GPU's queued batch.
- The predictor needs the end time of each batch. The attached provider does not report it, so the output worker records when its readiness wait returns, and only if that wait had to block.
- Leave the delay and the prediction off while the application's Reflex mode is on.

The tests replay more than 20,000 controller and predictor steps through C++ and Rust. A headless client compared both layers at 2560×1440 and 2× without Reflex. Input to GPU completion had a median of 4.6 ms in both at the automatic cap, 11.0 ms in Rust and 11.1 ms in C++ at about 103 FPS on a saturated GPU, and 19.6 and 19.9 ms at about 70 FPS. Without the prediction the 103 FPS case took 27.8 ms. The FIFO hold for a worker that waits for a free lower image is not ported.

### Reflex

- When a cap applies, raise the application's minimum interval in `vkSetLatencySleepModeNV` to the cap interval, so that the driver holds the game before it samples input. Send it again only when the interval changes. A null request clears it.
- If the application enabled `VK_NV_low_latency2`, mark the private presentation queue as an out-of-band present queue. `FGVK_REFLEX_OUT_OF_BAND=off` disables this.
- Pass all markers and the sleep call through unchanged.

C++ also wraps every lower present in an out-of-band marker pair with the application's frame ID. Rust does not. The headless client measured each part with real Reflex calls at 2560×1440, 2× and a saturated GPU, in two alternating runs each:

| Configuration | FPS | Median input to GPU completion | Median Reflex sleep |
| --- | --- | --- | --- |
| Neither part | 103.6, 103.7 | 27.6, 27.4 ms | 0.1, 0.3 ms |
| Marker pairs only | 103.7, 103.7 | 27.5, 24.0 ms | 0.3, 4.0 ms |
| Marked queue only | 104.0, 104.0 | 12.6, 12.7 ms | 7.3, 7.3 ms |
| Both | 104.0, 103.9 | 12.7, 12.7 ms | 7.3, 7.3 ms |
| C++ renderer | 103.5, 103.5 | 12.7, 12.6 ms | 7.4, 7.3 ms |

Marker pairs also made no difference at 4×, or when the client sent its own out-of-band pair. At a 60 FPS cap they were 0.3 ms apart in one run each, within the spread between runs. The Frame Attribution section of the specification describes such pairs for frame generation, so reconsider them if a driver or game behaves differently. No game has been measured with this change.

AMD Anti-Lag and `FGVK_REFLEX_CAP` are not ported.

### Application commands on a presented swapchain

`vkQueuePresentKHR` and `vkAcquireNextImageKHR` declare the swapchain externally synchronized. The threading rules forbid any other command on it at the same time, even one like `vkLatencySleepNV` that declares nothing. The application cannot know that a worker is inside such a call, so the layer has to keep them apart.

- Each lower swapchain has one host lock (`host::Host`, owned by its `Pool`). The worker holds it for one lower acquire or present. Take it last, inside the private queue lock.
- Take the same lock for each application command that names a managed swapchain: the four low-latency commands, HDR metadata, swapchain status and counters, local dimming, and the GOOGLE and EXT presentation timing commands. `layer/swapchain/guarded.rs` lists them. Forward everything else about them unchanged. The renderer's own sleep mode updates use it too.
- Poll the lower acquire without a timeout on every output route, so that the lock is never held while waiting for an image.
- `vkWaitForPresentKHR` and `vkWaitForPresent2KHR` stay outside the lock because they block. The ID registry holds a wait until the worker has presented that ID. A later present by the worker can still overlap the wait.

Before this change one of three headless Reflex runs with validation reported a simultaneous sleep and present. Afterwards none of 23 did: eleven alone, over both output routes, mailbox and FIFO, and twelve in groups of four. Reflex latency did not change. Median input to GPU completion was 12.6 and 12.7 ms at 104 FPS on a saturated GPU against 12.6 and 12.7 ms in C++, and 4.5 ms in both renderers below the cap.

The application's presentation fence is outside these rules because no worker command names it. The threading warning it used to cause no longer appears in the replacement, mode change, Reflex, present wait or fence-free destruction runs.

### Live readings

`FGVK_LIVE_READINGS=1` publishes the snapshot that the settings window's Live panel already reads, in the format of `present_records.cpp` and `live_readings.hpp`. It needs no pacing capture.

- Presenting threads put small records in a bounded queue and never wait for it. The `fgvk-live` thread writes one private file per process and replaces it once a second: `/dev/shm/fgvk-live-<uid>/`, or the login runtime folder. It removes the file when the instance goes away, and at start removes files that nobody has written for a minute.
- Report one window per second for the swapchain with the most sources, with the previous two windows. Mark the snapshot idle after two seconds without a source.
- Request presentation feedback for every output while the panel is on, and sample the compositor's clock with each request. Latency starts at the application's present call, or at its Reflex simulation marker when one names the frame. A multiplier change or switching generation off resets the averages.
- `generated_skip_readiness` counts outputs skipped because generation was late, and `generated_skip_mailbox` those of a batch that a newer one replaced. The present modes are the effective ones, so an application without per-present modes shows its swapchain's.
- Generated frame GPU time is missing, because the attached provider does not report it.

The unit test repeats the cases of `liveLatencyResetsAtModeBoundary`. The settings window's own parser read a snapshot from a headless Wayland run at 2× with every reading present except GPU time. Reflex latency and FPS were the same with the panel on and off. No game has been run with it.

### Wayland DMA-BUF output

Follow `swapchain/dma_output.cpp` and `output_route.hpp`. The layer attaches its own exported images to the application's `wl_surface` with explicit synchronization. The driver's swapchain sits on a private surface without a role, so its handle and extension commands stay valid.

- Try compute presentation first, then DMA-BUF, then graphics. `FGVK_COMPUTE_PRESENT=0` skips the first and `FGVK_DMABUF=0` the second. The startup profile's `output_route` supplies the defaults of both switches.
- Require 64-bit NVIDIA on native Wayland outside Gamescope, IMMEDIATE, `R8G8B8A8_UNORM` with sRGB nonlinear, one layer, exclusive sharing, identity transform and opaque alpha. The compositor must offer linux-dmabuf with the block-linear modifier, linux-drm-syncobj and tearing control.
- One transport owns a surface's synchronization object at a time. Claim the surface only while the driver has never used it. Hand it back only when no swapchain of the layer can still commit, and then permanently.
- Keep the private surface until every lower swapchain created for it is destroyed.
- Each output has a ready timeline and each image its own release timeline. An image is reused only after the compositor signals its release point. The copy signals a binary semaphore that is exported as a sync file into the ready timeline.
- Images leave the copy in GENERAL, released to `VK_QUEUE_FAMILY_FOREIGN_EXT`. No acquire back is needed, because the next copy discards the contents.
- Complete `vkWaitForPresentKHR` and `vkWaitForPresent2KHR` from presentation feedback, since the driver sees no present on the private surface.
- If the transport cannot be created, retry the same swapchain through Vulkan presentation.

A per-present mode other than IMMEDIATE or MAILBOX returns `VK_ERROR_OUT_OF_DATE_KHR`, and the next swapchain on that surface goes through the driver. C++ fails in that case.

Checks ran in a private headless KWin at 2560×1440 and 60 Hz on the RTX 4060 Laptop GPU:

- Synchronization validation reported nothing for 2× and 3×, present IDs with waits, Reflex, two replacements, destruction without fence waits and the change to FIFO.
- Six compositor screenshots per route matched a per-pixel test pattern exactly, on DMA-BUF, compute and graphics output.
- With GPU memory exhausted by another process, creation failed with `VK_ERROR_OUT_OF_DEVICE_MEMORY` and retried through Vulkan presentation. C++ did the same.
- At a saturated GPU both renderers ran at 24.2 FPS with a median 43.7 ms from input to GPU completion. At the 30 FPS cap the medians were 11.1 ms in Rust and 10.9 to 11.1 ms in C++.

Not ported: `FGVK_DMABUF_COMMIT_LEAD_US`, and BGRA output, which needs the graphics conversion. Not tested: a real display, direct scanout, a game, and compositors other than KWin.

### Audit against the Vulkan specification

The application-facing swapchain commands, private images, submissions, barriers, layout substitution, queue selection and device creation were read against Vulkan 1.4.365. These points were wrong and are fixed:

- Skip presentation structures that the layer does not know, such as `VkPresentRegionsKHR` and `VkFrameBoundaryEXT`. The `pNext` rules require this of every layer. They describe the application's own image, so none of them reaches the outputs. A repeated known structure is still refused, and the first skipped type is logged.
- A present that fails must leave its semaphores unaffected, except for out of date, surface lost, full-screen loss, a full timing queue and device loss. Once a submission has taken the waits, report any other failure as out of date. The application then recreates the swapchain, which a failed output needs anyway.
- A present after a failed one consumes its waits and fence for every recorded error except device loss.
- Commands other than swapchain creation never return initialization, extension, feature or format errors, which only creation defines. They become `VK_ERROR_UNKNOWN`.
- An application may present from a queue family other than its graphics one. The source copy needs graphics commands, so the first such present consumes its waits, returns out of date and leaves all later swapchains of that device native. C++ decides this at creation from the queues that the application requested, which gives up frame generation even if they never present.

Two gaps remain, both shared with C++. A present that combines a managed swapchain with others is refused as a whole before its waits are consumed. An image that the application binds to swapchain memory itself, through `VkImageSwapchainCreateInfoKHR` and `VkBindImageMemorySwapchainInfoKHR`, gets the driver's image rather than the layer's private one, so its contents would not be presented. No known game does either.

Swapchains with concurrent sharing stay native in Rust, while C++ can manage them.

The headless client presented its first swapchain from the compute family on all three output routes. Each run got one out-of-date result, signaled all present fences and continued natively, with no validation message.

### Game comparison with the C++ renderer

These results predate the automatic cap, the low-latency release and the Reflex changes above. They are the Cyberpunk 2077 built-in benchmark results of 22 December 2026 on the RTX 4060 Laptop GPU with driver 620.85 on native Wayland, at 2× with identical game settings. The Rust renderer was the launcher build with the matched provider. The first two of its eight runs used the revision that forwards presentation fences. The other six also retire copy slots before the deadline. The C++ renderer was the installed 1.6.0 build, in four runs. All runs had pacing capture on. Two further C++ runs of the same build and settings are not in the table. One averaged 82.08 FPS with a median midpoint error of 75.5 µs, and ran 7% to 8% slow for its last third while the system's power service reported the CPU above its budget. The other ran about two hours before the rest and averaged 83.21 FPS with 56.0 µs. With both included the C++ means are 83.92 FPS and 56.0 µs. No run of these two Rust revisions is excluded. Runs of earlier Rust revisions are not in the table, because they had the presentation fence and acquire differences described above.

| Metric | C++ mean (range), 4 runs | Rust mean (range), 8 runs |
| --- | --- | --- |
| Average FPS | 84.56 (84.45 to 84.64) | 84.73 (83.61 to 85.16) |
| 1% low FPS, from the P99 frame time | 62.8 (61.9 to 63.6) | 63.6 (61.9 to 64.5) |
| Displayed FPS | 169.2 (169.0 to 169.4) | 169.5 (167.4 to 170.4) |
| Median displayed midpoint error | 51.1 µs (49.8 to 54.5) | 53.6 µs (51.5 to 56.0) |
| P95 midpoint error | 293 µs (266 to 327) | 281 µs (246 to 303) |
| P99 midpoint error | 622 µs (589 to 708) | 592 µs (508 to 669) |
| Midpoint errors above 1 ms, per run | 17.5 (14 to 23) | 14.6 (9 to 21) |
| Arrival to display, real frames, mean | 19.62 ms (19.57 to 19.70) | 19.40 ms (19.34 to 19.63) |
| Arrival to display, generated frames, mean | 13.73 ms (13.67 to 13.79) | 13.53 ms (13.48 to 13.67) |
| Generated copies above 600 µs | 1.38% (1.28 to 1.53) | 1.30% (1.04 to 1.51) |
| Median real copy time on the GPU | 510 µs (505 to 516) | 502 µs (501 to 509) |

FPS, lows, tail pacing and slow copies are level within the spread between runs. Rust shows about 0.2 ms less latency from the present call to the display, and its real copies are about 7 µs shorter. Its median midpoint error is about 2.5 µs higher. The ranges overlap, but a small real difference is likely.

The first five Rust runs were also compared with C++ stage by stage. With each run's constant shift removed, the median midpoint error when the GPU copy ends was 26.2 µs in Rust and 28.1 µs in C++. On the display it was 52.5 and 50.6 µs. The difference therefore appears between the end of the copy and the presentation feedback, in the driver or the compositor, and not in the renderer's scheduling, submission or copy.

The runs were not strictly alternated. The C++ capture writes about six times as much log data, which may cost it some time. Latency here starts at the present call and excludes input and game simulation. This is one game, one resolution and one GPU. It does not cover other games, long sessions, repeated resolution or focus changes, AMD devices or Flatpak.
