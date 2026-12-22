/* SPDX-License-Identifier: GPL-3.0-or-later */
#include "swapchain/internal_images_impl.hpp"
#include "library_pin.hpp"
namespace fgvk::layer {

    void InternalSwapchainImages::Impl::noteAcquireProbe(const uint32_t applicationIndex,
            const uint64_t waitValue, const uint64_t tailValue) {
        probeAcquireWait.store(waitValue, std::memory_order_relaxed);
        probeAcquireIndex.store(applicationIndex, std::memory_order_relaxed);
        probeAcquireTail.store(tailValue, std::memory_order_relaxed);
        // The same values for this application index. The time is stored last.
        if (applicationIndex < stallProbeIndexSlots) {
            probeWaitOf[applicationIndex].store(waitValue, std::memory_order_relaxed);
            probeTailOf[applicationIndex].store(tailValue, std::memory_order_relaxed);
            probeAtOf[applicationIndex].store(steadyNanoseconds(present_diagnostics::Clock::now()),
                std::memory_order_release);
        }
    }

    // Stall probe. The registry, its mutex and the watchdog flag are leaked on purpose:
    // the detached watchdog may still run while the process exits.
    namespace {
        // A stall is 2 s without an application present. The watchdog polls every 500 ms
        // and dumps at 2 s, 4 s and 6 s of the same stall.
        constexpr int64_t stallNanoseconds = 2'000'000'000;
        constexpr int stallDumpsPerStall = 3;
        constexpr auto stallPollInterval = std::chrono::milliseconds{500};
        // The queue mutex is try-locked up to 40 times, 5 ms apart: at most 200 ms.
        constexpr int queueLockAttempts = 40;
        constexpr auto queueLockRetryInterval = std::chrono::milliseconds{5};

        std::mutex& stallRegistryMutex() {
            static std::mutex& mutex = *new std::mutex;
            return mutex;
        }
        std::vector<const InternalSwapchainImages*>& stallRegistry() {
            static auto& registry = *new std::vector<const InternalSwapchainImages*>;
            return registry;
        }
        bool& stallWatchdogStarted() {
            static bool started = false;
            return started;
        }
        // D7d names for the lower operations in LowerRecord and the in-flight call. Any other value reads as unknown.
        const char* lowerOpName(const uint8_t op) {
            switch (op) {
            case lowerOpAcquireReal: return "acq_real";
            case lowerOpAcquireGenerated: return "acq_gen";
            case lowerOpAcquireSync: return "acq_sync";
            case lowerOpPresentReal: return "pres_real";
            case lowerOpPresentGenerated: return "pres_gen";
            case lowerOpPresentSync: return "pres_sync";
            case lowerOpAcquireCall: return "acq_call";
            default: return "unknown";
            }
        }
        // Milliseconds with the given number of decimals, from nanoseconds.
        std::string millisecondsText(const int64_t nanoseconds, const int decimals) {
            char text[32];
            std::snprintf(text, sizeof(text), "%.*f", decimals, static_cast<double>(nanoseconds) / 1'000'000.0);
            return text;
        }
        // The milliseconds from `then` to `now`, one decimal. A time after the dump start reads as zero,
        // because a store or record can land after the dump's clock read.
        std::string agoText(const int64_t now, const int64_t then) {
            return millisecondsText(std::max<int64_t>(0, now - then), 1);
        }
        // The low 16 bits of a swapchain handle, in hex.
        std::string lowSwapchainHex(const uint64_t swapchain) {
            char text[8];
            std::snprintf(text, sizeof(text), "%x", static_cast<unsigned>(swapchain & 0xffffu));
            return text;
        }
        // D7b names for the submit kinds in SubmitRecord. Any other value reads as unknown.
        const char* submitKindName(const uint8_t kind) {
            switch (kind) {
            case submitKindCopy: return "copy";
            case submitKindRelease: return "release";
            case submitKindGeneratedCopy: return "gen_copy";
            case submitKindGeneratedSkip: return "gen_skip";
            default: return "unknown";
            }
        }
        // An index, or "-" when the submit has none.
        std::string indexText(const uint32_t index) {
            return index == UINT32_MAX ? std::string{"-"} : std::to_string(index);
        }
    }

    void InternalSwapchainImages::registerStallProbe(const InternalSwapchainImages* owner) {
        const std::lock_guard lock(stallRegistryMutex());
        try {
            stallRegistry().push_back(owner);
            // The watchdog runs inside this DSO. When the pin fails, it does not start: no stall dumps are
            // written, and a stuck GPU copy is neither reported nor recovered.
            if (!stallWatchdogStarted() && pinLayerLibrary()) {
                std::thread(&InternalSwapchainImages::stallWatchdogLoop).detach();
                stallWatchdogStarted() = true;
            }
        } catch (const std::exception& error) {
            std::cerr << "framegen-vulkan: d7 stall probe unavailable: " << error.what() << '\n';
        }
    }

    void InternalSwapchainImages::unregisterStallProbe(const InternalSwapchainImages* owner) {
        const std::lock_guard lock(stallRegistryMutex());
        std::erase(stallRegistry(), owner);
    }

    void InternalSwapchainImages::stallWatchdogLoop() {
        const int64_t started = steadyNanoseconds(present_diagnostics::Clock::now());
        // Dumps made in the current stall. A new present sets a new baseline and re-arms them.
        int dumps = 0;
        int64_t stallBaseline = started;
        GpuStallWatch gpuStalls;
        for (;;) {
            std::this_thread::sleep_for(stallPollInterval);
            try {
                for (const auto& event : gpuStalls.observe(present_diagnostics::fgTimelineStalls(gpuStallMinimumAgeNs),
                        steadyNanoseconds(present_diagnostics::Clock::now())))
                    handleGpuStall(event);
            } catch (const std::exception& error) {
                std::cerr << "framegen-vulkan: GPU stall check failed: " << error.what() << '\n';
            }
            // The application-stall dumps below need the pacing profile's present clock.
            if (!present_diagnostics::pacingProfileEnabled())
                continue;
            // Before the first application present, the stall is measured from the watchdog's start.
            const int64_t lastPresent = present_diagnostics::lastApplicationPresentNanoseconds();
            const int64_t baseline = lastPresent != 0 ? lastPresent : started;
            if (baseline != stallBaseline) {
                // A present arrived: the next stall is reported as well.
                stallBaseline = baseline;
                dumps = 0;
            }
            const int64_t stalled = steadyNanoseconds(present_diagnostics::Clock::now()) - baseline;
            // Dump number dumps + 1 is due once the stall has lasted 2 s, then 4 s, then 6 s.
            if (dumps == stallDumpsPerStall || stalled < stallNanoseconds * (dumps + 1))
                continue;
            ++dumps;
            // Holding the registry mutex keeps every listed owner alive until its dump ends.
            const std::lock_guard lock(stallRegistryMutex());
            for (const InternalSwapchainImages* owner : stallRegistry())
                owner->writeStallProbe(stalled);
            // The FG timelines of the swapchains, after their per-owner lines.
            present_diagnostics::writeFgTimelineProbe(stalled);
        }
    }

    const char* InternalSwapchainImages::resendHostAcquire(const GpuStall& stall) const {
        if (stall.hostAcquire == VK_NULL_HANDLE)
            return "none-queued-signal";
        const VkQueue spare = impl->queue->spare;
        if (spare == VK_NULL_HANDLE)
            return "none-no-spare-queue";
        // vkDeviceWaitIdle holds this mutex, so the spare queue is externally synchronised with it.
        std::unique_lock lock(impl->queue->mutex, std::defer_lock);
        for (int attempt = 0; !lock.try_lock(); ++attempt) {
            if (attempt == queueLockAttempts)
                return "none-queue-busy";
            std::this_thread::sleep_for(queueLockRetryInterval);
        }
        // The frame may have finished since the poll. Its semaphore then has no waiter.
        const auto current = present_diagnostics::fgTimelineStalls(gpuStallMinimumAgeNs);
        if (std::ranges::none_of(current, [&](const GpuStall& other) {
                return other.context == stall.context && other.value == stall.value; }))
            return "none-already-finished";
        const VkSubmitInfo submit{
            .sType = VK_STRUCTURE_TYPE_SUBMIT_INFO,
            .signalSemaphoreCount = 1,
            .pSignalSemaphores = &stall.hostAcquire,
        };
        return impl->funcs.QueueSubmit(spare, 1, &submit, VK_NULL_HANDLE) == VK_SUCCESS ? "sent" : "failed";
    }

    void InternalSwapchainImages::handleGpuStall(const GpuStallEvent& event) {
        const GpuStall& stall = event.stall;
        std::ostringstream line;
        line << "framegen-vulkan: GPU stall: state=";
        if (event.kind == GpuStallEvent::Kind::Recover) {
            const char* resend = "none-no-swapchain";
            {
                const std::lock_guard lock(stallRegistryMutex());
                for (const InternalSwapchainImages* owner : stallRegistry()) {
                    if (owner->impl->device != stall.device) continue;
                    owner->writeStallProbe(stall.ageNs);
                    // Owners of one device share its queues, so the first one is enough.
                    if (std::string_view(resend) == "none-no-swapchain") resend = owner->resendHostAcquire(stall);
                }
            }
            line << "stuck resend=" << resend;
        } else if (event.kind == GpuStallEvent::Kind::Cleared) {
            // The copy also leaves the list when its swapchain or its timeline is replaced.
            line << (present_diagnostics::fgTimelineFinished(stall.context, stall.value) ? "cleared" : "replaced")
                 << " after_ms=" << event.sinceNs / 1'000'000;
        } else {
            line << "not-recovered after_ms=" << event.sinceNs / 1'000'000 << " (restart the game)";
        }
        line << " context=" << stall.context << " source=" << stall.source << " copy=" << stall.value
             << " reached=" << stall.reached << " age_ms=" << stall.ageNs / 1'000'000
             << " acquire=" << (stall.hostAcquire ? "host" : "queued") << '\n';
        std::cerr << line.str();
    }

    // Diagnostics only. It never blocks the normal path: the queue mutex is try-locked for at
    // most 200 ms, with no lock held while it sleeps (the registry mutex that keeps this owner
    // alive stays held, as before), and the ring is try-locked by its own describe call. The
    // device queries read counters and fence status; none of them waits on the GPU.
    void InternalSwapchainImages::writeStallProbe(const int64_t stalledNanoseconds) const {
        const VkDevice device = impl->device;
        const auto& funcs = impl->funcs;
        // The dump time, the reference for every age in this line.
        const int64_t now = steadyNanoseconds(present_diagnostics::Clock::now());
        // A counter read; "unavailable" when the device does not expose the query.
        const auto counter = [&funcs, device](const VkSemaphore semaphore) -> std::string {
            if (!funcs.GetSemaphoreCounterValueKHR)
                return "unavailable";
            uint64_t value{};
            const VkResult result = funcs.GetSemaphoreCounterValueKHR(device, semaphore, &value);
            return result == VK_SUCCESS ? std::to_string(value)
                : "error" + std::to_string(static_cast<int>(result));
        };
        std::ostringstream line;
        line << "framegen-vulkan: d7 stall stall_ms=" << stalledNanoseconds / 1'000'000
             << " release_gpu=" << (impl->release ? counter(impl->release->handle()) : std::string{"none"})
             << " call_release_gpu="
             << (impl->callRelease ? counter(impl->callRelease->handle()) : std::string{"none"});

        // Up to 40 try-locks, 5 ms apart. Only when every attempt fails is the locked
        // group reported as busy.
        std::unique_lock queueLock(impl->queue->mutex, std::defer_lock);
        int lockTries = 0;
        bool locked = false;
        while (!locked && lockTries < queueLockAttempts) {
            if (lockTries > 0)
                std::this_thread::sleep_for(queueLockRetryInterval);
            ++lockTries;
            locked = queueLock.try_lock();
        }
        line << " lock_tries=" << lockTries;
        // Held only while try-locked: the worker's submits and fence resets need it, so the
        // fields read under it cannot change during the dump.
        line << " last_release=" << (locked ? std::to_string(impl->lastReleaseValue) : std::string{"busy"});
        std::string lastCallText{"busy"};
        if (locked) {
            const std::lock_guard leafLock(impl->leaf);
            lastCallText = std::to_string(impl->lastCallReleaseValue);
        }
        line << " last_call_release=" << lastCallText;
        line << " acq_wait=" << impl->probeAcquireWait.load(std::memory_order_relaxed)
             << " acq_index=" << impl->probeAcquireIndex.load(std::memory_order_relaxed)
             << " acq_tail=" << impl->probeAcquireTail.load(std::memory_order_relaxed);
        // Read without the queue lock: the tail handle is fixed after device creation, and the
        // counter query takes no externally synchronised handle.
        uint64_t tailGpu = 0;
        bool tailKnown = false;
        if (impl->queue->tail && funcs.GetSemaphoreCounterValueKHR)
            tailKnown = funcs.GetSemaphoreCounterValueKHR(device, impl->queue->tail, &tailGpu) == VK_SUCCESS;
        line << " tail_gpu=" << (!impl->queue->tail ? std::string{"none"}
            : tailKnown ? std::to_string(tailGpu) : counter(impl->queue->tail));
        line << " tail_submitted=" << impl->queue->tailSubmitted.load(std::memory_order_acquire);
        // The lower call in flight and the latest stored acquire of each application index.
        // Read without the queue lock: the atomics are the only fields involved.
        const uint8_t callOp = impl->queue->callOp.load(std::memory_order_acquire);
        line << " call=";
        if (callOp == lowerOpNone) {
            line << "none";
        } else {
            const uint32_t callLower = impl->queue->callLower.load(std::memory_order_relaxed);
            const int64_t callSince = impl->queue->callSinceNs.load(std::memory_order_relaxed);
            line << lowerOpName(callOp) << ":l" << indexText(callLower) << ':' << agoText(now, callSince);
        }
        line << " acq_by_index=";
        const size_t indexed = std::min(impl->images.size(), Impl::stallProbeIndexSlots);
        for (size_t index = 0; index < indexed; ++index) {
            line << (index ? " " : "") << index << ':';
            const int64_t storedAt = impl->probeAtOf[index].load(std::memory_order_acquire);
            if (storedAt == 0) {
                line << '-';
                continue;
            }
            line << impl->probeWaitOf[index].load(std::memory_order_relaxed) << '/'
                 << impl->probeTailOf[index].load(std::memory_order_relaxed) << "/-"
                 << agoText(now, storedAt);
        }

        line << " ring=";
        if (const auto states = impl->ring.tryDescribe()) {
            for (size_t index = 0; index < states->size(); ++index) {
                const auto& [letter, value] = (*states)[index];
                line << (index ? " " : "") << index << ':' << letter << ':' << value;
            }
        } else {
            line << "busy";
        }

        // VK_SUCCESS (0) is signalled, VK_NOT_READY (1) is pending, and a negative value is an error.
        // Under the queue lock only: commitLowerAcquire resets these fences under it, and
        // vkResetFences externally synchronises them.
        line << " fences=";
        if (locked) {
            for (size_t slot = 0; slot < impl->lowerFences.size(); ++slot)
                line << (slot ? "," : "") << static_cast<int>(funcs.GetFenceStatus(device, impl->lowerFences[slot]));
        } else {
            line << "busy";
        }
        line << " lower_head=" << (locked ? std::to_string(impl->lowerHead) : std::string{"busy"});
        line << " worker_slot=" << (locked ? std::to_string(impl->workerSlot) : std::string{"busy"});
        if (locked) {
            // Oldest first. The entry at recentNext is the oldest, and the next to be
            // overwritten, so the walk starts there. A zero tail is an entry never written.
            // Completion comes from tail_gpu, not the record's fence: a record can outlive the
            // swapchain that owned its fence. d = done (tail_gpu reached it), p = pending, ? = unknown.
            const DeferredPresentQueue& queue = *impl->queue;
            line << " recent=";
            bool first = true;
            for (size_t step = 0; step < queue.recent.size(); ++step) {
                const SubmitRecord& record = queue.recent[(queue.recentNext + step) % queue.recent.size()];
                if (record.tail == 0)
                    continue;
                line << (first ? "" : " ") << record.tail << ':' << submitKindName(record.kind)
                     << ":a" << indexText(record.applicationIndex)
                     << ":l" << indexText(record.lowerIndex)
                     << ":w" << record.waits << ':'
                     << (!tailKnown ? '?' : record.tail <= tailGpu ? 'd' : 'p');
                // The batch ordinal, and for a generated skip the reason it presented no image.
                if (record.source != 0)
                    line << ":s" << record.source;
                if (record.kind == submitKindGeneratedSkip)
                    line << ":r" << DeferredPresent::skipReasonName(record.reason);
                first = false;
            }
            // The finished lower calls, oldest first. A zero start marks an entry never written.
            line << " lower=";
            bool firstLower = true;
            for (size_t step = 0; step < queue.lower.size(); ++step) {
                const LowerRecord& record = queue.lower[(queue.lowerNext + step) % queue.lower.size()];
                if (record.startNs == 0)
                    continue;
                line << (firstLower ? "" : " ") << record.tail << ':' << lowerOpName(record.op)
                     << ":l" << indexText(record.lowerIndex) << ":r" << record.result
                     << ":s" << record.source << ":x" << lowSwapchainHex(record.swapchain)
                     << ":-" << agoText(now, record.startNs)
                     << ':' << millisecondsText(record.endNs - record.startNs, 2);
                firstLower = false;
            }
            // The queue mutex is released before the write, so a slow stderr never holds it.
            queueLock.unlock();
        }
        std::cerr << line.str() << '\n';
    }
}
