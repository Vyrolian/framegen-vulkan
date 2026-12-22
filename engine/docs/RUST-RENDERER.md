# Rust renderer migration

## Scope and evidence

Replace the host renderer in independently testable steps. The behavioral baseline is main at a265858b. The C++ layer remains the shipping implementation until the Rust layer qualifies independently. Keep the existing Rust UI, launcher, CLI surface, config format, layer identity, diagnostics and package paths compatible. The experimental workspace under `engine/rust` has a separate lockfile so testing policy cannot change the UI build or the installed layer.

Optical flow stays outside the rewrite. Keep existing implementations, shaders, weights, precision, training, dispatch parameters and input/output conventions intact, including local Sleet work outside main. Treat the current backend as an opaque provider. Never use a main-only rebuild as a substitute for the installed overlay. A future adapter must compare the exact same backend and settings on both sides.

For each step, record observable inputs, outputs, failure behavior and invariants here before implementation. Write independent examples, then compare with the named C++ owners. Resolve differences against the contract before changing either side. Keep reference code in tests only. Run `scripts/dev.sh test-rust-renderer` for the first step with Cargo and a C++20 compiler. No game, driver or licensed DLL is required.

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

- Preserve the save independently of what can apply now. Project provisioning, image-count compatibility and backend identity from startup. While a current profile exists keep its GPU and Ultra values. A pending Ultra change also pins its saved scale and model choice. When creating another swapchain against an existing backend, keep that backend's GPU and Ultra baseline.
- Represent only validated multipliers 2 through 5. Reserve multiplier minus one outputs while provisioned. Active demand and effective cap are both zero when generation is off. Use the effective model and scale for resource equality. Ultra forces the lighter model and 0.7 scale. Only one pacing enum value exists in this baseline.
- Classify pending process and swapchain changes independently of live changes. Merge unrelated edits, including batch hold and pacing correction, without resetting unrelated state. An effective model or scale change, or capacity growth, can prepare privately when the backend, images, format and pool permit. Lower headroom is returned images beyond the application minimum. Existing capacity always fits. Keep incompatible fields at applied values. Enabling without resources is deferred.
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
