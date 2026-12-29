# Failures and lifetime

This chapter defines what happens when something goes wrong, and how a swapchain ends. The rules serve two goals. The game always gets an answer that Vulkan allows, and no object is freed while the GPU may still use it.

## Recovery

The generator can refuse a frame, for example when the driver is out of memory. The game goes on with real frames, and generation is tried again. The code is `fgvk_policy::Ordered` and `Recovery`.

| State | A source gets |
| --- | --- |
| Ready | What it asked for |
| Paused until a time | Nothing, the generator is not called |
| Probing | Three sources that only feed the history, then one midpoint at a time |

- A refused submission pauses generation. The pauses are 250 ms, 500 ms, 1 s, 2 s, 5 s, 15 s and 30 s. Each starts at the failure. A failure while probing continues with the next pause, and the last one repeats.
- The first source after the pause starts probing.
- When the output worker has delivered a batch with generated outputs, probing ends and the state is ready. A real frame or a history submission does not count.

**Warm-up** is a counter. It is set to three when generation starts and after a change of the generator. When probing begins, it is set to three only if it is zero. While it is above zero every plan is replaced by an empty one, which feeds the history. Each accepted history submission counts it down.

If a failed submission left work behind that cannot be tracked, the layer waits for the game's queue to become idle once and does not use this generator again until the swapchain ends.

## Failures

The worker records the first error of a swapchain. It is final: the swapchain never presents again.

- Every image that the game can acquire is still answered: a waiting acquire returns the error. A present that fails while preparing the source reports its error before dropping the pending job, so the acquire sees that specific error.
- A present after the failure returns it as well, but still takes the image and consumes the game's wait semaphores with an empty submission. The empty submission takes over the present fence only on success. A rejected submission leaves the fence with the caller.
- Waits for present IDs return the error.
- A timeout inside the layer becomes `ERROR_OUT_OF_DATE_KHR`, so that the game makes a new swapchain.
- After a lost device nothing is submitted any more. All later calls of the device's swapchain commands return `ERROR_DEVICE_LOST`.

**Which error codes the game sees.** Codes that only creation may return become `ERROR_UNKNOWN`. Once a present has consumed the game's semaphores, only codes that say so are allowed: success, suboptimal, out of date, surface lost, full screen exclusivity lost, a full timing queue and device lost. Anything else becomes `ERROR_OUT_OF_DATE_KHR`.

**Panics.** Every entry point catches a panic and returns an error. A poisoned lock counts as an error or is entered anyway where the data stays valid.

**Memory.** A submission or present that reports out of memory was not accepted. It is tried once more with the same handles, and only then counts as failed.

## Waiting for idle

`vkDeviceWaitIdle`, and `vkQueueWaitIdle` on one of the game's queues, first let the worker of every managed swapchain finish what it has. Then the private queues are locked, waited for, and the call goes to the driver. Without this an idle device could still have a present ahead of it. During this drain, polling for a lower image stops after two seconds from the start of the acquire. During ordinary play the shared worker can wait for an image on every output route, including graphics presentation when a window is hidden. The serial probes keep the two-second limit.

## Replacing a swapchain

When the game passes an old swapchain to `vkCreateSwapchainKHR`, the layer first joins the old one's worker and marks it as out of date. This happens even if the creation fails, since Vulkan retires the old swapchain in both cases. The lower creation gets the old lower swapchain only if both use the same surface: a driver surface and the DMA-BUF route's own surface do not mix.

## Bookings of screen images

Record a successful acquisition before querying its fence. A failed query leaves a tracked image and an unconsumed signal for recovery. A reservation starts with no cached readiness, even when the image index matches a previous booking. A successful submission, of a generation or of a real frame's copy, consumes the acquire semaphore. Handoff requires completion of the write to that image and transfers responsibility for it to the presenter. At [fixed 4× with a direct first image](output.md#waiting-for-the-gpu), the first timeline value proves that write completed. Reusing the set still requires the final generation value and the copy timeline covering every worker read.

An unclaimed spare or an abandoned acquisition needs a drain of the acquire semaphore. A skipped submitted output needs a drain of the image's output semaphore instead. A submitted drain must never be repeated. The worker can release the image only after observing both the drain fence and the separate acquisition fence. Reset the latter only for a new acquisition on a vacant reservation. At teardown, wait for the pair under the same bounded timeout. A previously handed image has already passed the readiness check and uses only its own outstanding presentation or drain proof.

The image binary and the booking timeline of a real copy are signalled by the same submission. Either can finish first. When a booking has accepted a placement, draining its output binary also waits on its last placement value. This covers a batch that failed before handoff even if the fallback source release also failed. The drain fence covers both signals before the booking is reused or freed.

## Ending a swapchain

`vkDestroySwapchainKHR` runs in this order:

1. Forget the swapchain in the Reflex, present ID and output tables, which wakes waiting threads.
2. Set the stop flag. It ends the worker's polling for a lower image.
3. Let the worker finish its packets, take back the swapchain's state and join the thread.
4. Wait until the private queues are idle.
5. Wait for each fence that was submitted: source copies, bridges and lower presents. Idle queues alone do not prove these. Then wait once for the last value that the generator still has to signal. A skipped output or a batch that only records history can still run on the game's queue. The generator remembers the result, and frees its objects only if everything has ended.
6. Give back the [bookings](#bookings-of-screen-images). If a lower image was acquired but not presented, consume its acquire signal and give it back with `vkReleaseSwapchainImagesEXT`.
7. Retire all copy slots. Check that each timeline of the image ring has reached the last submitted value.
8. Free the generator, the images and all other objects, then destroy the lower swapchain.

Fence and timeline waits during retirement each allow 2 s, including the final generation and DMA-BUF timeline checks. This limit does not cover the driver’s queue idle calls. If one of them fails, the objects are kept and the lower swapchain is not destroyed: a leak is better than a GPU that reads freed memory. After a lost device the checks are skipped, because nothing runs any more. This holds if the loss was known before, if waiting for the queues reports it, and if any later wait does. Everything is then freed, and nothing new is submitted.

Superseding a swapchain retires its wait tokens as soon as the worker has joined, even if the game keeps the old handle. Destruction also retires them. A reused semaphore handle must never sleep for an old swapchain.

## When the process ends

A program can return from `main`, or call `exit`, without destroying its swapchain. The C library then runs the exit handlers and destructors of all libraries, and the driver takes itself apart, while the other threads keep running. An output worker that is inside of the driver at that moment crashes.

The first worker of the process therefore registers an exit handler with `atexit`. Handlers run in reverse order, and the driver was loaded before, so this one runs before the driver's. The code is `direct/output/exit.rs`.

- Every job is counted from its submission until the worker has replied to it. The count also falls if the worker panics or never takes the job.
- The handler sets the *ending* flag and waits until no job is left. It looks every 250 µs, for at most 2 s: a process that does not end is worse than a crash at its end.
- With the flag set, a worker stops polling for a lower image, as with the stop flag of a swapchain. The compositor may never return one.
- With the flag set, a submission returns only after its job is done, within the same 2 s. Handlers of other libraries run later and can still present: Zink finishes the presents of its own thread there. A submission sets its count before it reads the flag, and the handler sets the flag before it reads the count, so one of the two always sees the other.
- A forked child does nothing. It has the count of its parent, but not the workers.

The handler only uses atomics and sleeps, because `exit` can run in a signal handler on any thread. It cannot help a program whose own thread still draws or presents while another one calls `exit`. That crashes in the driver without the layer too.
