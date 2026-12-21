/* SPDX-License-Identifier: GPL-3.0-or-later */
#include "swapchain/deferred_present.hpp"
#include "swapchain/private_present_queue.hpp"
#include "swapchain/present_feedback_probe.hpp"
#include <fgvk-common/vulkan/command_buffer.hpp>
#include <algorithm>
#include <array>
#include <atomic>
#include <cmath>
#include <condition_variable>
#include <cstdlib>
#include <cstring>
#include <iomanip>
#include <iostream>
#include <mutex>
#include <optional>
#include <thread>
#include <type_traits>
#include <vector>

using namespace fgvk::layer;
using namespace std::chrono_literals;
namespace {
void expect(bool value, const char* message) {
    if (!value) { std::cerr << "FAIL: " << message << '\n'; std::exit(1); }
}
template<class T> T handle(uintptr_t value) {
    if constexpr (std::is_pointer_v<T>) return reinterpret_cast<T>(value);
    else return static_cast<T>(value);
}
std::atomic_uint calls{}, active{}, maximum{};
VkResult lowerResult{VK_SUCCESS};
VkSwapchainKHR observedSwapchain{};
VkSemaphore observedWait{};
VkFence observedFence{};
uint32_t observedImage{};
uint64_t observedId{}, observedId2{};
VkPresentModeKHR observedMode{};
DeferredPresent::Clock::time_point observedAt{};
#if defined(VK_EXT_present_timing)
uint64_t observedTargetTime{};
uint32_t observedTimingNodes{};
// PT1: the timing request of each lower present in presentation order: whether it carried a VkPresentTimingsInfoEXT, and the
// VkPresentTimingInfoEXT it carried.
struct TimingSeen {
    bool requested{};
    VkPresentTimingInfoEXT info{};
};
std::vector<TimingSeen> timingLog;
#endif
// The identified ID of each lower present in presentation order (0 when it has none).
std::mutex presentLogMutex;
std::vector<uint64_t> presentLog;
bool presentedContains(uint64_t id) {
    const std::lock_guard lock(presentLogMutex);
    return std::find(presentLog.begin(), presentLog.end(), id) != presentLog.end();
}
std::vector<uint64_t> presentedIds() {
    const std::lock_guard lock(presentLogMutex);
    return presentLog;
}
void clearPresentLog() {
    const std::lock_guard lock(presentLogMutex);
    presentLog.clear();
}
#if defined(VK_EXT_present_timing)
// PT1: the timing requests of the lower presents since the last clear, in presentation order.
void clearTimingLog() {
    const std::lock_guard lock(presentLogMutex);
    timingLog.clear();
}
std::vector<TimingSeen> timingRequests() {
    const std::lock_guard lock(presentLogMutex);
    return timingLog;
}
#endif
// A driver wait that succeeds only once the worker has presented the ID, so a
// wait that returned before its own real would report VK_ERROR_UNKNOWN.
auto awaitedPresent(uint64_t id) {
    return [id](uint64_t, uint64_t) { return presentedContains(id) ? VK_SUCCESS : VK_ERROR_UNKNOWN; };
}
VkResult VKAPI_CALL present(VkQueue queue, const VkPresentInfoKHR* info) {
    expect(queue == handle<VkQueue>(7), "worker borrowed an application queue");
    const auto concurrent = ++active;
    auto previous = maximum.load();
    while (previous < concurrent && !maximum.compare_exchange_weak(previous, concurrent)) {}
    std::this_thread::sleep_for(100us);
    observedAt = DeferredPresent::Clock::now();
    observedSwapchain = info->pSwapchains[0];
    observedImage = info->pImageIndices[0];
    observedWait = info->pWaitSemaphores[0];
    observedFence = VK_NULL_HANDLE;
    observedId = observedId2 = 0;
    observedMode = VK_PRESENT_MODE_MAX_ENUM_KHR;
#if defined(VK_EXT_present_timing)
    observedTargetTime = 0;
    observedTimingNodes = 0;
    TimingSeen seen{};
#endif
    for (const void* chain = info->pNext; chain;) {
        VkStructureType type{}; std::memcpy(&type, chain, sizeof(type));
        if (type == VK_STRUCTURE_TYPE_SWAPCHAIN_PRESENT_FENCE_INFO_EXT) {
            VkSwapchainPresentFenceInfoEXT node{}; std::memcpy(&node, chain, sizeof(node));
            observedFence = node.pFences[0];
        } else if (type == VK_STRUCTURE_TYPE_PRESENT_ID_KHR) {
            VkPresentIdKHR node{}; std::memcpy(&node, chain, sizeof(node));
            observedId = node.pPresentIds[0];
#if defined(VK_KHR_present_id2)
        } else if (type == VK_STRUCTURE_TYPE_PRESENT_ID_2_KHR) {
            VkPresentId2KHR node{}; std::memcpy(&node, chain, sizeof(node));
            observedId2 = node.pPresentIds[0];
#endif
        } else if (type == VK_STRUCTURE_TYPE_SWAPCHAIN_PRESENT_MODE_INFO_EXT) {
            VkSwapchainPresentModeInfoEXT node{}; std::memcpy(&node, chain, sizeof(node));
            observedMode = node.pPresentModes[0];
#if defined(VK_EXT_present_timing)
        } else if (type == VK_STRUCTURE_TYPE_PRESENT_TIMINGS_INFO_EXT) {
            VkPresentTimingsInfoEXT node{}; std::memcpy(&node, chain, sizeof(node));
            expect(node.swapchainCount == 1 && node.pTimingInfos, "timing request lost its array");
            observedTargetTime = node.pTimingInfos[0].targetTime;
            ++observedTimingNodes;
            seen.requested = true;
            seen.info = node.pTimingInfos[0];
#endif
        } else expect(false, "unknown metadata reached worker");
        const void* next{};
        std::memcpy(&next, static_cast<const std::byte*>(chain) +
            offsetof(VkBaseInStructure, pNext), sizeof(next));
        chain = next;
    }
    {
        const std::lock_guard lock(presentLogMutex);
        presentLog.push_back(observedId ? observedId : observedId2);
#if defined(VK_EXT_present_timing)
        timingLog.push_back(seen);
#endif
    }
    ++calls;
    --active;
    return lowerResult;
}
void queueRequest() {
    // Room for one extra queue only; a larger family is covered at the end of this function.
    std::array families{VkQueueFamilyProperties{.queueCount = 3}};
    std::array priorities{0.25F, 0.75F};
    VkDeviceQueueCreateInfo requested{
        .sType = VK_STRUCTURE_TYPE_DEVICE_QUEUE_CREATE_INFO,
        .queueFamilyIndex = 0, .queueCount = 2, .pQueuePriorities = priorities.data(),
    };
    VkDeviceCreateInfo original{
        .sType = VK_STRUCTURE_TYPE_DEVICE_CREATE_INFO,
        .queueCreateInfoCount = 1, .pQueueCreateInfos = &requested,
    };
    PrivatePresentQueueRequest reservation(original, families, 0);
    auto modified = original;
    reservation.apply(modified);
    expect(reservation.index == 2 && modified.pQueueCreateInfos[0].queueCount == 3,
        "did not reserve an unexposed queue index");
    expect(requested.queueCount == 2 && modified.pQueueCreateInfos[0].pQueuePriorities != priorities.data() &&
        modified.pQueueCreateInfos[0].pQueuePriorities[0] == 0.25F &&
        modified.pQueueCreateInfos[0].pQueuePriorities[2] == 0.75F,
        "reservation changed caller arrays or priorities");
    families[0].queueCount = 2;
    expect(!PrivatePresentQueueRequest(original, families, 0).index,
        "reserved beyond physical queue capacity");
    families[0].queueCount = 4;
    requested.flags = VK_DEVICE_QUEUE_CREATE_PROTECTED_BIT;
    expect(!PrivatePresentQueueRequest(original, families, 0).index,
        "reserved a protected queue through ordinary GetDeviceQueue");
    requested.flags = 0;
    expect(!PrivatePresentQueueRequest(original, families, std::nullopt).index,
        "reserved a queue for an unprovisioned device");
    std::array split{requested, requested};
    split[1].flags = VK_DEVICE_QUEUE_CREATE_PROTECTED_BIT;
    original.queueCreateInfoCount = 2;
    original.pQueueCreateInfos = split.data();
    expect(!PrivatePresentQueueRequest(original, families, 0).index,
        "ignored other queue requests in the same family");
    // A family with room for two extra queues still gets exactly one: the present
    // queue at index 2, and no second private queue is reserved.
    std::array roomyFamilies{VkQueueFamilyProperties{.queueCount = 4}};
    std::array roomyPriorities{0.25F, 0.75F};
    VkDeviceQueueCreateInfo roomyRequested{
        .sType = VK_STRUCTURE_TYPE_DEVICE_QUEUE_CREATE_INFO,
        .queueFamilyIndex = 0, .queueCount = 2, .pQueuePriorities = roomyPriorities.data(),
    };
    VkDeviceCreateInfo roomyOriginal{
        .sType = VK_STRUCTURE_TYPE_DEVICE_CREATE_INFO,
        .queueCreateInfoCount = 1, .pQueueCreateInfos = &roomyRequested,
    };
    PrivatePresentQueueRequest roomyReservation(roomyOriginal, roomyFamilies, 0);
    auto roomyModified = roomyOriginal;
    roomyReservation.apply(roomyModified);
    expect(roomyReservation.index == 2 && roomyModified.pQueueCreateInfos[0].queueCount == 3,
        "room for two extra queues did not reserve exactly one");
    const float* roomyExtra = roomyModified.pQueueCreateInfos[0].pQueuePriorities;
    expect(roomyExtra[0] == 0.25F && roomyExtra[1] == 0.75F && roomyExtra[2] == 0.75F,
        "the single extra queue did not take the last requested priority");
    // The compute family also asks for the recovery queue, and gives it up first when space is short.
    PrivatePresentQueueRequest spare(roomyOriginal, roomyFamilies, 0, true);
    auto spareModified = roomyOriginal;
    spare.apply(spareModified);
    expect(spare.index == 2 && spare.spare == 3 && spareModified.pQueueCreateInfos[0].queueCount == 4 &&
        spareModified.pQueueCreateInfos[0].pQueuePriorities[3] == 0.75F, "did not reserve the recovery queue");
    roomyFamilies[0].queueCount = 3;
    const PrivatePresentQueueRequest tight(roomyOriginal, roomyFamilies, 0, true);
    expect(tight.index == 2 && !tight.spare, "the recovery queue displaced the present queue");
}

void crossFamilyHandoff() {
    constexpr uint32_t workFamily = 0;
    constexpr uint32_t callerFamily = 1;
    const std::array alternate{IncompatiblePresentQueue{callerFamily, 0}};
    const std::array sharedFamilies{workFamily, callerFamily};
    const auto surfaceSupport = [](uint32_t) -> std::optional<bool> { return true; };
    expect(selectPresentFamilyRoute(alternate, sharedFamilies, workFamily, true, surfaceSupport) ==
        PresentFamilyRoute::Private, "cross-family concurrent swapchain did not select the private route");
    expect(selectPresentFamilyRoute(alternate, {}, workFamily, true, surfaceSupport) ==
        PresentFamilyRoute::Native, "cross-family exclusive swapchain bypassed the ownership guard");

    struct DummyDriver {
        std::shared_ptr<DeferredPresentQueue> privateQueue;
        VkSemaphore appReady;
        VkSemaphore sourceTimeline;
        VkSemaphore copyReady;
        uint32_t submitted{};
        bool presented{};
    };
    static DummyDriver driver;
    driver = {std::make_shared<DeferredPresentQueue>(), handle<VkSemaphore>(11),
        handle<VkSemaphore>(12), handle<VkSemaphore>(13)};
    driver.privateQueue->queue = handle<VkQueue>(7);

    vk::VulkanInstanceFuncs fi{};
    fi.GetPhysicalDeviceQueueFamilyProperties = [](VkPhysicalDevice, uint32_t* count,
            VkQueueFamilyProperties* properties) {
        *count = 2;
        if (properties)
            properties[0].queueFlags = VK_QUEUE_GRAPHICS_BIT | VK_QUEUE_COMPUTE_BIT;
    };
    vk::VulkanDeviceFuncs df{};
    df.GetDeviceQueue = [](VkDevice, uint32_t family, uint32_t, VkQueue* queue) {
        expect(family == workFamily, "Vulkan wrapper took its default queue from the caller family");
        *queue = handle<VkQueue>(8);
    };
    df.CreateCommandPool = [](VkDevice, const VkCommandPoolCreateInfo* info,
            const VkAllocationCallbacks*, VkCommandPool* pool) {
        expect(info->queueFamilyIndex == workFamily, "command pool family changed");
        *pool = handle<VkCommandPool>(1);
        return VK_SUCCESS;
    };
    df.DestroyCommandPool = [](VkDevice, VkCommandPool, const VkAllocationCallbacks*) {};
    df.CreatePipelineCache = [](VkDevice, const VkPipelineCacheCreateInfo*,
            const VkAllocationCallbacks*, VkPipelineCache* cache) {
        *cache = handle<VkPipelineCache>(1);
        return VK_SUCCESS;
    };
    df.DestroyPipelineCache = [](VkDevice, VkPipelineCache, const VkAllocationCallbacks*) {};
    df.QueueSubmit = [](VkQueue queue, uint32_t count, const VkSubmitInfo* submit, VkFence) {
        expect(queue == driver.privateQueue->queue && count == 1, "layer submitted work on an application queue");
        bool mutexAvailable = false;
        std::thread contender([&] {
            mutexAvailable = driver.privateQueue->mutex.try_lock();
            if (mutexAvailable)
                driver.privateQueue->mutex.unlock();
        });
        contender.join();
        expect(!mutexAvailable, "private submit did not hold the presentation queue mutex");
        expect(submit->waitSemaphoreCount == 1 && submit->signalSemaphoreCount == 1 &&
            submit->commandBufferCount == 1, "cross-family submit changed work or semaphore counts");
        const auto* timeline = static_cast<const VkTimelineSemaphoreSubmitInfo*>(submit->pNext);
        expect(timeline && timeline->waitSemaphoreValueCount == 1 &&
            timeline->signalSemaphoreValueCount == 1, "cross-family submit lost timeline metadata");
        if (driver.submitted == 0) {
            expect(submit->pWaitSemaphores[0] == driver.appReady &&
                submit->pSignalSemaphores[0] == driver.sourceTimeline &&
                timeline->pSignalSemaphoreValues[0] == 1, "source copy lost the application's wait");
        } else {
            expect(driver.submitted == 1 && submit->pWaitSemaphores[0] == driver.sourceTimeline &&
                timeline->pWaitSemaphoreValues[0] == 1 &&
                submit->pSignalSemaphores[0] == driver.copyReady, "output copy broke the semaphore chain");
        }
        ++driver.submitted;
        return VK_SUCCESS;
    };
    const vk::Vulkan vk(handle<VkInstance>(1), handle<VkDevice>(1),
        handle<VkPhysicalDevice>(1), fi, df, workFamily, true);
    {
        const vk::PresentQueueScope caller(vk.dev(), callerFamily, handle<VkQueue>(9));
        const vk::PresentQueueScope work(vk.dev(), workFamily, driver.privateQueue->queue,
            &driver.privateQueue->mutex);
        const std::array sourceCommands{handle<VkCommandBuffer>(1)};
        const std::array outputCommands{handle<VkCommandBuffer>(2)};
        vk::CommandBuffer::submitCommands(vk, sourceCommands, std::span{&driver.appReady, 1},
            VK_NULL_HANDLE, 0, {}, driver.sourceTimeline, 1);
        vk::CommandBuffer::submitCommands(vk, outputCommands, {}, driver.sourceTimeline, 1,
            std::span{&driver.copyReady, 1}, VK_NULL_HANDLE, 0);
    }

    DeferredPresent worker(driver.privateQueue, [](VkQueue queue, const VkPresentInfoKHR* info) {
        expect(queue == driver.privateQueue->queue && driver.submitted == 2,
            "lower present did not follow both private submits");
        expect(info->waitSemaphoreCount == 1 && info->pWaitSemaphores[0] == driver.copyReady,
            "lower present reused the already-consumed application semaphore");
        driver.presented = true;
        return VK_SUCCESS;
    }, vk.dev());
    const auto swapchain = handle<VkSwapchainKHR>(21);
    const uint32_t index = 0;
    const VkPresentInfoKHR presentInfo{.sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR,
        .waitSemaphoreCount = 1, .pWaitSemaphores = &driver.copyReady,
        .swapchainCount = 1, .pSwapchains = &swapchain, .pImageIndices = &index};
    expect(worker.enqueue(presentInfo, DeferredPresent::Clock::now()), "worker rejected cross-family output");
    const auto completion = worker.finish(1'000'000'000);
    expect(completion && completion->result == VK_SUCCESS && driver.presented,
        "dummy cross-family present did not complete");
}

std::mutex readinessMutex;
std::condition_variable readinessChanged;
bool readinessEntered{}, readinessReleased{};
VkResult readinessResult{VK_SUCCESS};
VkResult VKAPI_CALL waitReady(VkDevice device, const VkSemaphoreWaitInfo* info, uint64_t timeout) {
    expect(device == handle<VkDevice>(21) && info->semaphoreCount == 1 &&
        info->pSemaphores[0] == handle<VkSemaphore>(31) && info->pValues[0] == 17 && timeout == 50'000'000,
        "worker did not wait for the submitted backend timeline");
    std::unique_lock lock(readinessMutex);
    readinessEntered = true;
    readinessChanged.notify_one();
    expect(readinessChanged.wait_for(lock, 1s, [] { return readinessReleased; }),
        "producer could not run while worker waited for GPU readiness");
    return readinessResult;
}
void readinessDoesNotBlockProducer() {
    auto queue = std::make_shared<DeferredPresentQueue>();
    queue->queue = handle<VkQueue>(7);
    DeferredPresent worker(queue, present);
    VkSwapchainKHR swapchain = handle<VkSwapchainKHR>(11);
    VkSemaphore wait = handle<VkSemaphore>(12);
    uint32_t image{};
    VkPresentInfoKHR info{.sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR,
        .waitSemaphoreCount = 1, .pWaitSemaphores = &wait,
        .swapchainCount = 1, .pSwapchains = &swapchain, .pImageIndices = &image};
    for (const auto result : {VK_SUCCESS, VK_TIMEOUT, VK_ERROR_DEVICE_LOST}) {
        {
            const std::lock_guard lock(readinessMutex);
            readinessEntered = readinessReleased = false;
            readinessResult = result;
        }
        const auto before = calls.load();
        expect(worker.beginBatch(2, {handle<VkDevice>(21), handle<VkSemaphore>(31), 17, waitReady}),
            "GPU-pending batch rejected");
        // An already expired first slot must move with GPU readiness, while
        // timeout/error paths return every image without timed output debt.
        const auto first = DeferredPresent::Clock::now() - 20ms;
        expect(worker.enqueue(info, first), "GPU-pending generated image rejected");
        ++image;
        expect(worker.enqueue(info, first + 5ms), "GPU-pending real image rejected");
        worker.closeBatch();
        {
            std::unique_lock lock(readinessMutex);
            expect(readinessChanged.wait_for(lock, 1s, [] { return readinessEntered; }),
                "worker did not observe GPU readiness");
            expect(!worker.finish(0) && calls == before,
                "pending GPU work escaped its readiness wait");
            readinessReleased = true;
        }
        readinessChanged.notify_one();
        const auto completion = worker.finish(UINT64_MAX);
        expect(completion && completion->count == 2 && calls == before + 2,
            "GPU readiness path dropped or duplicated an image");
        expect(completion->readinessMiss == (result != VK_SUCCESS) &&
                completion->result == (result < 0 ? result : VK_SUCCESS),
            "readiness timeout/error changed ordinary image-return semantics");
        if (result == VK_SUCCESS)
            expect(completion->readinessShift >= 20ms &&
                    completion->calls[1].started >= completion->calls[0].started + 4ms,
                "late GPU readiness compressed outputs into a catch-up burst");
    }
}

void boundedBatch() {
    auto queue = std::make_shared<DeferredPresentQueue>();
    queue->queue = handle<VkQueue>(7);
    VkSwapchainKHR swapchain = handle<VkSwapchainKHR>(11);
    VkSemaphore wait = handle<VkSemaphore>(12);
    uint32_t image = 0;
    VkPresentInfoKHR info{.sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR,
        .waitSemaphoreCount = 1, .pWaitSemaphores = &wait,
        .swapchainCount = 1, .pSwapchains = &swapchain, .pImageIndices = &image};
    DeferredPresent worker(queue, present);
    const auto before = calls.load();
    const auto start = DeferredPresent::Clock::now() + 2ms;
    expect(!worker.beginBatch(DeferredPresent::capacity + 1), "unbounded batch admitted");
    expect(worker.beginBatch(5), "bounded complete batch rejected");
    expect(!worker.beginBatch(1), "second source batch admitted");
    for (unsigned i = 0; i < 5; ++i) {
        image = i;
        expect(worker.enqueue(info, start + i * 2ms), "tail slot rejected");
    }
    expect(!worker.enqueue(info, start), "tail exceeded admitted capacity");
    expect(!worker.finish(0), "open batch completed before seal");
    worker.closeBatch();
    const auto completed = worker.finish(UINT64_MAX);
    expect(completed && completed->count == 5 && calls == before + 5 && observedImage == 4,
        "tail dropped or duplicated an acquired image");
    for (size_t i = 1; i < completed->count; ++i)
        expect(completed->calls[i].started >= completed->calls[i - 1].started + 1ms,
            "worker compressed an overdue tail into catch-up presents");
    expect(worker.beginBatch(2), "empty batch admission failed");
    worker.closeBatch();
    expect(worker.finish(0)->count == 0, "empty pressure drain blocked or invented output");
    expect(worker.beginBatch(2), "error batch admission failed");
    lowerResult = VK_ERROR_OUT_OF_DATE_KHR;
    expect(worker.enqueue(info, start) && worker.enqueue(info, start + 2ms), "error tail admission failed");
    worker.closeBatch();
    const auto failed = worker.finish(UINT64_MAX);
    expect(failed && failed->count == 2 && failed->result == VK_ERROR_OUT_OF_DATE_KHR,
        "tail error lost remaining image returns or actual error");
    lowerResult = VK_SUCCESS;

    // Model normal driver work, a late wake, and a long blocking call on
    // the same timeline. Only late starts shift phase; call duration must
    // not be charged a second time after every output interval.
    auto previousRequested = start;
    auto previousStarted = start;
    for (size_t i = 1; i <= 16; ++i) {
        const auto requested = start + i * 10ms;
        const auto finished = previousStarted + (i == 8 ? 15ms : 1ms);
        const auto next = DeferredPresent::nextOutputDeadline(
            requested, previousRequested, previousStarted);
        const auto actual = std::max(next, finished) + (i == 4 ? 7ms : 0ms);
        expect(actual >= previousStarted + 5ms,
            "late output replayed an expired request slot");
        if (i == 3) expect(actual == start + 30ms,
            "normal driver call cost accumulated into the output period");
        if (i == 5) expect(actual == start + 57ms,
            "late worker start lost the following output phase");
        if (i == 9) expect(actual == start + 102ms,
            "a blocking lower call added another full interval after returning");
        previousRequested = requested;
        previousStarted = actual;
    }
    previousRequested = previousStarted = start;
    for (size_t i = 1; i < 1000; ++i) {
        const auto requested = start + i * 10ms;
        previousStarted = DeferredPresent::nextOutputDeadline(
            requested, previousRequested, previousStarted) + 100us;
        expect(previousStarted == requested + 100us,
            "normal wake lateness ratcheted the worker's absolute period");
        previousRequested = requested;
    }
}
std::vector<uint32_t> orderedImages;
std::vector<VkQueue> orderedQueues;
const void* synchronousChain{};
VkResult VKAPI_CALL orderedPresent(VkQueue queue, const VkPresentInfoKHR* info) {
    orderedQueues.push_back(queue);
    orderedImages.push_back(info->pImageIndices[0]);
    if (info->pImageIndices[0] == 20)
        expect(info->pNext == synchronousChain && info->pResults,
            "synchronous fallback copied or lost caller metadata/results");
    return VK_SUCCESS;
}
void completePresentationOrder() {
    auto queue = std::make_shared<DeferredPresentQueue>();
    queue->queue = handle<VkQueue>(7);
    DeferredPresent worker(queue, orderedPresent);
    VkSwapchainKHR swapchain = handle<VkSwapchainKHR>(11);
    VkSemaphore wait = handle<VkSemaphore>(12);
    uint32_t image = 10;
    VkPresentInfoKHR info{.sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR,
        .waitSemaphoreCount = 1, .pWaitSemaphores = &wait,
        .swapchainCount = 1, .pSwapchains = &swapchain, .pImageIndices = &image};
    const auto at = DeferredPresent::Clock::now();
    expect(worker.beginBatch(2), "ordered batch admission failed");
    expect(queue->presentNow(orderedPresent, info) == VK_SUCCESS, "first output failed");
    image = 11; expect(worker.enqueue(info, at + 1ms), "middle output rejected");
    image = 12; expect(worker.enqueue(info, at + 2ms), "real output rejected");
    worker.closeBatch();
    expect(worker.finish(UINT64_MAX)->count == 2, "ordered batch failed to drain");
    // Native-only, partial/error and unsupported-chain paths remain
    // synchronous, without migrating to an application queue.
    VkPresentRegionsKHR damage{.sType = VK_STRUCTURE_TYPE_PRESENT_REGIONS_KHR};
    VkResult callerResult{};
    synchronousChain = &damage;
    image = 20; info.pNext = synchronousChain; info.pResults = &callerResult;
    expect(queue->presentNow(orderedPresent, info) == VK_SUCCESS, "native fallback failed");
    info.pNext = nullptr; info.pResults = nullptr;
    expect(worker.beginBatch(5), "next complete ready batch rejected");
    for (uint32_t i = 30; i <= 34; ++i) {
        image = i;
        expect(worker.enqueue(info, at + (i - 28) * 1ms), "next tail output rejected");
    }
    worker.closeBatch();
    expect(worker.finish(UINT64_MAX)->count == 5, "next complete batch failed to drain");
    expect(orderedImages == std::vector<uint32_t>{10, 11, 12, 20, 30, 31, 32, 33, 34},
        "generated/real/native/next-batch sequence changed");
    expect(std::all_of(orderedQueues.begin(), orderedQueues.end(), [&](VkQueue observed) {
        return observed == queue->queue;
    }), "CPU-ordered output sequence split across Vulkan queues");
}
void lifecycle() {
    auto queue = std::make_shared<DeferredPresentQueue>();
    queue->queue = handle<VkQueue>(7);
    VkSwapchainKHR swapchain = handle<VkSwapchainKHR>(11);
    VkSemaphore wait = handle<VkSemaphore>(12);
    VkFence fence = handle<VkFence>(13);
    uint32_t image = 4;
    VkSwapchainPresentFenceInfoEXT fences{
        .sType = VK_STRUCTURE_TYPE_SWAPCHAIN_PRESENT_FENCE_INFO_EXT,
        .swapchainCount = 1, .pFences = &fence,
    };
    VkPresentInfoKHR info{
        .sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR, .pNext = &fences,
        .waitSemaphoreCount = 1, .pWaitSemaphores = &wait,
        .swapchainCount = 1, .pSwapchains = &swapchain, .pImageIndices = &image,
    };
    DeferredPresent worker(queue, present);
    std::unique_lock heldQueue(queue->mutex);
    const auto deadline = DeferredPresent::Clock::now() + 30ms;
    expect(worker.enqueue(info, deadline), "valid singleton was rejected");
    expect(!worker.enqueue(info, deadline), "allowed more than one retained image");
    expect(!worker.finish(0), "poll blocked or completed before deadline");
    expect(!worker.finish(100'000), "finite acquire timeout was ignored");
    bool acquired = false;
    expect(worker.pollAcquire([&] { acquired = true; return VK_SUCCESS; }) == VK_NOT_READY && !acquired,
        "acquire poll waited on or bypassed the private queue lock");
    heldQueue.unlock();
    expect(worker.pollAcquire([&] {
        expect(active == 0, "acquire overlapped lower presentation host access");
        acquired = true;
        return VK_SUCCESS;
    }) == VK_SUCCESS && acquired && !worker.finish(0),
        "spare-image acquisition waited for the retained output deadline");
    // The game may now change all caller storage while doing next-frame work.
    swapchain = handle<VkSwapchainKHR>(91);
    wait = handle<VkSemaphore>(92);
    fence = handle<VkFence>(93);
    image = 99;
    const auto completion = worker.finish(UINT64_MAX);
    expect(completion && completion->result == VK_SUCCESS && observedAt >= deadline,
        "worker compressed a late interval or lost its actual result");
    expect(observedSwapchain == handle<VkSwapchainKHR>(11) && observedWait == handle<VkSemaphore>(12) &&
        observedFence == handle<VkFence>(13) && observedImage == 4,
        "worker retained caller pointers instead of copying values");
    expect(calls == 1 && worker.finish(0)->started == DeferredPresent::Clock::time_point{},
        "completion was presented or consumed twice");
    lowerResult = VK_ERROR_OUT_OF_DATE_KHR;
    expect(worker.enqueue(info, DeferredPresent::Clock::now()), "completed slot was not reusable");
    expect(worker.finish(UINT64_MAX)->result == VK_ERROR_OUT_OF_DATE_KHR,
        "asynchronous recreation error was discarded");
    lowerResult = VK_SUCCESS;
    VkPresentIdKHR unsupported{.sType = VK_STRUCTURE_TYPE_PRESENT_ID_KHR};
    info.pNext = &unsupported;
    expect(!worker.enqueue(info, deadline), "borrowed an unknown caller pNext chain");
    uint64_t id = 101;
    VkPresentModeKHR mode = VK_PRESENT_MODE_FIFO_KHR;
    VkPresentIdKHR ids{.sType = VK_STRUCTURE_TYPE_PRESENT_ID_KHR,
        .pNext = &fences, .swapchainCount = 1, .pPresentIds = &id};
    VkSwapchainPresentModeInfoEXT modes{.sType = VK_STRUCTURE_TYPE_SWAPCHAIN_PRESENT_MODE_INFO_EXT,
        .pNext = &ids, .swapchainCount = 1, .pPresentModes = &mode};
    info.pNext = &modes;
    expect(DeferredPresent::supportsChain(info.pNext), "caller ID/fence/mode snapshot rejected");
    expect(worker.enqueue(info, DeferredPresent::Clock::now() + 2ms), "caller snapshot admission failed");
    id = 777; mode = VK_PRESENT_MODE_IMMEDIATE_KHR; fence = handle<VkFence>(94);
    ids.pNext = nullptr; modes.pNext = nullptr;
    expect(worker.finish(UINT64_MAX)->result == VK_SUCCESS && observedId == 101 &&
        observedMode == VK_PRESENT_MODE_FIFO_KHR && observedFence == handle<VkFence>(93),
        "worker borrowed caller IDs, modes, fences or chain links");
    ids.pNext = &ids;
    expect(!DeferredPresent::supportsChain(&ids), "duplicate/cyclic ID chain admitted");
    VkPresentRegionsKHR damage{.sType = VK_STRUCTURE_TYPE_PRESENT_REGIONS_KHR};
    modes.pNext = &damage;
    expect(!DeferredPresent::supportsChain(&modes), "unknown suffix admitted");
#if defined(VK_KHR_present_id2)
    VkPresentId2KHR ids2{.sType = VK_STRUCTURE_TYPE_PRESENT_ID_2_KHR,
        .swapchainCount = 1, .pPresentIds = &id};
    info.pNext = &ids2;
    expect(worker.enqueue(info, DeferredPresent::Clock::now() + 2ms), "ID2 snapshot rejected");
    id = 888;
    expect(worker.finish(UINT64_MAX)->result == VK_SUCCESS && observedId2 == 777,
        "worker lost or borrowed caller ID2");
#endif
    info.pNext = nullptr;
    VkResult callerResult{};
    info.pResults = &callerResult;
    expect(!worker.enqueue(info, deadline), "retained a caller result pointer");
    info.pResults = nullptr;
    const auto before = calls.load();
    {
        DeferredPresent retiring(queue, present);
        expect(retiring.enqueue(info, DeferredPresent::Clock::now() + 2ms), "teardown admission failed");
    }
    expect(calls == before + 1, "destruction lost a retained image or left a live worker");
    for (unsigned i = 0; i < 100; ++i) {
        expect(worker.enqueue(info, DeferredPresent::Clock::now()), "repeated handoff failed");
        expect(worker.finish(UINT64_MAX)->result == VK_SUCCESS, "repeated completion failed");
    }
    {
        DeferredPresent other(queue, present);
        expect(worker.enqueue(info, DeferredPresent::Clock::now()) &&
            other.enqueue(info, DeferredPresent::Clock::now()), "independent surfaces could not hand off");
        expect(worker.finish(UINT64_MAX)->result == VK_SUCCESS &&
            other.finish(UINT64_MAX)->result == VK_SUCCESS, "shared-queue completion failed");
    }
    expect(maximum == 1, "private queue was accessed concurrently");
}
}
void waitForRetainedId() {
    for (const bool id2 : {
            false,
#if defined(VK_KHR_present_id2)
            true,
#endif
        }) {
        auto queue = std::make_shared<DeferredPresentQueue>();
        queue->queue = handle<VkQueue>(7);
        const auto device = handle<VkDevice>(42);
        const auto swapchain = handle<VkSwapchainKHR>(43);
        const auto semaphore = handle<VkSemaphore>(44);
        const uint32_t image = 1;
        uint64_t id = 123;
        VkPresentIdKHR ids{.sType = VK_STRUCTURE_TYPE_PRESENT_ID_KHR,
            .swapchainCount = 1, .pPresentIds = &id};
#if defined(VK_KHR_present_id2)
        VkPresentId2KHR ids2{.sType = VK_STRUCTURE_TYPE_PRESENT_ID_2_KHR,
            .swapchainCount = 1, .pPresentIds = &id};
        const void* chain = id2 ? static_cast<void*>(&ids2) : &ids;
#else
        const void* chain = &ids;
#endif
        VkPresentInfoKHR info{.sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR,
            .pNext = chain,
            .waitSemaphoreCount = 1, .pWaitSemaphores = &semaphore,
            .swapchainCount = 1, .pSwapchains = &swapchain, .pImageIndices = &image};
        unsigned lowerWaits{};
        {
            DeferredPresent worker(queue, present, device);
            expect(worker.enqueue(info, DeferredPresent::Clock::now() + 30ms),
                "retained caller ID was not admitted");
            const auto lowerWait = [&](uint64_t, uint64_t) { ++lowerWaits; return VK_SUCCESS; };
            expect(DeferredPresent::waitForPresent(device, swapchain, id, 0, lowerWait) == VK_TIMEOUT && !lowerWaits,
                "poll forwarded a retained ID that the driver has not received");
            expect(DeferredPresent::waitForPresent(device, swapchain, id, 1'000'000, lowerWait) == VK_TIMEOUT && !lowerWaits,
                "finite wait exceeded the delivery budget or fabricated completion");
            VkResult result = VK_ERROR_UNKNOWN;
            std::thread waiter([&] {
                result = DeferredPresent::waitForPresent(device, swapchain, id, 200'000'000,
                    [&](uint64_t, uint64_t remaining) {
                        ++lowerWaits;
                        expect((id2 ? observedId2 : observedId) == id,
                            "wait2 on another thread reached the driver before the real ID's present returned");
                        expect(remaining > 0 && remaining < 200'000'000,
                            "handoff time was added to the application's finite wait budget");
                        return VK_TIMEOUT;
                    });
            });
            expect(worker.finish(UINT64_MAX).has_value(), "retained present did not complete");
            waiter.join();
            expect(result == VK_TIMEOUT && lowerWaits == 1,
                "lower presentation completion/result was replaced by worker submission");
            expect(DeferredPresent::waitForPresent(device, swapchain, id, UINT64_MAX,
                    [&](uint64_t, uint64_t remaining) {
                        expect(remaining == UINT64_MAX, "infinite driver wait became finite");
                        return VK_SUBOPTIMAL_KHR;
                    }) == VK_SUBOPTIMAL_KHR,
                "completed delivery did not preserve the driver's result");
            expect(worker.takeCompletionPacingWait().waited == 0ns,
                "a completed delivery attributed worker delay already spent before a successful wait");
            ++id;
            expect(worker.beginBatch(1) &&
                    worker.enqueue(info, DeferredPresent::Clock::now() + 10ms),
                "delivery could not retain its real ID");
            worker.closeBatch();
            expect(DeferredPresent::waitForPresent(device, swapchain, id, UINT64_MAX, lowerWait) == VK_SUCCESS,
                "completion-paced source could not join its pending real ID");
            expect(worker.finish(UINT64_MAX).has_value(), "delivery did not complete");
            const auto completedBeforePoll = DeferredPresent::Clock::now();
            expect(DeferredPresent::waitForPresent(device, swapchain, id, 0,
                    [](uint64_t, uint64_t) { return VK_SUCCESS; }) == VK_SUCCESS,
                "completed real-ID poll changed driver completion");
            const auto capWait = worker.takeCompletionPacingWait();
            expect(capWait.waited > 0ns && worker.takeCompletionPacingWait().waited == 0ns,
                "completion-paced source did not consume the worker's measured wait exactly once");
            expect(capWait.finished <= completedBeforePoll,
                "repeated successful polls refreshed a stale source-completion timestamp");
            ++id;
            expect(worker.enqueue(info, DeferredPresent::Clock::now() + 2ms),
                "overlapped source ID was not admitted");
            worker.applicationAcquire();
            expect(DeferredPresent::waitForPresent(device, swapchain, id, UINT64_MAX, lowerWait) == VK_SUCCESS,
                "overlapped completion wait failed");
            expect(worker.finish(UINT64_MAX).has_value() && worker.takeCompletionPacingWait().waited == 0ns,
                "concurrent producer inherited a different thread's output delay");
            ++id;
            lowerResult = VK_ERROR_OUT_OF_DATE_KHR;
            expect(worker.enqueue(info, DeferredPresent::Clock::now() + 1ms),
                "error-path caller ID was not admitted");
            expect(DeferredPresent::waitForPresent(device, swapchain, id, UINT64_MAX, lowerWait) ==
                    VK_ERROR_OUT_OF_DATE_KHR && lowerWaits == 3,
                "rejected lower ID was forwarded to a driver wait or its error was lost");
            expect(worker.finish(UINT64_MAX).has_value(), "error-path retained present did not complete");
            lowerResult = VK_SUCCESS;
        }
        expect(DeferredPresent::waitForPresent(device, swapchain, id, 0,
                [&](uint64_t, uint64_t timeout) { expect(timeout == 0, "unmanaged poll timeout changed"); return VK_SUCCESS; }) == VK_SUCCESS,
            "destroyed worker left a stale caller-ID registry entry");
    }
}

namespace {
std::atomic_uint copyChecks{};
VkResult VKAPI_CALL copyStatus(VkDevice device, VkFence fence) {
    expect(device == handle<VkDevice>(3) && fence == handle<VkFence>(5),
        "copy observation borrowed the wrong device or fence");
    expect(active == 0 && observedImage == (copyChecks == 0 ? 2u : 4u),
        "copy observation ran before the corresponding lower present returned");
    return copyChecks++ == 0 ? VK_NOT_READY : VK_ERROR_DEVICE_LOST;
}
void observeCopiesWithoutChangingDelivery() {
    auto queue = std::make_shared<DeferredPresentQueue>(); queue->queue = handle<VkQueue>(7);
    DeferredPresent worker(queue, present);
    const auto swapchain = handle<VkSwapchainKHR>(8);
    const auto semaphore = handle<VkSemaphore>(9);
    uint32_t image = 2;
    const VkPresentInfoKHR info{.sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR,
        .waitSemaphoreCount = 1, .pWaitSemaphores = &semaphore,
        .swapchainCount = 1, .pSwapchains = &swapchain, .pImageIndices = &image};
    const auto first = DeferredPresent::Clock::now() + 1ms;
    expect(worker.beginBatch(2, {.device = handle<VkDevice>(3),
        .copyFence = handle<VkFence>(5), .copyStatus = copyStatus}) &&
        worker.enqueue(info, first, true), "profiled batch was not admitted");
    image = 4;
    expect(worker.enqueue(info, first + 1ms), "profiled real image was not retained");
    worker.closeBatch();
    const auto completion = worker.finish(UINT64_MAX);
    expect(completion && completion->count == 2 && completion->result == VK_SUCCESS && copyChecks == 2 &&
        completion->calls[0].copyChecked && completion->calls[0].copyStatus == VK_NOT_READY &&
        completion->calls[1].copyChecked && completion->calls[1].copyStatus == VK_ERROR_DEVICE_LOST &&
        completion->calls[0].generated && !completion->calls[1].generated &&
        completion->calls[0].imageIndex == 2 && completion->calls[1].imageIndex == 4 &&
        completion->calls[0].scheduled == first &&
        completion->calls[0].copySampledAt >= completion->calls[0].finished &&
        completion->calls[1].copySampledAt >= completion->calls[1].finished,
        "nonblocking copy observation changed delivery or lost output identity/error evidence");
    expect(worker.enqueue(info, first + 2ms), "unobserved batch was not admitted");
    const auto unobserved = worker.finish(UINT64_MAX);
    expect(unobserved && !unobserved->calls[0].copyChecked && copyChecks == 2,
        "disabled copy profiling still queried the GPU or fabricated readiness");
}
struct ObserverState { std::atomic_uint calls{}; };
VkResult observePresent(void* owner, PFN_vkQueuePresentKHR lower, VkQueue queue,
        const VkPresentInfoKHR& info, uint64_t context, uint64_t source, bool generated, uint64_t* feedback) {
    auto& state = *static_cast<ObserverState*>(owner);
    expect(context == 123 && source == 456 && generated == (state.calls == 0),
        "retained observer lost the admitted context/source/output role");
    expect(feedback != nullptr, "retained observer lost the feedback out-parameter");
    ++state.calls;
    return lower(queue, &info);
}
void observerLifetimeAndForwarding() {
    auto queue = std::make_shared<DeferredPresentQueue>(); queue->queue = handle<VkQueue>(7);
    auto state = std::make_shared<ObserverState>();
    std::weak_ptr<ObserverState> weak = state;
    {
        DeferredPresent worker(queue, present);
        const auto swapchain = handle<VkSwapchainKHR>(8);
        const auto semaphore = handle<VkSemaphore>(9);
        uint32_t image = 2;
        const VkPresentInfoKHR info{.sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR,
            .waitSemaphoreCount = 1, .pWaitSemaphores = &semaphore,
            .swapchainCount = 1, .pSwapchains = &swapchain, .pImageIndices = &image};
        const auto deadline = DeferredPresent::Clock::now() + 1ms;
        expect(worker.beginBatch(2, {.observer = state, .observe = observePresent, .context = 123, .source = 456}) &&
            worker.enqueue(info, deadline, true), "observed worker batch was not admitted");
        state.reset();
        image = 4;
        expect(worker.enqueue(info, deadline + 1ms), "observed real output was not admitted");
        worker.closeBatch();
        const auto before = calls.load();
        const auto completion = worker.finish(UINT64_MAX);
        expect(completion && completion->count == 2 && completion->result == VK_SUCCESS &&
            !weak.expired() && weak.lock()->calls == 2 && calls >= before,
            "observer changed completion or lost its owned lifetime");
    }
    expect(weak.expired(), "destroyed worker retained observation state");
}
}
void releasedBatchKeepsSlotsOnJoin() {
    auto queue = std::make_shared<DeferredPresentQueue>();
    queue->queue = handle<VkQueue>(7);
    VkSwapchainKHR swapchain = handle<VkSwapchainKHR>(11);
    VkSemaphore wait = handle<VkSemaphore>(12);
    uint32_t image = 0;
    VkPresentInfoKHR info{.sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR,
        .waitSemaphoreCount = 1, .pWaitSemaphores = &wait,
        .swapchainCount = 1, .pSwapchains = &swapchain, .pImageIndices = &image};
    DeferredPresent worker(queue, present);
    const auto start = DeferredPresent::Clock::now();
    const auto generatedSlot = start + 20ms;
    const auto limit = start + 40ms;
    expect(worker.beginBatch(2, {.latestOutput = limit, .overlap = true}), "released batch rejected");
    expect(worker.enqueue(info, generatedSlot, true) && worker.enqueue(info, start + 180ms),
        "released outputs rejected");
    worker.closeBatch();
    expect(!worker.finish(1'000'000), "short join finished before the released batch's slots");
    const auto joined = worker.finish(UINT64_MAX);
    expect(joined && joined->count == 2 && joined->calls[0].scheduled == generatedSlot &&
        joined->calls[0].started >= generatedSlot && joined->calls[1].scheduled == limit &&
        joined->calls[1].started >= limit, "join changed a released output slot or bypassed the batch limit");
}
std::vector<std::pair<uint32_t, DeferredPresent::Clock::time_point>> timedImages;
VkResult VKAPI_CALL timedPresent(VkQueue, const VkPresentInfoKHR* info) {
    timedImages.emplace_back(info->pImageIndices[0], DeferredPresent::Clock::now());
    return VK_SUCCESS;
}
void overlappingBatchRetainsOlder() {
    auto queue = std::make_shared<DeferredPresentQueue>();
    queue->queue = handle<VkQueue>(7);
    VkSwapchainKHR swapchain = handle<VkSwapchainKHR>(11);
    VkSemaphore wait = handle<VkSemaphore>(12);
    uint32_t image = 0;
    VkPresentInfoKHR info{.sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR,
        .waitSemaphoreCount = 1, .pWaitSemaphores = &wait,
        .swapchainCount = 1, .pSwapchains = &swapchain, .pImageIndices = &image};
    DeferredPresent worker(queue, timedPresent);
    timedImages.clear();
    const auto start = DeferredPresent::Clock::now();
    expect(worker.beginBatch(2, {.overlap = true}), "overlapping batch A rejected");
    expect(worker.enqueue(info, start), "overlapping A0 rejected");
    image = 1;
    expect(worker.enqueue(info, start + 30ms), "overlapping A1 rejected");
    worker.closeBatch();
    expect(worker.retainable(), "sealed overlapping batch was not retainable");
    const auto retainStarted = DeferredPresent::Clock::now();
    expect(worker.finish(UINT64_MAX, true).has_value(), "retained wait failed");
    expect(DeferredPresent::Clock::now() - retainStarted < 5ms,
        "retained wait waited for the older overlapping batch");
    expect(worker.beginBatch(2, {.overlap = true}), "overlapping batch B rejected");
    image = 2;
    expect(worker.enqueue(info, start + 10ms), "overlapping B0 rejected");
    image = 3;
    expect(worker.enqueue(info, start + 20ms), "overlapping B1 rejected");
    worker.closeBatch();
    const auto older = worker.finish(UINT64_MAX);
    expect(older.has_value() && older->count == 2 && older->calls[1].imageIndex == 1,
        "older overlapping batch was not completed first");
    expect(worker.hasCompletion(), "newer overlapping batch completion was lost");
    const auto newer = worker.finish(0);
    expect(newer.has_value() && newer->count == 2 && newer->calls[0].imageIndex == 2,
        "newer overlapping batch completion changed order");
    expect(timedImages.size() == 4 && timedImages[0].first == 0 && timedImages[1].first == 1 &&
            timedImages[2].first == 2 && timedImages[3].first == 3,
        "overlapping presentation order changed");
    expect(timedImages[2].second >= timedImages[1].second,
        "newer overlapping batch started before the older batch's last output");
}
void overlappingBatchAdmitsAfterWorkerRetires() {
    auto queue = std::make_shared<DeferredPresentQueue>();
    queue->queue = handle<VkQueue>(7);
    VkSwapchainKHR swapchain = handle<VkSwapchainKHR>(11);
    VkSemaphore wait = handle<VkSemaphore>(12);
    uint32_t image = 0;
    VkPresentInfoKHR info{.sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR,
        .waitSemaphoreCount = 1, .pWaitSemaphores = &wait,
        .swapchainCount = 1, .pSwapchains = &swapchain, .pImageIndices = &image};
    DeferredPresent worker(queue, present);
    const auto retireBatch = [&] {
        expect(worker.beginBatch(1, {.overlap = true}), "retiring overlap batch rejected");
        expect(worker.enqueue(info, DeferredPresent::Clock::now()), "retiring overlap output rejected");
        worker.closeBatch();
        const auto deadline = DeferredPresent::Clock::now() + 1s;
        while (worker.pending() && DeferredPresent::Clock::now() < deadline)
            std::this_thread::sleep_for(100us);
        expect(!worker.pending() && worker.hasCompletion(), "worker did not queue its retired batch");
    };
    // Model a completion that arrives after the game thread's last poll.
    expect(!worker.hasCompletion(), "unexpected completion before the first batch");
    retireBatch();
    expect(!worker.beginBatch(1), "ordinary batch bypassed an uncollected completion");
    for (image = 1; image < 4; ++image) retireBatch();
    expect(!worker.beginBatch(1, {.overlap = true}), "batch admitted without a completion slot");
    for (image = 0; image < 4; ++image) {
        const auto completion = worker.finish(0);
        expect(completion && completion->count == 1 && completion->calls[0].imageIndex == image,
            "overlap admission lost or reordered a completion");
    }

    lowerResult = VK_ERROR_OUT_OF_DATE_KHR;
    retireBatch();
    expect(!worker.beginBatch(1, {.overlap = true}), "overlap batch bypassed an uncollected error");
    const auto failed = worker.finish(0);
    expect(failed && failed->result == VK_ERROR_OUT_OF_DATE_KHR, "present error was lost");
    lowerResult = VK_SUCCESS;
}
void nonOverlappableDoesNotRetain() {
    auto queue = std::make_shared<DeferredPresentQueue>();
    queue->queue = handle<VkQueue>(7);
    VkSwapchainKHR swapchain = handle<VkSwapchainKHR>(11);
    VkSemaphore wait = handle<VkSemaphore>(12);
    uint32_t image = 0;
    VkPresentInfoKHR info{.sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR,
        .waitSemaphoreCount = 1, .pWaitSemaphores = &wait,
        .swapchainCount = 1, .pSwapchains = &swapchain, .pImageIndices = &image};
    DeferredPresent worker(queue, timedPresent);
    expect(worker.beginBatch(1), "ordinary batch rejected");
    expect(worker.enqueue(info, DeferredPresent::Clock::now() + 20ms), "ordinary output rejected");
    worker.closeBatch();
    expect(!worker.retainable(), "non-overlappable batch was retained");
    expect(!worker.beginBatch(1, {.overlap = true}), "overlapping batch admitted behind a non-overlappable batch");
    expect(!worker.beginBatch(1), "ordinary batch admitted behind a pending batch");
    expect(worker.finish(UINT64_MAX).has_value(), "ordinary batch did not complete");
}
// TF1: a new worker's behind flag is non-null and clear.
void trueFifoBehindFlag() {
    auto queue = std::make_shared<DeferredPresentQueue>();
    queue->queue = handle<VkQueue>(7);
    DeferredPresent worker(queue, timedPresent);
    const auto behind = worker.behindFlag();
    expect(behind && !behind->behind.load(), "a new worker reported itself behind schedule");
}
// TF3: the flag polls on a short sleep, bounded, so a missed transition fails the test instead of hanging it.
void waitForBehindFlag(const std::shared_ptr<FifoBehind>& behind, bool value) {
    const auto until = DeferredPresent::Clock::now() + 5s;
    while (behind->behind.load() != value && DeferredPresent::Clock::now() < until)
        std::this_thread::sleep_for(100us);
}
// TF3: a true-FIFO batch admitted behind an earlier batch with no output presented holds the game until that
// output presents.
void trueFifoQueuedBatchHoldsUntilHeadPresents() {
    auto queue = std::make_shared<DeferredPresentQueue>();
    queue->queue = handle<VkQueue>(7);
    VkSwapchainKHR swapchain = handle<VkSwapchainKHR>(11);
    VkSemaphore wait = handle<VkSemaphore>(12);
    uint32_t image = 0;
    VkPresentInfoKHR info{.sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR,
        .waitSemaphoreCount = 1, .pWaitSemaphores = &wait,
        .swapchainCount = 1, .pSwapchains = &swapchain, .pImageIndices = &image};
    DeferredPresent worker(queue, timedPresent);
    timedImages.clear();
    const auto behind = worker.behindFlag();
    const auto start = DeferredPresent::Clock::now();
    // The head's only output is due in 300 ms, so it has no output presented while the newer batch is admitted.
    expect(worker.beginBatch(1, {.overlap = true, .trueFifo = true}) && worker.enqueue(info, start + 300ms),
        "trueFifo head batch rejected");
    worker.closeBatch();
    ++image;
    expect(worker.beginBatch(1, {.overlap = true, .trueFifo = true}) && worker.enqueue(info, start + 300ms),
        "trueFifo newer batch rejected");
    worker.closeBatch();
    expect(behind->behind.load(), "a newer batch with an unpresented head did not hold the game");
    waitForBehindFlag(behind, false);
    expect(!behind->behind.load(), "the game stayed held after the head's first output presented");
    expect(worker.finish(UINT64_MAX).has_value() && worker.finish(UINT64_MAX).has_value(),
        "trueFifo batches did not complete");
    expect(timedImages.size() == 2 && timedImages[0].first == 0 && timedImages[1].first == 1,
        "trueFifo outputs presented out of order");
}
// TF3: with three pending batches the check reads the batch before the newest, so a partly presented head does not
// hide a middle batch with no output presented.
void trueFifoQueuedMiddleBatchHoldsGame() {
    auto queue = std::make_shared<DeferredPresentQueue>();
    queue->queue = handle<VkQueue>(7);
    VkSwapchainKHR swapchain = handle<VkSwapchainKHR>(11);
    VkSemaphore wait = handle<VkSemaphore>(12);
    uint32_t image = 0;
    VkPresentInfoKHR info{.sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR,
        .waitSemaphoreCount = 1, .pWaitSemaphores = &wait,
        .swapchainCount = 1, .pSwapchains = &swapchain, .pImageIndices = &image};
    DeferredPresent worker(queue, timedPresent);
    timedImages.clear();
    const auto behind = worker.behindFlag();
    const auto start = DeferredPresent::Clock::now();
    // The head has two outputs: the first is due now, the second in 200 ms. The middle's only output is due in 600 ms.
    expect(worker.beginBatch(2, {.overlap = true, .trueFifo = true}) && worker.enqueue(info, start),
        "trueFifo head batch rejected");
    image = 1;
    expect(worker.enqueue(info, start + 200ms), "trueFifo head's second output rejected");
    worker.closeBatch();
    image = 2;
    expect(worker.beginBatch(1, {.overlap = true, .trueFifo = true}) && worker.enqueue(info, start + 600ms),
        "trueFifo middle batch rejected");
    worker.closeBatch();
    image = 3;
    expect(worker.beginBatch(1, {.overlap = true, .trueFifo = true}) && worker.enqueue(info, start + 600ms),
        "trueFifo newest batch rejected");
    worker.closeBatch();
    // The head's first output presents at once. The middle still has none, so the game stays held.
    std::this_thread::sleep_for(50ms);
    expect(behind->behind.load(), "a partly presented head hid a middle batch with no output presented");
    // The head's second output presents at 200 ms, and the middle's only output is due at 600 ms: still held at 400 ms.
    std::this_thread::sleep_until(start + 400ms);
    expect(behind->behind.load(),
        "the head's last output released the game while the middle batch had no output presented");
    waitForBehindFlag(behind, false);
    expect(!behind->behind.load(), "the game stayed held after the middle batch's first output presented");
    expect(worker.finish(UINT64_MAX).has_value() && worker.finish(UINT64_MAX).has_value() &&
        worker.finish(UINT64_MAX).has_value(), "trueFifo middle batches did not complete");
    expect(timedImages.size() == 4 && timedImages[0].first == 0 && timedImages[1].first == 1 &&
            timedImages[2].first == 2 && timedImages[3].first == 3,
        "trueFifo middle-batch outputs presented out of order");
}
// TF3: one pending batch never holds the game.
void trueFifoSingleBatchDoesNotHoldGame() {
    auto queue = std::make_shared<DeferredPresentQueue>();
    queue->queue = handle<VkQueue>(7);
    VkSwapchainKHR swapchain = handle<VkSwapchainKHR>(11);
    VkSemaphore wait = handle<VkSemaphore>(12);
    uint32_t image = 0;
    VkPresentInfoKHR info{.sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR,
        .waitSemaphoreCount = 1, .pWaitSemaphores = &wait,
        .swapchainCount = 1, .pSwapchains = &swapchain, .pImageIndices = &image};
    DeferredPresent worker(queue, timedPresent);
    const auto behind = worker.behindFlag();
    const auto start = DeferredPresent::Clock::now();
    expect(worker.beginBatch(1, {.overlap = true, .trueFifo = true}) && worker.enqueue(info, start + 100ms),
        "single trueFifo batch rejected");
    expect(!behind->behind.load(), "a single pending batch held the game");
    worker.closeBatch();
    expect(worker.finish(UINT64_MAX).has_value(), "single trueFifo batch did not complete");
    expect(!behind->behind.load(), "a finished single batch left the game held");
}
// TF3: without trueFifo, a queued batch never holds the game.
void ordinaryQueuedBatchDoesNotHoldGame() {
    auto queue = std::make_shared<DeferredPresentQueue>();
    queue->queue = handle<VkQueue>(7);
    VkSwapchainKHR swapchain = handle<VkSwapchainKHR>(11);
    VkSemaphore wait = handle<VkSemaphore>(12);
    uint32_t image = 0;
    VkPresentInfoKHR info{.sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR,
        .waitSemaphoreCount = 1, .pWaitSemaphores = &wait,
        .swapchainCount = 1, .pSwapchains = &swapchain, .pImageIndices = &image};
    DeferredPresent worker(queue, timedPresent);
    const auto behind = worker.behindFlag();
    const auto start = DeferredPresent::Clock::now();
    expect(worker.beginBatch(1, {.overlap = true}) && worker.enqueue(info, start + 300ms),
        "ordinary head batch rejected");
    worker.closeBatch();
    ++image;
    expect(worker.beginBatch(1, {.overlap = true}) && worker.enqueue(info, start + 300ms),
        "ordinary newer batch rejected");
    worker.closeBatch();
    expect(!behind->behind.load(), "a batch without true FIFO held the game");
    expect(worker.finish(UINT64_MAX).has_value() && worker.finish(UINT64_MAX).has_value(),
        "ordinary batches did not complete");
}
void overlapAcquireDoesNotDrainFutureOutputs() {
    auto queue = std::make_shared<DeferredPresentQueue>();
    queue->queue = handle<VkQueue>(7);
    DeferredPresent worker(queue, timedPresent);
    const auto swapchain = handle<VkSwapchainKHR>(11);
    const auto semaphore = handle<VkSemaphore>(12);
    uint32_t image{};
    const VkPresentInfoKHR info{.sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR,
        .waitSemaphoreCount = 1, .pWaitSemaphores = &semaphore,
        .swapchainCount = 1, .pSwapchains = &swapchain, .pImageIndices = &image};
    timedImages.clear();
    const auto start = DeferredPresent::Clock::now();
    expect(worker.beginBatch(1, {.overlap = true}) &&
        worker.enqueue(info, start + 10ms), "overlap acquire first batch rejected");
    worker.closeBatch();
    ++image;
    expect(worker.beginBatch(1, {.overlap = true}) &&
        worker.enqueue(info, start + 1s), "overlap acquire future batch rejected");
    worker.closeBatch();
    unsigned polls{};
    {
        const std::lock_guard lock(queue->mutex);
        expect(worker.waitAcquire(0, [&] { ++polls; return VK_SUCCESS; }) == VK_NOT_READY && !polls,
            "timeout-zero acquire blocked on the queue lock or called the lower API concurrently");
    }
    expect(worker.waitAcquire(1'000'000, [] { return VK_NOT_READY; }) == VK_TIMEOUT,
        "finite overlap acquire did not exhaust its total budget");
    const auto result = worker.waitAcquire(UINT64_MAX, [&] {
        ++polls;
        return timedImages.empty() ? VK_NOT_READY : VK_SUBOPTIMAL_KHR;
    });
    expect(result == VK_SUBOPTIMAL_KHR && worker.pending(),
        "acquisition waited for the future batch or lost a suboptimal result");
    {
        const std::lock_guard lock(queue->mutex);
        expect(timedImages.size() == 1 && timedImages[0].second >= start + 10ms,
            "image pressure expedited the first output or drained future outputs");
    }
    expect(worker.waitAcquire(UINT64_MAX, [] { return VK_ERROR_OUT_OF_DATE_KHR; }) == VK_ERROR_OUT_OF_DATE_KHR,
        "overlap acquisition swallowed the lower acquire error");
    expect(worker.finish(UINT64_MAX).has_value(), "overlap acquisition teardown failed");
    while (worker.hasCompletion()) static_cast<void>(worker.finish(0));

    lowerResult = VK_ERROR_DEVICE_LOST;
    DeferredPresent failed(queue, present);
    expect(failed.beginBatch(1, {.overlap = true}) && failed.enqueue(info, DeferredPresent::Clock::now()),
        "asynchronous error batch rejected");
    failed.closeBatch();
    expect(failed.waitAcquire(UINT64_MAX, [] { return VK_NOT_READY; }) == VK_ERROR_DEVICE_LOST,
        "overlap acquire ignored an asynchronous present error");
    expect(failed.finish(UINT64_MAX)->result == VK_ERROR_DEVICE_LOST, "asynchronous error was consumed by acquire");
    lowerResult = VK_SUCCESS;
}
void overlapRingOfThree() {
    auto queue = std::make_shared<DeferredPresentQueue>();
    queue->queue = handle<VkQueue>(7);
    VkSwapchainKHR swapchain = handle<VkSwapchainKHR>(11);
    VkSemaphore wait = handle<VkSemaphore>(12);
    uint32_t image = 0;
    VkPresentInfoKHR info{.sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR,
        .waitSemaphoreCount = 1, .pWaitSemaphores = &wait,
        .swapchainCount = 1, .pSwapchains = &swapchain, .pImageIndices = &image};
    uint64_t id = 201;
    VkPresentIdKHR ids{.sType = VK_STRUCTURE_TYPE_PRESENT_ID_KHR,
        .swapchainCount = 1, .pPresentIds = &id};
    VkPresentInfoKHR identified = info;
    identified.pNext = &ids;
    DeferredPresent worker(queue, timedPresent);
    timedImages.clear();
    const auto due = DeferredPresent::Clock::now() + 150ms;
    image = 0;
    expect(worker.beginBatch(1, {.overlap = true}), "first ring batch rejected");
    expect(worker.enqueue(info, due), "first ring output rejected");
    worker.closeBatch();
    // The second and third batches carry identified outputs, which overlap the pending
    // batches ahead of them and register their own present IDs.
    expect(worker.beginBatch(1, {.overlap = true}), "second ring batch rejected");
    image = 1;
    expect(worker.enqueue(identified, due + 200ms), "identified image rejected behind a pending batch");
    worker.closeBatch();
    expect(worker.beginBatch(1, {.overlap = true}), "third ring batch rejected");
    uint64_t thirdId = 202;
    VkPresentIdKHR thirdIds{.sType = VK_STRUCTURE_TYPE_PRESENT_ID_KHR,
        .swapchainCount = 1, .pPresentIds = &thirdId};
    VkPresentInfoKHR thirdIdentified = info;
    thirdIdentified.pNext = &thirdIds;
    image = 2;
    expect(worker.enqueue(thirdIdentified, due + 201ms), "identified image rejected with two pending batches");
    worker.closeBatch();
    expect(!worker.beginBatch(1, {.overlap = true}),
        "fourth overlapped batch admitted beside three pending batches");
    // A retained join waits for the oldest slot while the two newer batches stay queued.
    const auto oldest = worker.finish(UINT64_MAX, true);
    expect(oldest && oldest->count == 1 && oldest->calls[0].imageIndex == 0 &&
        oldest->calls[0].started >= due, "retained join changed the oldest output's slot");
    expect(!worker.finish(0) && worker.pending(), "retained join awaited a newer batch");
    // The remaining batches complete oldest first.
    const auto second = worker.finish(UINT64_MAX);
    expect(second && second->count == 1 && second->calls[0].imageIndex == 1,
        "second ring batch did not complete before the newest");
    const auto third = worker.finish(UINT64_MAX);
    expect(third && third->count == 1 && third->calls[0].imageIndex == 2,
        "third ring batch did not complete last");
    expect(!worker.hasCompletion() && !worker.pending(), "ring left a batch behind");
    expect(timedImages.size() == 3 && timedImages[0].first == 0 && timedImages[1].first == 1 &&
            timedImages[2].first == 2, "ring presentation order changed");
}
void overlapAcceptsPresentId() {
    auto queue = std::make_shared<DeferredPresentQueue>();
    queue->queue = handle<VkQueue>(7);
    VkSwapchainKHR swapchain = handle<VkSwapchainKHR>(11);
    VkSemaphore wait = handle<VkSemaphore>(12);
    uint32_t image = 0;
    VkPresentInfoKHR info{.sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR,
        .waitSemaphoreCount = 1, .pWaitSemaphores = &wait,
        .swapchainCount = 1, .pSwapchains = &swapchain, .pImageIndices = &image};
    DeferredPresent worker(queue, timedPresent);
    // Leave time to admit the newer batch before the head's slot.
    const auto start = DeferredPresent::Clock::now() + 150ms;
    expect(worker.beginBatch(1, {.overlap = true}), "overlapping head batch rejected");
    expect(worker.enqueue(info, start), "overlapping head image rejected");
    worker.closeBatch();
    expect(worker.beginBatch(2, {.overlap = true}), "overlapping second batch rejected");
    uint64_t id = 101;
    VkPresentIdKHR ids{.sType = VK_STRUCTURE_TYPE_PRESENT_ID_KHR,
        .swapchainCount = 1, .pPresentIds = &id};
    VkPresentInfoKHR identified = info;
    identified.pNext = &ids;
    expect(worker.enqueue(identified, start + 1ms), "overlapping second batch rejected a present ID");
    expect(worker.enqueue(info, start + 1ms), "overlapping second batch rejected an unidentified image");
    worker.closeBatch();
    const auto older = worker.finish(UINT64_MAX);
    expect(older.has_value() && older->count == 1, "overlapping head batch did not complete");
    const auto newer = worker.finish(UINT64_MAX);
    expect(newer.has_value() && newer->count == 2, "overlapping second batch did not complete");
}
// A caller can omit IDs, then start with 1. Only the on-screen path translates IDs.
void lateApplicationIds(bool translate) {
#if defined(VK_KHR_present_id2)
    auto queue = std::make_shared<DeferredPresentQueue>();
    queue->queue = handle<VkQueue>(7);
    const auto device = handle<VkDevice>(41);
    const auto swapchain = handle<VkSwapchainKHR>(11);
    std::optional<OnScreenProfile> profile;
    if (translate)
        profile.emplace(handleBits(device), handleBits(swapchain), 1,
            [](uint64_t, uint64_t) { return VK_SUCCESS; }, [](const OnScreenRecord&) {});
    DeferredPresent worker(queue, present, device);
    if (profile) worker.setOnScreen(&profile->lowerIds(), &profile->watch());
    PresentFeedbackProbe probe;
    probe.configure(true);
    lowerResult = VK_SUCCESS;
    clearPresentLog();
    for (uint32_t image = 0; image < 3; ++image) {
        const VkSemaphore wait = handle<VkSemaphore>(12 + image);
        const uint64_t id = image;
        const VkPresentId2KHR ids{.sType = VK_STRUCTURE_TYPE_PRESENT_ID_2_KHR,
            .swapchainCount = 1, .pPresentIds = &id};
        const VkPresentInfoKHR info{.sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR,
            .pNext = id ? &ids : nullptr, .waitSemaphoreCount = 1, .pWaitSemaphores = &wait,
            .swapchainCount = 1, .pSwapchains = &swapchain, .pImageIndices = &image};
        probe.observeApplicationId(id ? std::optional{id} : std::nullopt, true);
        expect(!probe.pollTarget(), "probe polled an omitted ID");
        expect(worker.beginBatch(1, {.overlap = true}) &&
            worker.enqueue(info, DeferredPresent::Clock::now()), "late ID batch rejected");
        worker.closeBatch();
    }
    for (size_t i = 0; i < 3; ++i) {
        const auto batch = worker.finish(UINT64_MAX);
        expect(batch && batch->count == 1 && batch->calls[0].appPresentId == i,
            "a real lost its application ID");
    }
    expect(presentedIds() == (translate ? std::vector<uint64_t>{1, 2, 3} : std::vector<uint64_t>{0, 1, 2}),
        "lower ID collided with a late first application ID");
    for (uint64_t id = 1; id <= 2; ++id) {
        probe.observeApplicationId(std::nullopt);
        expect(probe.pollTarget() == id, "feedback followed the wrong real");
        bool called{};
        expect(DeferredPresent::waitForPresent(device, swapchain, id, 0,
            [&](uint64_t lowerId, uint64_t) {
                called = true;
                return lowerId == id + translate ? VK_SUCCESS : VK_ERROR_UNKNOWN;
            }) == VK_SUCCESS && called, "wait missed its real");
    }
#else
    static_cast<void>(translate);
#endif
}
// Two overlapping identified batches. Each wait joins its own record: an undelivered
// record is not answered by the driver, an unregistered ID goes straight to it, and
// presentation follows batch order whatever order the waits come in.
void twoIdentifiedBatchesJoinTheirOwnRecords() {
    auto queue = std::make_shared<DeferredPresentQueue>();
    queue->queue = handle<VkQueue>(7);
    const auto device = handle<VkDevice>(42);
    const auto swapchain = handle<VkSwapchainKHR>(43);
    VkSemaphore wait = handle<VkSemaphore>(44);
    const std::array<uint64_t, 2> ids{401, 402};
    std::array<uint32_t, 2> images{0, 1};
    std::array<VkPresentIdKHR, 2> nodes{};
    std::array<VkPresentInfoKHR, 2> infos{};
    for (size_t i = 0; i < ids.size(); ++i) {
        nodes[i] = VkPresentIdKHR{.sType = VK_STRUCTURE_TYPE_PRESENT_ID_KHR,
            .swapchainCount = 1, .pPresentIds = &ids[i]};
        infos[i] = VkPresentInfoKHR{.sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR, .pNext = &nodes[i],
            .waitSemaphoreCount = 1, .pWaitSemaphores = &wait,
            .swapchainCount = 1, .pSwapchains = &swapchain, .pImageIndices = &images[i]};
    }
    DeferredPresent worker(queue, present, device);
    clearPresentLog();
    lowerResult = VK_SUCCESS;
    const auto due = DeferredPresent::Clock::now() + 150ms;
    expect(worker.beginBatch(1, {.overlap = true}) && worker.enqueue(infos[0], due),
        "first identified batch rejected");
    worker.closeBatch();
    expect(worker.beginBatch(1, {.overlap = true}) && worker.enqueue(infos[1], due),
        "overlapping identified batch rejected");
    worker.closeBatch();
    expect(worker.retainable() && presentedIds().empty(), "overlapping identified batches presented before a join");

    std::atomic_int driverCalls{};
    const auto driver = [&driverCalls](uint64_t, uint64_t) { ++driverCalls; return VK_SUCCESS; };
    expect(DeferredPresent::waitForPresent(device, swapchain, ids[1], 0, driver) == VK_TIMEOUT && driverCalls == 0,
        "a poll for an undelivered record reached the driver");
    expect(DeferredPresent::waitForPresent(device, swapchain, 999, 0, driver) == VK_SUCCESS && driverCalls == 1,
        "an ID no record names did not go straight to the driver");

    // The newer wait starts first; each returns only after its own real.
    VkResult newer = VK_ERROR_UNKNOWN, older = VK_ERROR_UNKNOWN;
    std::thread newerWaiter([&] {
        newer = DeferredPresent::waitForPresent(device, swapchain, ids[1], UINT64_MAX, awaitedPresent(ids[1]));
    });
    std::thread olderWaiter([&] {
        older = DeferredPresent::waitForPresent(device, swapchain, ids[0], UINT64_MAX, awaitedPresent(ids[0]));
    });
    const auto first = worker.finish(UINT64_MAX);
    const auto second = worker.finish(UINT64_MAX);
    newerWaiter.join();
    olderWaiter.join();
    expect(older == VK_SUCCESS && newer == VK_SUCCESS,
        "a joined wait returned before its own real was presented");
    expect(presentedIds() == std::vector<uint64_t>{ids[0], ids[1]},
        "overlapping identified batches were presented out of order");
    expect(first.has_value() && first->count == 1 && second.has_value() && second->count == 1,
        "overlapping identified batches did not complete");
}

// Three overlapping identified batches. Joining the oldest leaves the two newer records
// undelivered, so their waits block until a later join presents them. Each wait joins its
// own record, and the newest record keeps the completion pacing. Once the list is full, a
// later identified batch drops the oldest submitted record, and that ID then goes to the driver.
void threeIdentifiedBatchesJoinInAnyOrder() {
    auto queue = std::make_shared<DeferredPresentQueue>();
    queue->queue = handle<VkQueue>(7);
    const auto device = handle<VkDevice>(42);
    const auto swapchain = handle<VkSwapchainKHR>(43);
    VkSemaphore wait = handle<VkSemaphore>(44);
    const std::array<uint64_t, 3> ids{411, 412, 413};
    std::array<uint32_t, 3> images{0, 1, 2};
    std::array<VkPresentIdKHR, 3> nodes{};
    std::array<VkPresentInfoKHR, 3> infos{};
    for (size_t i = 0; i < ids.size(); ++i) {
        nodes[i] = VkPresentIdKHR{.sType = VK_STRUCTURE_TYPE_PRESENT_ID_KHR,
            .swapchainCount = 1, .pPresentIds = &ids[i]};
        infos[i] = VkPresentInfoKHR{.sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR, .pNext = &nodes[i],
            .waitSemaphoreCount = 1, .pWaitSemaphores = &wait,
            .swapchainCount = 1, .pSwapchains = &swapchain, .pImageIndices = &images[i]};
    }
    DeferredPresent worker(queue, present, device);
    clearPresentLog();
    lowerResult = VK_SUCCESS;
    auto due = DeferredPresent::Clock::now() + 150ms;
    for (const auto& info : infos) {
        expect(worker.beginBatch(1, {.overlap = true}) && worker.enqueue(info, due),
            "overlapping identified batch rejected");
        due += 150ms;
        worker.closeBatch();
    }
    expect(!worker.beginBatch(1, {.overlap = true}),
        "a fourth batch was admitted beside three pending batches");

    // Retaining the newest two joins only the oldest batch.
    VkResult oldest = VK_ERROR_UNKNOWN;
    std::thread oldestWaiter([&] {
        oldest = DeferredPresent::waitForPresent(device, swapchain, ids[0], UINT64_MAX, awaitedPresent(ids[0]));
    });
    const auto joinedOldest = worker.finish(UINT64_MAX, true);
    oldestWaiter.join();
    expect(joinedOldest.has_value() && joinedOldest->count == 1 && joinedOldest->calls[0].imageIndex == 0,
        "retained join did not complete the oldest batch");
    expect(oldest == VK_SUCCESS, "the oldest wait did not return its own presentation");
    expect(presentedIds() == std::vector<uint64_t>{ids[0]}, "retained join presented a newer batch");
    // The oldest record is not the newest, so its wait leaves completion pacing alone.
    expect(worker.takeCompletionPacingWait().finished == DeferredPresent::Clock::time_point{},
        "a wait on an older record set the newest record's completion pacing");
    expect(DeferredPresent::waitForPresent(device, swapchain, ids[2], 0, [](uint64_t, uint64_t) { return VK_SUCCESS; }) == VK_TIMEOUT,
        "a poll for the newest undelivered record reached the driver");
    expect(DeferredPresent::waitForPresent(device, swapchain, ids[0], 0, [](uint64_t, uint64_t) { return VK_SUCCESS; }) == VK_SUCCESS,
        "a poll for the joined record did not reach the driver");

    // The two newer waits block until their joins; presentation then keeps batch order.
    VkResult middle = VK_ERROR_UNKNOWN, newest = VK_ERROR_UNKNOWN;
    std::thread middleWaiter([&] {
        middle = DeferredPresent::waitForPresent(device, swapchain, ids[1], UINT64_MAX, awaitedPresent(ids[1]));
    });
    std::thread newestWaiter([&] {
        newest = DeferredPresent::waitForPresent(device, swapchain, ids[2], UINT64_MAX, awaitedPresent(ids[2]));
    });
    std::this_thread::sleep_for(10ms);
    expect(presentedIds() == std::vector<uint64_t>{ids[0]}, "a blocked wait presented a batch");
    const auto joinedMiddle = worker.finish(UINT64_MAX);
    const auto joinedNewest = worker.finish(UINT64_MAX);
    middleWaiter.join();
    newestWaiter.join();
    expect(middle == VK_SUCCESS && newest == VK_SUCCESS,
        "a joined wait returned before its own real was presented");
    expect(presentedIds() == std::vector<uint64_t>{ids[0], ids[1], ids[2]},
        "three overlapping identified batches were presented out of order");
    expect(joinedMiddle.has_value() && joinedMiddle->calls[0].imageIndex == 1 &&
            joinedNewest.has_value() && joinedNewest->calls[0].imageIndex == 2,
        "the remaining batches did not complete in order");
    expect(worker.takeCompletionPacingWait().finished != DeferredPresent::Clock::time_point{},
        "the newest record's wait did not set completion pacing");

    // All three are delivered and joined, so a fourth identified batch drops the oldest one.
    const std::array<uint64_t, 1> fourth{414};
    VkPresentIdKHR fourthNode{.sType = VK_STRUCTURE_TYPE_PRESENT_ID_KHR,
        .swapchainCount = 1, .pPresentIds = &fourth[0]};
    VkPresentInfoKHR fourthInfo{.sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR, .pNext = &fourthNode,
        .waitSemaphoreCount = 1, .pWaitSemaphores = &wait,
        .swapchainCount = 1, .pSwapchains = &swapchain, .pImageIndices = &images[0]};
    expect(worker.beginBatch(1, {.overlap = true}) && worker.enqueue(fourthInfo, DeferredPresent::Clock::now()),
        "an identified batch was refused after the earlier records were delivered");
    worker.closeBatch();
    expect(DeferredPresent::waitForPresent(device, swapchain, ids[0], 0, [](uint64_t, uint64_t) { return VK_SUCCESS; }) == VK_SUCCESS,
        "a dropped record did not go straight to the driver");
    expect(worker.finish(UINT64_MAX).has_value(), "the later identified batch did not complete");
}

// The timing request of a VKD3D-Proton present is copied at admission and rebuilt on the real.
void timingRequestIsCopiedAndRebuilt() {
#if defined(VK_EXT_present_timing)
    auto queue = std::make_shared<DeferredPresentQueue>();
    queue->queue = handle<VkQueue>(7);
    const auto device = handle<VkDevice>(42);
    const auto swapchain = handle<VkSwapchainKHR>(43);
    VkSemaphore wait = handle<VkSemaphore>(44);
    uint32_t image = 0;
    uint64_t id = 421;
    VkPresentIdKHR ids{.sType = VK_STRUCTURE_TYPE_PRESENT_ID_KHR, .swapchainCount = 1, .pPresentIds = &id};
    VkPresentTimingInfoEXT timing{.sType = VK_STRUCTURE_TYPE_PRESENT_TIMING_INFO_EXT, .targetTime = 12345};
    VkPresentTimingsInfoEXT timings{.sType = VK_STRUCTURE_TYPE_PRESENT_TIMINGS_INFO_EXT,
        .pNext = &ids, .swapchainCount = 1, .pTimingInfos = &timing};
    VkPresentInfoKHR info{.sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR, .pNext = &timings,
        .waitSemaphoreCount = 1, .pWaitSemaphores = &wait,
        .swapchainCount = 1, .pSwapchains = &swapchain, .pImageIndices = &image};
    expect(DeferredPresent::supportsChain(&timings), "a VKD3D-Proton timing request was not accepted");

    // An inner pNext of its own, or a second swapchain, keeps the present synchronous.
    VkPresentTimingInfoEXT chained = timing;
    chained.pNext = &ids;
    VkPresentTimingsInfoEXT chainedTimings = timings;
    chainedTimings.pTimingInfos = &chained;
    expect(!DeferredPresent::supportsChain(&chainedTimings), "a timing info with its own pNext was accepted");
    VkPresentTimingsInfoEXT twoSwapchains = timings;
    twoSwapchains.swapchainCount = 2;
    expect(!DeferredPresent::supportsChain(&twoSwapchains), "a timing request for two swapchains was accepted");

    DeferredPresent worker(queue, present, device);
    clearPresentLog();
    lowerResult = VK_SUCCESS;
    expect(worker.beginBatch(1) && worker.enqueue(info, DeferredPresent::Clock::now() + 20ms),
        "a timing request was not admitted to the worker");
    // The worker keeps its own copy: the application's struct may change after admission.
    timing.targetTime = 999;
    worker.closeBatch();
    expect(worker.finish(UINT64_MAX).has_value(), "the timed batch did not complete");
    expect(observedTimingNodes == 1 && observedTargetTime == 12345,
        "the real present did not carry the copied timing request");
#endif
}

// A VKD3D-Proton chain of six known nodes, each kind once, is still admitted; a seventh is not.
void sixKnownNodesAreAccepted() {
#if defined(VK_EXT_present_timing) && defined(VK_KHR_present_id2) && defined(VK_NV_present_metering)
    uint64_t id = 431, id2 = 432;
    VkFence fenceHandle = handle<VkFence>(0x51);
    VkPresentModeKHR modeValue = VK_PRESENT_MODE_FIFO_KHR;
    VkPresentTimingInfoEXT timing{.sType = VK_STRUCTURE_TYPE_PRESENT_TIMING_INFO_EXT};
    VkPresentTimingsInfoEXT timings{.sType = VK_STRUCTURE_TYPE_PRESENT_TIMINGS_INFO_EXT,
        .swapchainCount = 1, .pTimingInfos = &timing};
    VkSwapchainPresentModeInfoEXT mode{.sType = VK_STRUCTURE_TYPE_SWAPCHAIN_PRESENT_MODE_INFO_EXT,
        .swapchainCount = 1, .pPresentModes = &modeValue};
    VkPresentId2KHR ids2{.sType = VK_STRUCTURE_TYPE_PRESENT_ID_2_KHR, .swapchainCount = 1, .pPresentIds = &id2};
    VkPresentIdKHR ids{.sType = VK_STRUCTURE_TYPE_PRESENT_ID_KHR, .swapchainCount = 1, .pPresentIds = &id};
    VkSwapchainPresentFenceInfoEXT fences{.sType = VK_STRUCTURE_TYPE_SWAPCHAIN_PRESENT_FENCE_INFO_EXT,
        .swapchainCount = 1, .pFences = &fenceHandle};
    VkSetPresentConfigNV metering{.sType = VK_STRUCTURE_TYPE_SET_PRESENT_CONFIG_NV, .numFramesPerBatch = 2};
    timings.pNext = &mode;
    mode.pNext = &ids2;
    ids2.pNext = &ids;
    ids.pNext = &fences;
    fences.pNext = &metering;
    expect(DeferredPresent::supportsChain(&timings), "six known present nodes were not accepted");
    // A seventh node, here a repeated fence, is beyond the bound.
    VkSwapchainPresentFenceInfoEXT extra = fences;
    extra.pNext = nullptr;
    metering.pNext = &extra;
    expect(!DeferredPresent::supportsChain(&timings), "a seventh present node was accepted");
#endif
}

void crossBatchChaining() {
    auto queue = std::make_shared<DeferredPresentQueue>();
    queue->queue = handle<VkQueue>(7);
    VkSwapchainKHR swapchain = handle<VkSwapchainKHR>(11);
    VkSemaphore wait = handle<VkSemaphore>(12);
    uint32_t image = 0;
    VkPresentInfoKHR info{.sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR,
        .waitSemaphoreCount = 1, .pWaitSemaphores = &wait,
        .swapchainCount = 1, .pSwapchains = &swapchain, .pImageIndices = &image};
    DeferredPresent worker(queue, timedPresent);
    expect(worker.beginBatch(1), "chaining predecessor rejected");
    expect(worker.enqueue(info, DeferredPresent::Clock::now()), "chaining predecessor output rejected");
    worker.closeBatch();
    const auto predecessor = worker.finish(UINT64_MAX);
    expect(predecessor.has_value() && predecessor->count == 1, "chaining predecessor did not complete");
    // Overlap chains from the planned slot. A late first wake must not
    // shift the phase or make the test depend on sub-millisecond wake jitter.
    const auto previousScheduled = predecessor->calls[0].scheduled;
    expect(worker.beginBatch(1, {.overlap = true, .outputInterval = 8ms}), "chained successor rejected");
    expect(worker.enqueue(info, previousScheduled + 1ms), "chained successor output rejected");
    worker.closeBatch();
    const auto successor = worker.finish(UINT64_MAX);
    expect(successor.has_value() && successor->count == 1 &&
            successor->calls[0].started >= previousScheduled + 7500us,
        "successor output ignored the previous batch's planned spacing");
}
void overlappedChainShiftsLaterOutputs() {
    auto queue = std::make_shared<DeferredPresentQueue>();
    queue->queue = handle<VkQueue>(7);
    VkSwapchainKHR swapchain = handle<VkSwapchainKHR>(11);
    VkSemaphore wait = handle<VkSemaphore>(12);
    uint32_t image = 0;
    VkPresentInfoKHR info{.sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR,
        .waitSemaphoreCount = 1, .pWaitSemaphores = &wait,
        .swapchainCount = 1, .pSwapchains = &swapchain, .pImageIndices = &image};
    DeferredPresent worker(queue, timedPresent);
    const auto interval = 8000us;
    const auto chained = interval - interval / 16;
    const auto tolerance = 500us;
    expect(worker.beginBatch(1), "shift predecessor rejected");
    expect(worker.enqueue(info, DeferredPresent::Clock::now()), "shift predecessor output rejected");
    worker.closeBatch();
    const auto predecessor = worker.finish(UINT64_MAX);
    expect(predecessor && predecessor->count == 1, "shift predecessor did not complete");
    const auto predecessorScheduled = predecessor->calls[0].scheduled;
    // The first output is requested 6.5 ms after the predecessor's slot, so the
    // cross-batch chain pushes it by 1 ms. The second output keeps its 4 ms spacing.
    const auto first = predecessorScheduled + 6500us;
    expect(worker.beginBatch(2, {.overlap = true, .outputInterval = interval}), "shifted successor rejected");
    expect(worker.enqueue(info, first), "shifted first output rejected");
    image = 1;
    expect(worker.enqueue(info, first + 4ms), "shifted second output rejected");
    worker.closeBatch();
    const auto successor = worker.finish(UINT64_MAX);
    expect(successor && successor->count == 2, "shifted successor did not complete");
    const auto& head = successor->calls[0];
    const auto& tail = successor->calls[1];
    expect(head.scheduled >= first + 1ms && head.scheduled <= predecessorScheduled + chained + tolerance,
        "cross-batch chain did not push the first output within its planned slot");
    const auto requestedTail = head.scheduled + 4ms;
    const auto error = tail.scheduled > requestedTail ? tail.scheduled - requestedTail : requestedTail - tail.scheduled;
    expect(error <= tolerance, "chained first output changed the second output's requested spacing");
}
namespace {
struct CopySubmit {
    uint32_t count{};
    VkCommandBuffer command{};
    uint32_t waits{};
    std::array<VkSemaphore, 3> waitSemaphores{};
    uint32_t signals{};
    std::array<VkSemaphore, 3> signalSemaphores{};
    VkFence fence{};
};
std::vector<CopySubmit> copySubmits;
std::vector<std::pair<uint32_t, VkSemaphore>> copyPresents;
std::mutex copyObservationMutex;
std::condition_variable copyObservationChanged;
bool copyPresented{};
VkResult copyAcquireResult{VK_SUCCESS};
uint32_t copyAcquireImage{2};
unsigned copyAcquireCalls{};
uint64_t copyAcquireTimeout{};
VkSemaphore copyAcquireSemaphore{};
// TF2: the next copyAcquireBusyCalls attempts return VK_NOT_READY whatever copyAcquireResult says (no lower image yet).
unsigned copyAcquireBusyCalls{};
VkResult VKAPI_CALL copyAcquire(VkDevice device, VkSwapchainKHR swapchain, uint64_t timeout,
        VkSemaphore semaphore, VkFence fence, uint32_t* image) {
    expect(device == handle<VkDevice>(51) && swapchain == handle<VkSwapchainKHR>(11) && fence == VK_NULL_HANDLE,
        "generated acquire borrowed the wrong device, swapchain or fence");
    ++copyAcquireCalls;
    copyAcquireTimeout = timeout;
    copyAcquireSemaphore = semaphore;
    if (copyAcquireBusyCalls) {
        --copyAcquireBusyCalls;
        return VK_NOT_READY;
    }
    if (copyAcquireResult == VK_SUCCESS) *image = copyAcquireImage;
    return copyAcquireResult;
}
VkResult VKAPI_CALL copySubmit(VkQueue queue, uint32_t count, const VkSubmitInfo* info, VkFence fence) {
    expect(count == 1 && queue == handle<VkQueue>(7) && info->sType == VK_STRUCTURE_TYPE_SUBMIT_INFO &&
        !info->pNext, "generated submit used the wrong queue or submit shape");
    CopySubmit record{};
    record.count = info->commandBufferCount;
    record.command = info->commandBufferCount ? info->pCommandBuffers[0] : VK_NULL_HANDLE;
    record.waits = info->waitSemaphoreCount;
    for (uint32_t i = 0; i < info->waitSemaphoreCount; ++i)
        record.waitSemaphores.at(i) = info->pWaitSemaphores[i];
    record.signals = info->signalSemaphoreCount;
    for (uint32_t i = 0; i < info->signalSemaphoreCount; ++i)
        record.signalSemaphores.at(i) = info->pSignalSemaphores[i];
    record.fence = fence;
    copySubmits.push_back(record);
    return VK_SUCCESS;
}
VkResult VKAPI_CALL recordingPresent(VkQueue, const VkPresentInfoKHR* info) {
    copyPresents.emplace_back(info->pImageIndices[0], info->pWaitSemaphores[0]);
    {
        const std::lock_guard lock(copyObservationMutex);
        copyPresented = true;
    }
    copyObservationChanged.notify_one();
    return VK_SUCCESS;
}
DeferredPresent::GeneratedCopy generatedCopy() {
    DeferredPresent::GeneratedCopy copy{
        .device = handle<VkDevice>(51), .acquire = copyAcquire, .submit = copySubmit,
        .acquireSemaphore = handle<VkSemaphore>(61), .staged = handle<VkSemaphore>(62),
        .continuation = handle<VkSemaphore>(63), .fence = handle<VkFence>(64), .imageCount = 3,
        .giveUp = 2ms,
    };
    for (uint32_t k = 0; k < copy.imageCount; ++k) {
        copy.copies.at(k) = handle<VkCommandBuffer>(80 + k);
        copy.presentWaits.at(k) = handle<VkSemaphore>(70 + k);
    }
    return copy;
}
VkResult VKAPI_CALL meteringPresent(VkQueue queue, const VkPresentInfoKHR* info) {
#if defined(VK_NV_present_metering)
    if (*info->pImageIndices == 2) {
        auto* meter = const_cast<VkSetPresentConfigNV*>(static_cast<const VkSetPresentConfigNV*>(info->pNext));
        expect(meter && meter->sType == VK_STRUCTURE_TYPE_SET_PRESENT_CONFIG_NV &&
            meter->numFramesPerBatch == 2, "missing two-frame metering request");
        const auto* mode = static_cast<const VkSwapchainPresentModeInfoEXT*>(meter->pNext);
        expect(mode && mode->sType == VK_STRUCTURE_TYPE_SWAPCHAIN_PRESENT_MODE_INFO_EXT &&
            *mode->pPresentModes == VK_PRESENT_MODE_IMMEDIATE_KHR && !mode->pNext,
            "metering changed generated mode metadata");
        meter->presentConfigFeedback = 73;
    } else {
        expect(!info->pNext, "real output started another metered pair");
    }
#endif
    return recordingPresent(queue, info);
}
void meteringRespectsCaller() {
#if defined(VK_NV_present_metering)
    VkSetPresentConfigNV appMeter{.sType = VK_STRUCTURE_TYPE_SET_PRESENT_CONFIG_NV, .numFramesPerBatch = 2};
    expect(DeferredPresent::canMeterPair(nullptr) && !DeferredPresent::canMeterPair(&appMeter),
        "metering experiment would override application metering");
#if defined(VK_EXT_present_timing)
    VkPresentTimingInfoEXT target{.sType = VK_STRUCTURE_TYPE_PRESENT_TIMING_INFO_EXT};
    VkPresentTimingsInfoEXT timings{.sType = VK_STRUCTURE_TYPE_PRESENT_TIMINGS_INFO_EXT,
        .swapchainCount = 1, .pTimingInfos = &target};
    expect(DeferredPresent::canMeterPair(&timings), "feedback-only request suppressed metering");
    target.targetTime = 100;
    expect(!DeferredPresent::canMeterPair(&timings), "explicit timing target did not suppress metering");
#endif
#endif
}
void generatedCopyPresentsAcquiredImage(bool metered = false) {
    auto queue = std::make_shared<DeferredPresentQueue>();
    queue->queue = handle<VkQueue>(7);
    DeferredPresent worker(queue, metered ? meteringPresent : recordingPresent);
    copySubmits.clear(); copyPresents.clear(); copyAcquireCalls = 0; copyAcquireResult = VK_SUCCESS;
    const auto swapchain = handle<VkSwapchainKHR>(11);
    const auto realWait = handle<VkSemaphore>(12);
    uint32_t realImage = 4;
    const VkPresentInfoKHR realInfo{.sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR,
        .waitSemaphoreCount = 1, .pWaitSemaphores = &realWait,
        .swapchainCount = 1, .pSwapchains = &swapchain, .pImageIndices = &realImage};
    auto copy = generatedCopy();
    if (metered) copy.metering = DeferredPresent::GeneratedCopy::Metering::CpuPaced;
    const VkPresentModeKHR immediate = VK_PRESENT_MODE_IMMEDIATE_KHR;
    const VkSwapchainPresentModeInfoEXT mode{.sType = VK_STRUCTURE_TYPE_SWAPCHAIN_PRESENT_MODE_INFO_EXT,
        .swapchainCount = 1, .pPresentModes = &immediate};
    const auto deadline = DeferredPresent::Clock::now();
    expect(worker.beginBatch(2), "generated copy batch rejected");
    expect(worker.enqueueGeneratedCopy(swapchain, metered ? &mode : nullptr, deadline, copy), "generated copy rejected by an open batch");
    expect(worker.enqueue(realInfo, deadline + 1ms), "real output rejected after generated copy");
    worker.closeBatch();
    const auto completion = worker.finish(UINT64_MAX);
    expect(completion && completion->count == 2 && completion->result == VK_SUCCESS &&
        !completion->calls[0].skipped && !completion->calls[1].skipped,
        "generated copy was skipped or changed the batch result");
    expect(completion->calls[0].meteringFrames == (metered ? 2 : 0) &&
        completion->calls[0].meteringFeedback == (metered ? 73u : 0u) && !completion->calls[1].meteringFrames &&
        completion->calls[1].scheduled >= deadline + 1ms && completion->calls[1].started >= completion->calls[1].scheduled,
        "metering moved the real deadline or lost the driver's feedback");
    expect(copyAcquireCalls == 1 && copyAcquireTimeout == 0 && copyAcquireSemaphore == handle<VkSemaphore>(61),
        "generated image acquisition blocked or used the wrong semaphore");
    expect(copySubmits.size() == 1, "generated copy was not submitted exactly once");
    const auto& submit = copySubmits.front();
    expect(submit.count == 1 && submit.command == handle<VkCommandBuffer>(82) && submit.fence == handle<VkFence>(64) &&
        submit.waits == 2 && submit.waitSemaphores[0] == handle<VkSemaphore>(61) &&
        submit.waitSemaphores[1] == handle<VkSemaphore>(62) &&
        submit.signals == 2 && submit.signalSemaphores[0] == handle<VkSemaphore>(72) &&
        submit.signalSemaphores[1] == handle<VkSemaphore>(63),
        "generated copy did not wait and signal the pre-recorded image contract");
    expect(copyPresents.size() == 2 && copyPresents[0] == std::pair{2u, handle<VkSemaphore>(72)} &&
        copyPresents[1] == std::pair{4u, realWait},
        "worker did not present the copied image before the real output");
}
void generatedCopySkipsWithoutImage() {
    auto queue = std::make_shared<DeferredPresentQueue>();
    queue->queue = handle<VkQueue>(7);
    DeferredPresent worker(queue, meteringPresent);
    copySubmits.clear(); copyPresents.clear(); copyAcquireCalls = 0; copyAcquireResult = VK_NOT_READY;
    const auto swapchain = handle<VkSwapchainKHR>(11);
    const auto realWait = handle<VkSemaphore>(12);
    uint32_t realImage = 4;
    const VkPresentInfoKHR realInfo{.sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR,
        .waitSemaphoreCount = 1, .pWaitSemaphores = &realWait,
        .swapchainCount = 1, .pSwapchains = &swapchain, .pImageIndices = &realImage};
    auto copy = generatedCopy();
    copy.metering = DeferredPresent::GeneratedCopy::Metering::DriverPaced;
    const auto deadline = DeferredPresent::Clock::now();
    expect(worker.beginBatch(2), "skipped generated copy batch rejected");
    expect(worker.enqueueGeneratedCopy(swapchain, nullptr, deadline, copy), "skipped generated copy rejected");
    expect(worker.enqueue(realInfo, deadline + 1ms), "real output rejected after skipped generated copy");
    worker.closeBatch();
    const auto completion = worker.finish(UINT64_MAX);
    expect(completion && completion->count == 2 && completion->result == VK_SUCCESS &&
        completion->calls[0].skipped && completion->calls[0].result == VK_SUCCESS && !completion->calls[1].skipped,
        "unavailable generated image was not a successful skip ahead of the real output");
    expect(!completion->calls[0].meteringFrames && !completion->calls[1].meteringFrames &&
        !completion->calls[1].meteringNoWait && completion->calls[1].scheduled >= deadline + 1ms,
        "skipped generated output reported metering");
    expect(copyAcquireCalls >= 1 && copyAcquireTimeout == 0, "unavailable generated image was polled with a blocking timeout");
    expect(copySubmits.size() == 1, "skip did not signal exactly once");
    const auto& submit = copySubmits.front();
    expect(submit.count == 0 && submit.waits == 1 && submit.waitSemaphores[0] == handle<VkSemaphore>(62) &&
        submit.signals == 1 && submit.signalSemaphores[0] == handle<VkSemaphore>(63) &&
        submit.fence == handle<VkFence>(64),
        "skip did not wait the staged copy and signal the continuation and fence");
    expect(copyPresents.size() == 1 && copyPresents[0] == std::pair{4u, realWait},
        "skipped generated image was presented or the real output was lost");
    copyAcquireResult = VK_SUCCESS;
}
void generatedCopySkipsOutOfRangeImage() {
    auto queue = std::make_shared<DeferredPresentQueue>();
    queue->queue = handle<VkQueue>(7);
    DeferredPresent worker(queue, recordingPresent);
    copySubmits.clear(); copyPresents.clear(); copyAcquireCalls = 0;
    copyAcquireResult = VK_SUCCESS; copyAcquireImage = 3;
    const auto swapchain = handle<VkSwapchainKHR>(11);
    const auto realWait = handle<VkSemaphore>(12);
    uint32_t realImage = 4;
    const VkPresentInfoKHR realInfo{.sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR,
        .waitSemaphoreCount = 1, .pWaitSemaphores = &realWait,
        .swapchainCount = 1, .pSwapchains = &swapchain, .pImageIndices = &realImage};
    const auto copy = generatedCopy();
    const auto deadline = DeferredPresent::Clock::now();
    expect(worker.beginBatch(2), "out-of-range generated batch rejected");
    expect(worker.enqueueGeneratedCopy(swapchain, nullptr, deadline, copy), "out-of-range generated copy rejected");
    expect(worker.enqueue(realInfo, deadline + 1ms), "real output rejected after out-of-range generated copy");
    worker.closeBatch();
    const auto completion = worker.finish(UINT64_MAX);
    expect(completion && completion->count == 2 && completion->calls[0].skipped &&
        completion->calls[0].result == VK_ERROR_UNKNOWN && !completion->calls[1].skipped,
        "out-of-range acquired image was not reported as a skipped error ahead of the real output");
    expect(copyAcquireCalls == 1 && copyAcquireSemaphore == handle<VkSemaphore>(61),
        "out-of-range image was acquired with the wrong semaphore");
    expect(copySubmits.size() == 1, "acquired out-of-range image was not signalled exactly once");
    const auto& submit = copySubmits.front();
    expect(submit.count == 0 && submit.waits == 2 && submit.waitSemaphores[0] == handle<VkSemaphore>(61) &&
        submit.waitSemaphores[1] == handle<VkSemaphore>(62) && submit.signals == 1 &&
        submit.signalSemaphores[0] == handle<VkSemaphore>(63) && submit.fence == handle<VkFence>(64),
        "out-of-range skip did not wait the acquire and staged copy before signalling the continuation");
    expect(copyPresents.size() == 1 && copyPresents[0] == std::pair{4u, realWait},
        "out-of-range generated image was presented or the real output was lost");
    copyAcquireImage = 2;
}
void generatedCopyNeedsOpenBatch() {
    auto queue = std::make_shared<DeferredPresentQueue>();
    queue->queue = handle<VkQueue>(7);
    DeferredPresent worker(queue, recordingPresent);
    const auto swapchain = handle<VkSwapchainKHR>(11);
    const auto copy = generatedCopy();
    expect(!worker.enqueueGeneratedCopy(swapchain, nullptr, DeferredPresent::Clock::now(), copy),
        "generated copy admitted without an open batch");
    auto invalid = copy;
    invalid.imageCount = DeferredPresent::maxCopyImages + 1;
    expect(worker.beginBatch(1) && !worker.enqueueGeneratedCopy(swapchain, nullptr, DeferredPresent::Clock::now(), invalid),
        "generated copy with an unsupported image count was admitted");
    invalid = copy;
    invalid.staged = VK_NULL_HANDLE;
    expect(!worker.enqueueGeneratedCopy(swapchain, nullptr, DeferredPresent::Clock::now(), invalid),
        "generated copy without a staged signal was admitted");
    worker.closeBatch();
    expect(worker.finish(UINT64_MAX).has_value(), "refused generated copy left its batch open");
}
VkResult VKAPI_CALL checkChainPresent(VkQueue queue, const VkPresentInfoKHR* info) {
    expect(queue == handle<VkQueue>(7), "chained output used the wrong presentation queue");
    return recordingPresent(queue, info);
}

// W1: a second generated copy of a batch with `preceding` waits the first copy's signal once,
// between its acquire and its staged signal, and both copies keep their order. The first copy
// has no fence, as every copy but the last of a batch.
void generatedCopyChainWaitsPreceding(bool compute) {
    auto queue = std::make_shared<DeferredPresentQueue>();
    // copySubmit and checkChainPresent both require queue 7. Make the graphics
    // queue distinct on the compute route to catch a fallback on either pass.
    queue->queue = handle<VkQueue>(compute ? 8 : 7);
    if (compute) queue->realCopyQueue = handle<VkQueue>(7);
    DeferredPresent worker(queue, checkChainPresent, VK_NULL_HANDLE, nullptr, {}, queue->realCopyQueue);
    copySubmits.clear(); copyPresents.clear(); copyAcquireCalls = 0; copyAcquireResult = VK_SUCCESS;
    copyAcquireImage = 2;
    const auto swapchain = handle<VkSwapchainKHR>(11);
    const auto realWait = handle<VkSemaphore>(12);
    uint32_t realImage = 4;
    const VkPresentInfoKHR realInfo{.sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR,
        .waitSemaphoreCount = 1, .pWaitSemaphores = &realWait,
        .swapchainCount = 1, .pSwapchains = &swapchain, .pImageIndices = &realImage};
    auto head = generatedCopy();
    head.continuation = handle<VkSemaphore>(65);
    head.fence = VK_NULL_HANDLE;
    auto tail = generatedCopy();
    head.computeTransfer = compute;
    tail.computeTransfer = compute;
    tail.acquireSemaphore = handle<VkSemaphore>(66);
    tail.staged = handle<VkSemaphore>(67);
    tail.preceding = handle<VkSemaphore>(65);
    for (uint32_t k = 0; k < tail.imageCount; ++k) {
        tail.copies.at(k) = handle<VkCommandBuffer>(84 + k);
        tail.presentWaits.at(k) = handle<VkSemaphore>(74 + k);
    }
    const auto deadline = DeferredPresent::Clock::now();
    expect(worker.beginBatch(3), "generated chain batch rejected");
    expect(worker.enqueueGeneratedCopy(swapchain, nullptr, deadline, head),
        "first generated copy of a chain with no fence was rejected");
    expect(worker.enqueueGeneratedCopy(swapchain, nullptr, deadline + 1ms, tail),
        "chained generated copy with a preceding signal was rejected");
    expect(worker.enqueue(realInfo, deadline + 2ms), "real output rejected after the chain");
    worker.closeBatch();
    const auto completion = worker.finish(UINT64_MAX);
    expect(completion && completion->count == 3 && completion->result == VK_SUCCESS &&
        !completion->calls[0].skipped && !completion->calls[1].skipped && !completion->calls[2].skipped,
        "chained generated copies were skipped or changed the batch result");
    expect(copySubmits.size() == 2, "chained generated copies were not submitted exactly once each");
    const auto& first = copySubmits.front();
    expect(first.count == 1 && first.command == handle<VkCommandBuffer>(82) && first.fence == VK_NULL_HANDLE &&
        first.waits == 2 && first.waitSemaphores[0] == handle<VkSemaphore>(61) &&
        first.waitSemaphores[1] == handle<VkSemaphore>(62) &&
        first.signals == 2 && first.signalSemaphores[0] == handle<VkSemaphore>(72) &&
        first.signalSemaphores[1] == handle<VkSemaphore>(65),
        "first chain copy did not wait acquire and staged, or signal present wait and its copied signal");
    const auto& second = copySubmits.back();
    expect(second.count == 1 && second.command == handle<VkCommandBuffer>(86) && second.fence == handle<VkFence>(64) &&
        second.waits == 3 && second.waitSemaphores[0] == handle<VkSemaphore>(66) &&
        second.waitSemaphores[1] == handle<VkSemaphore>(65) && second.waitSemaphores[2] == handle<VkSemaphore>(67) &&
        second.signals == 2 && second.signalSemaphores[0] == handle<VkSemaphore>(76) &&
        second.signalSemaphores[1] == handle<VkSemaphore>(63),
        "chained copy did not wait acquire, preceding and staged in order, or signal present wait then continuation");
    expect(copyPresents.size() == 3 && copyPresents[0] == std::pair{2u, handle<VkSemaphore>(72)} &&
        copyPresents[1] == std::pair{2u, handle<VkSemaphore>(76)} && copyPresents[2] == std::pair{4u, realWait},
        "chain did not present its copies in order before the real output");
}
// W1: a skipped chain copy waits its preceding signal and then its staged copy, and signals only
// its continuation. The head skip has no fence.
void generatedCopyChainSkipWaitsPreceding() {
    auto queue = std::make_shared<DeferredPresentQueue>();
    queue->queue = handle<VkQueue>(7);
    DeferredPresent worker(queue, recordingPresent);
    copySubmits.clear(); copyPresents.clear(); copyAcquireCalls = 0; copyAcquireResult = VK_NOT_READY;
    copyAcquireImage = 2;
    const auto swapchain = handle<VkSwapchainKHR>(11);
    const auto realWait = handle<VkSemaphore>(12);
    uint32_t realImage = 4;
    const VkPresentInfoKHR realInfo{.sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR,
        .waitSemaphoreCount = 1, .pWaitSemaphores = &realWait,
        .swapchainCount = 1, .pSwapchains = &swapchain, .pImageIndices = &realImage};
    auto head = generatedCopy();
    head.continuation = handle<VkSemaphore>(65);
    head.fence = VK_NULL_HANDLE;
    auto tail = generatedCopy();
    tail.acquireSemaphore = handle<VkSemaphore>(66);
    tail.staged = handle<VkSemaphore>(67);
    tail.preceding = handle<VkSemaphore>(65);
    const auto deadline = DeferredPresent::Clock::now();
    expect(worker.beginBatch(3), "skipped generated chain batch rejected");
    expect(worker.enqueueGeneratedCopy(swapchain, nullptr, deadline, head), "skipped chain head rejected");
    expect(worker.enqueueGeneratedCopy(swapchain, nullptr, deadline + 1ms, tail), "skipped chain tail rejected");
    expect(worker.enqueue(realInfo, deadline + 2ms), "real output rejected after the skipped chain");
    worker.closeBatch();
    const auto completion = worker.finish(UINT64_MAX);
    expect(completion && completion->count == 3 && completion->result == VK_SUCCESS &&
        completion->calls[0].skipped && completion->calls[1].skipped && !completion->calls[2].skipped,
        "skipped chain did not skip both generated outputs ahead of the real output");
    expect(copySubmits.size() == 2, "skipped chain did not signal each output exactly once");
    const auto& first = copySubmits.front();
    expect(first.count == 0 && first.fence == VK_NULL_HANDLE && first.waits == 1 &&
        first.waitSemaphores[0] == handle<VkSemaphore>(62) && first.signals == 1 &&
        first.signalSemaphores[0] == handle<VkSemaphore>(65),
        "skipped chain head did not wait staged and signal only its continuation");
    const auto& second = copySubmits.back();
    expect(second.count == 0 && second.fence == handle<VkFence>(64) && second.waits == 2 &&
        second.waitSemaphores[0] == handle<VkSemaphore>(65) && second.waitSemaphores[1] == handle<VkSemaphore>(67) &&
        second.signals == 1 && second.signalSemaphores[0] == handle<VkSemaphore>(63),
        "skipped chain tail did not wait preceding and staged, or signal only its continuation");
    expect(copyPresents.size() == 1 && copyPresents[0] == std::pair{4u, realWait},
        "skipped chain presented a generated image or lost the real output");
    copyAcquireResult = VK_SUCCESS;
}
VkResult VKAPI_CALL copyReadinessTimeout(VkDevice, const VkSemaphoreWaitInfo*, uint64_t) {
    return VK_TIMEOUT;
}
// A readiness miss skips the generated output. The batch limit still allows
// an available generated image to present ahead of the real output.
void generatedCopyUnsafeSpacingModes() {
    for (unsigned mode = 0; mode < 2; ++mode) {
        auto queue = std::make_shared<DeferredPresentQueue>();
        queue->queue = handle<VkQueue>(7);
        DeferredPresent worker(queue, recordingPresent);
        copySubmits.clear(); copyPresents.clear(); copyAcquireCalls = 0; copyAcquireResult = VK_SUCCESS;
        const auto swapchain = handle<VkSwapchainKHR>(11);
        const auto realWait = handle<VkSemaphore>(12);
        uint32_t realImage = 4;
        const VkPresentInfoKHR info{.sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR,
            .waitSemaphoreCount = 1, .pWaitSemaphores = &realWait,
            .swapchainCount = 1, .pSwapchains = &swapchain, .pImageIndices = &realImage};
        const auto now = DeferredPresent::Clock::now();
        DeferredPresent::Readiness ready{
            .wait = mode == 0 ? copyReadinessTimeout : nullptr,
            .deadline = now,
            .latestOutput = mode == 1 ? now : DeferredPresent::Clock::time_point::max(),
            .overlap = true, .outputInterval = 10ms,
        };
        expect(worker.beginBatch(2, ready), "pressure copy batch rejected");
        expect(worker.enqueueGeneratedCopy(swapchain, nullptr, now, generatedCopy()) &&
            worker.enqueue(info, now + 10ms), "pressure copy outputs rejected");
        worker.closeBatch();
        const auto completion = worker.finish(UINT64_MAX);
        expect(completion && completion->count == 2 && !completion->calls[1].skipped &&
            completion->calls[0].skipped == (mode == 0),
            "generated output skipped outside the readiness rule, or the real output was lost");
        expect(completion->readinessMiss == (mode == 0), "skip changed the readiness result");
        if (mode == 0) {
            expect(completion->calls[0].skipReason == DeferredPresent::SkipReason::Readiness &&
                copyAcquireCalls == 0 && copySubmits.size() == 1 && copySubmits[0].count == 0 &&
                copySubmits[0].waits == 1 && copySubmits[0].waitSemaphores[0] == handle<VkSemaphore>(62) &&
                copySubmits[0].signals == 1 && copySubmits[0].signalSemaphores[0] == handle<VkSemaphore>(63) &&
                copySubmits[0].fence == handle<VkFence>(64),
                "readiness skip failed to consume staged work and signal continuation/fence exactly once");
            expect(copyPresents.size() == 1 && copyPresents[0].first == 4,
                "readiness skip lost the real image or emitted a generated image");
        } else {
            expect(copyAcquireCalls == 1 && copySubmits.size() == 1 && copySubmits[0].count == 1 &&
                copyPresents.size() == 2 && copyPresents[0].first == 2 && copyPresents[1].first == 4,
                "unskipped generated output was not copied and presented ahead of the real output");
        }
    }
}
void generatedCopyTailSurvivesAJoin() {
    auto queue = std::make_shared<DeferredPresentQueue>();
    queue->queue = handle<VkQueue>(7);
    DeferredPresent worker(queue, recordingPresent);
    copySubmits.clear(); copyPresents.clear(); copyAcquireCalls = 0; copyAcquireResult = VK_SUCCESS;
    { const std::lock_guard lock(copyObservationMutex); copyPresented = false; }
    const auto swapchain = handle<VkSwapchainKHR>(11);
    const auto realWait = handle<VkSemaphore>(12);
    uint32_t realImage = 4;
    const VkPresentInfoKHR info{.sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR,
        .waitSemaphoreCount = 1, .pWaitSemaphores = &realWait,
        .swapchainCount = 1, .pSwapchains = &swapchain, .pImageIndices = &realImage};
    const auto now = DeferredPresent::Clock::now();
    auto copy = generatedCopy();
    copy.giveUp = 1s;
    expect(worker.beginBatch(2, {.latestOutput = now + 100ms, .overlap = true, .outputInterval = 30ms}), "paced copy batch rejected");
    expect(worker.enqueueGeneratedCopy(swapchain, nullptr, now, copy) &&
        worker.enqueue(info, now + 30ms), "paced copy outputs rejected");
    worker.closeBatch();
    {
        std::unique_lock lock(copyObservationMutex);
        expect(copyObservationChanged.wait_for(lock, 1s, [] { return copyPresented; }),
            "generated output never reached the lower present");
    }
    const auto completion = worker.finish(UINT64_MAX);
    expect(completion && completion->count == 2 && !completion->calls[0].skipped && !completion->calls[1].skipped &&
        completion->calls[1].scheduled == now + 30ms &&
        completion->calls[1].started >= completion->calls[1].scheduled,
        "join changed the real output's slot or skipped an output");
}
// Release-gated overlap: a generated output due between latest - interval and
// latest - interval / 4 is still presented, and the real after it is pulled to
// the batch limit instead of keeping its full output spacing.
void lateGeneratedCopyPresentsBeforeLimit() {
    auto queue = std::make_shared<DeferredPresentQueue>();
    queue->queue = handle<VkQueue>(7);
    DeferredPresent worker(queue, recordingPresent);
    copySubmits.clear(); copyPresents.clear(); copyAcquireCalls = 0;
    copyAcquireResult = VK_SUCCESS; copyAcquireImage = 2;
    const auto swapchain = handle<VkSwapchainKHR>(11);
    const auto realWait = handle<VkSemaphore>(12);
    uint32_t realImage = 4;
    const VkPresentInfoKHR realInfo{.sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR,
        .waitSemaphoreCount = 1, .pWaitSemaphores = &realWait,
        .swapchainCount = 1, .pSwapchains = &swapchain, .pImageIndices = &realImage};
    // Wake-up jitter only: the planned spacing is checked exactly through scheduled.
    const auto tolerance = 5ms;
    const auto interval = 80ms;
    const auto latest = DeferredPresent::Clock::now() + 100ms;
    auto copy = generatedCopy();
    copy.giveUp = 1s;
    const auto generatedDue = latest - interval / 2;
    expect(worker.beginBatch(2, {.latestOutput = latest, .overlap = true, .outputInterval = interval}),
        "late generated batch rejected");
    expect(worker.enqueueGeneratedCopy(swapchain, nullptr, generatedDue, copy) &&
        worker.enqueue(realInfo, generatedDue + interval), "late generated outputs rejected");
    worker.closeBatch();
    const auto completion = worker.finish(UINT64_MAX);
    expect(completion && completion->count == 2 && completion->result == VK_SUCCESS &&
        !completion->calls[0].skipped && !completion->calls[1].skipped,
        "generated output inside the release window was skipped");
    expect(completion->calls[1].started <= latest + tolerance && completion->calls[1].scheduled <= latest,
        "real output after a late generated copy passed the batch limit");
    expect(copyAcquireCalls == 1 && copySubmits.size() == 1 && copySubmits.front().count == 1 &&
        copySubmits.front().command == handle<VkCommandBuffer>(82) && copySubmits.front().fence == handle<VkFence>(64),
        "late generated image was not copied exactly once");
    expect(copyPresents.size() == 2 && copyPresents[0] == std::pair{2u, handle<VkSemaphore>(72)} &&
        copyPresents[1] == std::pair{4u, realWait},
        "worker did not present the late generated image before the real output");
}
// The same batch with a generated output due after latest - interval / 4 is still skipped.
void lateGeneratedCopyPastQuarterSkips() {
    auto queue = std::make_shared<DeferredPresentQueue>();
    queue->queue = handle<VkQueue>(7);
    DeferredPresent worker(queue, recordingPresent);
    copySubmits.clear(); copyPresents.clear(); copyAcquireCalls = 0;
    copyAcquireResult = VK_NOT_READY; copyAcquireImage = 2;
    const auto swapchain = handle<VkSwapchainKHR>(11);
    const auto realWait = handle<VkSemaphore>(12);
    uint32_t realImage = 4;
    const VkPresentInfoKHR realInfo{.sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR,
        .waitSemaphoreCount = 1, .pWaitSemaphores = &realWait,
        .swapchainCount = 1, .pSwapchains = &swapchain, .pImageIndices = &realImage};
    const auto interval = 80ms;
    const auto latest = DeferredPresent::Clock::now() + 100ms;
    auto copy = generatedCopy();
    copy.giveUp = 1s;
    const auto generatedDue = latest - interval / 8;
    expect(worker.beginBatch(2, {.latestOutput = latest, .overlap = true, .outputInterval = interval}),
        "past-window generated batch rejected");
    expect(worker.enqueueGeneratedCopy(swapchain, nullptr, generatedDue, copy) &&
        worker.enqueue(realInfo, generatedDue + interval), "past-window outputs rejected");
    worker.closeBatch();
    const auto completion = worker.finish(UINT64_MAX);
    expect(completion && completion->count == 2 && completion->result == VK_SUCCESS &&
        completion->calls[0].skipped && !completion->calls[1].skipped,
        "generated output past the release window was presented or the real output was lost");
    expect(completion->calls[1].scheduled <= latest,
        "real output after a skipped generated output passed the batch limit");
    expect(completion->calls[0].skipReason == DeferredPresent::SkipReason::Acquire,
        "generated output with no lower image was not skipped as an acquire miss");
    expect(copyAcquireCalls == 1, "past-quarter generated output did not make its single attempt");
    copyAcquireResult = VK_SUCCESS;
    expect(copySubmits.size() == 1 && copySubmits.front().count == 0 && copySubmits.front().waits == 1 &&
        copySubmits.front().waitSemaphores[0] == handle<VkSemaphore>(62) && copySubmits.front().signals == 1 &&
        copySubmits.front().signalSemaphores[0] == handle<VkSemaphore>(63) &&
        copySubmits.front().fence == handle<VkFence>(64),
        "skip did not wait the staged copy and signal the continuation and fence");
    expect(copyPresents.size() == 1 && copyPresents[0] == std::pair{4u, realWait},
        "skipped generated output was presented or the real output was lost");
}
// TF2: with waitForImage the same past-window generated output waits for a free lower image instead of giving up at
// its window end, and is presented; lateGeneratedCopyPastQuarterSkips shows the default readiness skips it.
void waitForImageWaitsForLowerImage() {
    auto queue = std::make_shared<DeferredPresentQueue>();
    queue->queue = handle<VkQueue>(7);
    DeferredPresent worker(queue, recordingPresent);
    copySubmits.clear(); copyPresents.clear(); copyAcquireCalls = 0;
    copyAcquireResult = VK_SUCCESS; copyAcquireImage = 2; copyAcquireBusyCalls = 40;
    const auto swapchain = handle<VkSwapchainKHR>(11);
    const auto realWait = handle<VkSemaphore>(12);
    uint32_t realImage = 4;
    const VkPresentInfoKHR realInfo{.sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR,
        .waitSemaphoreCount = 1, .pWaitSemaphores = &realWait,
        .swapchainCount = 1, .pSwapchains = &swapchain, .pImageIndices = &realImage};
    const auto interval = 80ms;
    const auto latest = DeferredPresent::Clock::now() + 100ms;
    auto copy = generatedCopy();
    copy.giveUp = 1s;
    const auto generatedDue = latest - interval / 8;
    expect(worker.beginBatch(2, {.latestOutput = latest, .overlap = true, .waitForImage = true,
            .outputInterval = interval}), "waiting generated batch rejected");
    expect(worker.enqueueGeneratedCopy(swapchain, nullptr, generatedDue, copy) &&
        worker.enqueue(realInfo, generatedDue + interval), "waiting outputs rejected");
    worker.closeBatch();
    const auto completion = worker.finish(UINT64_MAX);
    expect(completion && completion->count == 2 && completion->result == VK_SUCCESS &&
        !completion->calls[0].skipped && !completion->calls[1].skipped &&
        completion->calls[0].skipReason == DeferredPresent::SkipReason::None,
        "generated output waited for its lower image but was skipped");
    expect(copyAcquireCalls > 40 && copyAcquireBusyCalls == 0,
        "generated output did not poll through the busy attempts");
    expect(copyPresents.size() == 2 && copyPresents[0] == std::pair{2u, handle<VkSemaphore>(72)} &&
        copyPresents[1] == std::pair{4u, realWait},
        "worker did not present the waited generated image before the real output");
}
// Without a release limit, a copy tail keeps the full output spacing.
void generatedCopyTailKeepsSpacingWithoutLimit(const bool direct) {
    auto queue = std::make_shared<DeferredPresentQueue>();
    queue->queue = handle<VkQueue>(7);
    DeferredPresent worker(queue, recordingPresent);
    copySubmits.clear(); copyPresents.clear(); copyAcquireCalls = 0;
    copyAcquireResult = VK_SUCCESS; copyAcquireImage = 2;
    const auto swapchain = handle<VkSwapchainKHR>(11);
    const auto realWait = handle<VkSemaphore>(12);
    uint32_t realImage = 4;
    const VkPresentInfoKHR realInfo{.sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR,
        .waitSemaphoreCount = 1, .pWaitSemaphores = &realWait,
        .swapchainCount = 1, .pSwapchains = &swapchain, .pImageIndices = &realImage};
    const auto interval = 80ms;
    const auto now = DeferredPresent::Clock::now();
    const auto first = direct ? now + interval : now;
    uint32_t generatedImage = 2;
    const auto generatedWait = handle<VkSemaphore>(72);
    const VkPresentInfoKHR generatedInfo{.sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR,
        .waitSemaphoreCount = 1, .pWaitSemaphores = &generatedWait,
        .swapchainCount = 1, .pSwapchains = &swapchain, .pImageIndices = &generatedImage};
    auto copy = generatedCopy();
    copy.giveUp = 1s;
    expect(worker.beginBatch(2, {.overlap = true, .outputInterval = interval}),
        "unlimited copy batch rejected");
    expect(worker.canPreacquireGenerated(), "empty batch held a direct reservation");
    expect(direct ? worker.enqueue(generatedInfo, first, true, {}, true)
                  : worker.enqueueGeneratedCopy(swapchain, nullptr, first, copy),
        "unlimited generated copy rejected");
    if (direct) expect(!worker.canPreacquireGenerated(), "direct reservation was not counted");
    expect(worker.enqueue(realInfo, first + 1ms), "unlimited real output rejected");
    worker.closeBatch();
    const auto completion = worker.finish(UINT64_MAX);
    expect(completion && completion->count == 2 && completion->result == VK_SUCCESS &&
        !completion->calls[0].skipped && !completion->calls[1].skipped,
        "unlimited generated copy was skipped");
    expect(completion->calls[1].scheduled >= completion->calls[0].scheduled + interval,
        "copy tail lost its planned output spacing without a release limit");
    if (direct) {
        expect(worker.canPreacquireGenerated(), "presented direct reservation was retained");
        expect(copySubmits.empty() && copyAcquireCalls == 0 && completion->calls[0].generatedPrepared,
            "worker tried to acquire or copy a producer-prepared generated image");
    }
    expect(copyPresents.size() == 2 && copyPresents[0] == std::pair{2u, generatedWait} &&
        copyPresents[1] == std::pair{4u, realWait},
        "unlimited copy presented the wrong images");
}

// F7 readiness script: the first wait and the bounded extension each return a scripted result.
unsigned scriptedCalls{};
uint64_t scriptedTimeouts[2]{};
VkResult scriptedResults[2]{};
VkResult VKAPI_CALL scriptedReadiness(VkDevice device, const VkSemaphoreWaitInfo* info, uint64_t timeout) {
    expect(device == handle<VkDevice>(21) && info->semaphoreCount == 1 &&
        info->pSemaphores[0] == handle<VkSemaphore>(31) && info->pValues[0] == 17,
        "readiness waited on the wrong device, semaphore or timeline value");
    const unsigned call = scriptedCalls++;
    expect(call < 2, "readiness waited more than twice for one batch");
    scriptedTimeouts[call] = timeout;
    return scriptedResults[call];
}

// (c) A generated output reaching the worker after its give-up point is presented
// when a lower image is free, and skipped for acquire when none is.
void lateGeneratedUsesOneAttempt() {
    for (const bool imageFree : {true, false}) {
        auto queue = std::make_shared<DeferredPresentQueue>();
        queue->queue = handle<VkQueue>(7);
        DeferredPresent worker(queue, recordingPresent);
        copySubmits.clear(); copyPresents.clear(); copyAcquireCalls = 0;
        copyAcquireResult = imageFree ? VK_SUCCESS : VK_NOT_READY; copyAcquireImage = 2;
        const auto swapchain = handle<VkSwapchainKHR>(11);
        const auto realWait = handle<VkSemaphore>(12);
        uint32_t realImage = 4;
        const VkPresentInfoKHR realInfo{.sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR,
            .waitSemaphoreCount = 1, .pWaitSemaphores = &realWait,
            .swapchainCount = 1, .pSwapchains = &swapchain, .pImageIndices = &realImage};
        const auto now = DeferredPresent::Clock::now();
        auto copy = generatedCopy();
        copy.giveUp = 2ms;
        // Due 50 ms ago: the give-up point (deadline + giveUp) has already passed on arrival.
        expect(worker.beginBatch(2, {.overlap = true, .outputInterval = 40ms}), "late copy batch rejected");
        expect(worker.enqueueGeneratedCopy(swapchain, nullptr, now - 50ms, copy) &&
            worker.enqueue(realInfo, now + 1ms), "late copy outputs rejected");
        worker.closeBatch();
        const auto completion = worker.finish(UINT64_MAX);
        expect(completion && completion->count == 2 && !completion->calls[1].skipped,
            "late copy batch lost its real output");
        expect(copyAcquireCalls == 1, "a generated output past its give-up point did not make exactly one attempt");
        if (imageFree) {
            expect(!completion->calls[0].skipped && copyPresents.size() == 2 &&
                copyPresents[0] == std::pair{2u, handle<VkSemaphore>(72)} && copyPresents[1] == std::pair{4u, realWait},
                "late generated output with a free lower image was not presented first");
        } else {
            expect(completion->calls[0].skipped && completion->calls[0].skipReason == DeferredPresent::SkipReason::Acquire &&
                copySubmits.size() == 1 && copySubmits[0].count == 0 && copyPresents.size() == 1 &&
                copyPresents[0] == std::pair{4u, realWait},
                "late generated output without a lower image was not skipped for acquire");
        }
    }
    copyAcquireResult = VK_SUCCESS;
}

// (d) Readiness that misses the first wait but lands inside the bounded extension
// presents the generated output. Readiness that misses the extension skips it.
void readinessExtensionIsBounded() {
    for (const bool signalledInExtension : {true, false}) {
        auto queue = std::make_shared<DeferredPresentQueue>();
        queue->queue = handle<VkQueue>(7);
        DeferredPresent worker(queue, recordingPresent);
        copySubmits.clear(); copyPresents.clear(); copyAcquireCalls = 0;
        copyAcquireResult = VK_SUCCESS; copyAcquireImage = 2;
        const auto swapchain = handle<VkSwapchainKHR>(11);
        const auto realWait = handle<VkSemaphore>(12);
        uint32_t realImage = 4;
        const VkPresentInfoKHR realInfo{.sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR,
            .waitSemaphoreCount = 1, .pWaitSemaphores = &realWait,
            .swapchainCount = 1, .pSwapchains = &swapchain, .pImageIndices = &realImage};
        scriptedCalls = 0;
        scriptedTimeouts[0] = scriptedTimeouts[1] = 0;
        scriptedResults[0] = VK_TIMEOUT;
        scriptedResults[1] = signalledInExtension ? VK_SUCCESS : VK_TIMEOUT;
        const auto now = DeferredPresent::Clock::now();
        // Batch limit 2 and a 10 ms interval give a 20 ms extension, inside the 50 ms cap.
        expect(worker.beginBatch(2, {.device = handle<VkDevice>(21), .semaphore = handle<VkSemaphore>(31),
            .value = 17, .wait = scriptedReadiness, .deadline = now + 1ms, .overlap = true,
            .outputInterval = 10ms}), "readiness batch rejected");
        expect(worker.enqueueGeneratedCopy(swapchain, nullptr, now + 1ms, generatedCopy()) &&
            worker.enqueue(realInfo, now + 2ms), "readiness outputs rejected");
        worker.closeBatch();
        const auto completion = worker.finish(UINT64_MAX);
        expect(completion && completion->count == 2 && !completion->calls[1].skipped,
            "readiness extension lost the real output");
        expect(scriptedCalls == 2 && scriptedTimeouts[1] == 20'000'000,
            "readiness extension was not bounded by the output interval times the batch limit");
        if (signalledInExtension) {
            expect(completion->readyAt != DeferredPresent::Clock::time_point{} &&
                completion->slack == now + 1ms - completion->readyAt &&
                completion->calls[0].scheduled == now + 1ms + completion->readinessShift,
                "readiness diagnostics lost the pre-shift deadline or applied margin");
            expect(!completion->readinessMiss && completion->calls[0].lateReadiness &&
                completion->calls[0].readinessResult == VK_SUCCESS && !completion->calls[0].skipped &&
                copyAcquireCalls == 1 && copyPresents.size() == 2 &&
                copyPresents[0] == std::pair{2u, handle<VkSemaphore>(72)} && copyPresents[1] == std::pair{4u, realWait},
                "readiness inside the extension was a miss, or the generated output was not presented");
        } else {
            expect(completion->readinessMiss && !completion->calls[0].lateReadiness &&
                completion->calls[0].skipped && completion->calls[0].skipReason == DeferredPresent::SkipReason::Readiness &&
                copyAcquireCalls == 0 && copyPresents.size() == 1 && copyPresents[0] == std::pair{4u, realWait},
                "readiness missed after the extension was not a readiness skip");
        }
    }
}

// A non-overlapped batch keeps its acquire and readiness timeout behavior.
void nonOverlapKeepsSkipBehaviour() {
    const auto swapchain = handle<VkSwapchainKHR>(11);
    const auto realWait = handle<VkSemaphore>(12);
    uint32_t realImage = 4;
    const VkPresentInfoKHR realInfo{.sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR,
        .waitSemaphoreCount = 1, .pWaitSemaphores = &realWait,
        .swapchainCount = 1, .pSwapchains = &swapchain, .pImageIndices = &realImage};
    {
        auto queue = std::make_shared<DeferredPresentQueue>();
        queue->queue = handle<VkQueue>(7);
        DeferredPresent worker(queue, recordingPresent);
        copySubmits.clear(); copyPresents.clear(); copyAcquireCalls = 0;
        copyAcquireResult = VK_NOT_READY;
        auto copy = generatedCopy();
        copy.giveUp = 2ms;
        const auto now = DeferredPresent::Clock::now();
        expect(worker.beginBatch(2), "give-up batch rejected");
        expect(worker.enqueueGeneratedCopy(swapchain, nullptr, now, copy) &&
            worker.enqueue(realInfo, now + 1ms), "give-up outputs rejected");
        worker.closeBatch();
        const auto completion = worker.finish(UINT64_MAX);
        expect(completion && completion->count == 2 && completion->calls[0].skipped &&
            completion->calls[0].skipReason == DeferredPresent::SkipReason::Acquire && !completion->calls[1].skipped &&
            copyAcquireCalls >= 2 && copyAcquireTimeout == 0 && copyPresents.size() == 1 &&
            copyPresents[0] == std::pair{4u, realWait},
            "non-overlapped generated output did not skip after its give-up window");
        expect(completion->calls[0].started >= completion->calls[0].scheduled + 2ms,
            "generated output gave up before polling its whole give-up window");
    }
    {
        // Readiness on a non-overlapped batch keeps the single wait: no extension, even
        // with an output interval, so a timeout is a readiness miss at once.
        auto queue = std::make_shared<DeferredPresentQueue>();
        queue->queue = handle<VkQueue>(7);
        DeferredPresent worker(queue, recordingPresent);
        copySubmits.clear(); copyPresents.clear(); copyAcquireCalls = 0;
        copyAcquireResult = VK_SUCCESS; copyAcquireImage = 2;
        scriptedCalls = 0;
        scriptedTimeouts[0] = scriptedTimeouts[1] = 0;
        scriptedResults[0] = VK_TIMEOUT;
        scriptedResults[1] = VK_SUCCESS;
        const auto now = DeferredPresent::Clock::now();
        expect(worker.beginBatch(2, {.device = handle<VkDevice>(21), .semaphore = handle<VkSemaphore>(31),
            .value = 17, .wait = scriptedReadiness, .deadline = now + 1ms, .outputInterval = 10ms}),
            "non-overlapped readiness batch rejected");
        expect(worker.enqueueGeneratedCopy(swapchain, nullptr, now + 1ms, generatedCopy()) &&
            worker.enqueue(realInfo, now + 2ms), "non-overlapped readiness outputs rejected");
        worker.closeBatch();
        const auto completion = worker.finish(UINT64_MAX);
        expect(completion && completion->count == 2 && completion->readinessMiss &&
            completion->calls[0].skipped && completion->calls[0].skipReason == DeferredPresent::SkipReason::Readiness &&
            !completion->calls[0].lateReadiness && !completion->calls[1].skipped && scriptedCalls == 1 &&
            copyAcquireCalls == 0,
            "non-overlapped readiness timeout was extended or did not skip as a readiness miss");
    }
    {
        auto queue = std::make_shared<DeferredPresentQueue>();
        queue->queue = handle<VkQueue>(7);
        DeferredPresent worker(queue, recordingPresent);
        copySubmits.clear(); copyPresents.clear(); copyAcquireCalls = 0;
        copyAcquireResult = VK_SUCCESS; copyAcquireImage = 2;
        auto copy = generatedCopy();
        copy.giveUp = 2ms;
        const auto now = DeferredPresent::Clock::now();
        expect(worker.beginBatch(2), "past-window batch rejected");
        expect(worker.enqueueGeneratedCopy(swapchain, nullptr, now - 50ms, copy) &&
            worker.enqueue(realInfo, now + 1ms), "past-window outputs rejected");
        worker.closeBatch();
        const auto completion = worker.finish(UINT64_MAX);
        expect(completion && completion->count == 2 && !completion->calls[0].skipped && !completion->calls[1].skipped &&
            copyAcquireCalls == 1 && copyPresents.size() == 2,
            "non-overlapped generated output past its give-up point with a free image was not presented");
    }
}

// (f) generated_compressed counts a presented generated output whose following real
// output started under half an interval after it. A normally spaced pair is not counted.
void compressedPairsAreCounted() {
    const auto swapchain = handle<VkSwapchainKHR>(11);
    const auto realWait = handle<VkSemaphore>(12);
    uint32_t realImage = 4;
    const VkPresentInfoKHR realInfo{.sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR,
        .waitSemaphoreCount = 1, .pWaitSemaphores = &realWait,
        .swapchainCount = 1, .pSwapchains = &swapchain, .pImageIndices = &realImage};
    const auto interval = 400ms;
    {
        // The batch limit pulls the real output to a quarter interval after its generated output.
        auto queue = std::make_shared<DeferredPresentQueue>();
        queue->queue = handle<VkQueue>(7);
        DeferredPresent worker(queue, recordingPresent);
        copySubmits.clear(); copyPresents.clear(); copyAcquireCalls = 0;
        copyAcquireResult = VK_SUCCESS; copyAcquireImage = 2;
        const auto now = DeferredPresent::Clock::now();
        expect(worker.beginBatch(2, {.latestOutput = now + 2ms, .overlap = true, .outputInterval = interval}),
            "compressed batch rejected");
        expect(worker.enqueueGeneratedCopy(swapchain, nullptr, now, generatedCopy()) &&
            worker.enqueue(realInfo, now + 2s), "compressed outputs rejected");
        worker.closeBatch();
        const auto completion = worker.finish(UINT64_MAX);
        expect(completion && completion->count == 2 && !completion->calls[0].skipped && !completion->calls[1].skipped &&
            completion->calls[1].started - completion->calls[0].started < interval / 2,
            "compressed pair was not produced by the release limit");
        expect(completion->compressedGeneratedPairs() == 1, "compressed generated pair was not counted");
    }
    {
        // Ordinary spacing: the real output keeps the full interval after its generated output.
        auto queue = std::make_shared<DeferredPresentQueue>();
        queue->queue = handle<VkQueue>(7);
        DeferredPresent worker(queue, recordingPresent);
        copySubmits.clear(); copyPresents.clear(); copyAcquireCalls = 0;
        copyAcquireResult = VK_SUCCESS; copyAcquireImage = 2;
        const auto now = DeferredPresent::Clock::now();
        expect(worker.beginBatch(2, {.overlap = true, .outputInterval = interval}), "spaced batch rejected");
        expect(worker.enqueueGeneratedCopy(swapchain, nullptr, now, generatedCopy()) &&
            worker.enqueue(realInfo, now + 1ms), "spaced outputs rejected");
        worker.closeBatch();
        const auto completion = worker.finish(UINT64_MAX);
        expect(completion && completion->count == 2 && !completion->calls[0].skipped && !completion->calls[1].skipped &&
            completion->calls[1].scheduled >= completion->calls[0].scheduled + interval,
            "spaced pair lost its planned interval");
        expect(completion->calls[1].scheduled - completion->calls[0].scheduled == interval,
            "spaced pair planned spacing is not exactly the output interval");
        expect(completion->compressedGeneratedPairs() == 0, "normally spaced pair was counted as compressed");
    }
}

// ES1: the copy tail floor keeps the previous output's absolute slot through ordinary wake lateness, and a start over
// half an interval late rephases it. A start exactly half an interval late keeps the slot.
void copyTailFloorKeepsAbsoluteSlots() {
    const auto start = DeferredPresent::Clock::now();
    const auto interval = 10ms;
    auto previousScheduled = start;
    auto previousStarted = start;
    for (size_t i = 1; i < 1000; ++i) {
        const auto floor = DeferredPresent::copyTailFloor(previousScheduled, previousStarted, interval);
        expect(floor == start + i * interval, "normal wake lateness ratcheted the copy tail slot");
        previousScheduled = floor;
        previousStarted = floor + 100us;
    }
    expect(DeferredPresent::copyTailFloor(start, start + 6ms, interval) == start + 16ms,
        "a start over half an interval late kept its old slot");
    expect(DeferredPresent::copyTailFloor(start, start + 5ms, interval) == start + 10ms,
        "a start exactly half an interval late rephased the slot");
}

void mailboxDropFollowsTheRule() {
    for (const bool stale : {false, true})
        expect(!DeferredPresent::mailboxDrop(false, stale), "vsync-on batch dropped a generated output");
    expect(!DeferredPresent::mailboxDrop(true, false), "a current batch dropped a generated output");
    expect(DeferredPresent::mailboxDrop(true, true), "a stale batch kept its generated output");
}

// MB1 worker test. Batch A's first output waits on a readiness latch that the test releases only after the newer batch B
// is admitted, so the drop decision always sees B. Without the latch the worker could decide before B exists.
struct MailboxLatch {
    std::mutex mutex;
    std::condition_variable changed;
    bool released{};
};
MailboxLatch mailboxLatch;
VkResult VKAPI_CALL mailboxWait(VkDevice device, const VkSemaphoreWaitInfo* info, uint64_t) {
    expect(device == handle<VkDevice>(52) && info->semaphoreCount == 1 &&
        info->pSemaphores[0] == handle<VkSemaphore>(41), "mailbox readiness waited on the wrong semaphore");
    std::unique_lock lock(mailboxLatch.mutex);
    expect(mailboxLatch.changed.wait_for(lock, 5s, [] { return mailboxLatch.released; }),
        "mailbox readiness latch was never released");
    return VK_SUCCESS;
}
// With vsync off, batch A (limit 4: three worker-copy generated outputs at +40/+50/+60 ms and a real at +70 ms) is
// backlogged. Newer batch B (one real at +200 ms, no readiness wait) is ready. The three generated outputs are dropped
// with reason Mailbox and acquire nothing; A's real takes the first freed slot (+40 ms). With mailbox off nothing is
// dropped and every output presents as before.
void mailboxReplacesBacklog(const bool mailbox) {
    auto queue = std::make_shared<DeferredPresentQueue>();
    queue->queue = handle<VkQueue>(7);
    DeferredPresent worker(queue, recordingPresent);
    copySubmits.clear(); copyPresents.clear(); copyAcquireCalls = 0; copyAcquireBusyCalls = 0;
    copyAcquireResult = VK_SUCCESS; copyAcquireImage = 2;
    {
        const std::lock_guard lock(mailboxLatch.mutex);
        mailboxLatch.released = false;
    }
    const auto swapchain = handle<VkSwapchainKHR>(11);
    const auto realWait = handle<VkSemaphore>(12);
    uint32_t realImage = 4;
    const VkPresentInfoKHR realInfo{.sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR,
        .waitSemaphoreCount = 1, .pWaitSemaphores = &realWait,
        .swapchainCount = 1, .pSwapchains = &swapchain, .pImageIndices = &realImage};
    const auto newerWait = handle<VkSemaphore>(13);
    uint32_t newerImage = 3;
    const VkPresentInfoKHR newerInfo{.sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR,
        .waitSemaphoreCount = 1, .pWaitSemaphores = &newerWait,
        .swapchainCount = 1, .pSwapchains = &swapchain, .pImageIndices = &newerImage};
    const auto copy = generatedCopy();
    const auto start = DeferredPresent::Clock::now();
    expect(worker.beginBatch(4, {.device = handle<VkDevice>(52), .semaphore = handle<VkSemaphore>(41), .value = 9,
            .wait = mailboxWait, .overlap = true, .mailbox = mailbox}),
        "mailbox batch rejected");
    expect(worker.enqueueGeneratedCopy(swapchain, nullptr, start + 40ms, copy) &&
            worker.enqueueGeneratedCopy(swapchain, nullptr, start + 50ms, copy) &&
            worker.enqueueGeneratedCopy(swapchain, nullptr, start + 60ms, copy) &&
            worker.enqueue(realInfo, start + 70ms),
        "backlogged batch outputs rejected");
    worker.closeBatch();
    expect(worker.beginBatch(1, {.overlap = true}) && worker.enqueue(newerInfo, start + 200ms),
        "newer batch rejected");
    worker.closeBatch();
    {
        const std::lock_guard lock(mailboxLatch.mutex);
        mailboxLatch.released = true;
    }
    mailboxLatch.changed.notify_all();
    const auto backlogged = worker.finish(UINT64_MAX);
    const auto newer = worker.finish(UINT64_MAX);
    expect(backlogged && backlogged->count == 4 && backlogged->result == VK_SUCCESS &&
        newer && newer->count == 1 && !newer->calls[0].skipped && newer->result == VK_SUCCESS,
        "mailbox batch lost an output or changed the batch result");
    // Every generated output signals its continuation once, whether it presented or was dropped.
    expect(copySubmits.size() == 3, "a generated output did not signal its continuation exactly once");
    if (mailbox) {
        for (size_t i = 0; i < 3; ++i)
            expect(backlogged->calls[i].skipped && backlogged->calls[i].skipReason == DeferredPresent::SkipReason::Mailbox,
                "backlogged generated output was not dropped for the ready newer batch");
        expect(!backlogged->calls[3].skipped && backlogged->calls[3].started < start + 45ms,
            "the real output did not take the first freed slot");
        expect(copyAcquireCalls == 0, "a dropped generated output acquired a lower image");
        expect(copyPresents.size() == 2, "dropped outputs presented or the real or newer output was lost");
    } else {
        for (size_t i = 0; i < 4; ++i)
            expect(!backlogged->calls[i].skipped && backlogged->calls[i].skipReason != DeferredPresent::SkipReason::Mailbox,
                "vsync-on batch dropped a generated output");
        expect(copyAcquireCalls == 3, "vsync-on generated outputs did not each acquire once");
        expect(copyPresents.size() == 5, "vsync-on batch lost a presented output");
    }
}

struct MailboxNextReadiness {
    std::mutex mutex;
    std::condition_variable changed;
    bool released{};
    unsigned polls{};
};
MailboxNextReadiness mailboxNextReadiness;
VkResult VKAPI_CALL mailboxNextWait(VkDevice device, const VkSemaphoreWaitInfo* info, uint64_t timeout) {
    expect(device == handle<VkDevice>(52) && info->semaphoreCount == 1 &&
        info->pSemaphores[0] == handle<VkSemaphore>(42), "mailbox next batch waited on the wrong semaphore");
    std::unique_lock lock(mailboxNextReadiness.mutex);
    if (timeout == 0) {
        ++mailboxNextReadiness.polls;
        mailboxNextReadiness.changed.notify_all();
        return mailboxNextReadiness.released ? VK_SUCCESS : VK_TIMEOUT;
    }
    expect(mailboxNextReadiness.changed.wait_for(lock, 5s, [] { return mailboxNextReadiness.released; }),
        "mailbox next batch was never released");
    return VK_SUCCESS;
}

void mailboxAtTwoX(const bool stale) {
    auto queue = std::make_shared<DeferredPresentQueue>();
    queue->queue = handle<VkQueue>(7);
    DeferredPresent worker(queue, recordingPresent);
    copySubmits.clear(); copyPresents.clear(); copyAcquireCalls = 0; copyAcquireBusyCalls = 0;
    copyAcquireResult = VK_SUCCESS; copyAcquireImage = 2;
    {
        const std::lock_guard lock(mailboxLatch.mutex);
        mailboxLatch.released = false;
    }
    {
        const std::lock_guard lock(mailboxNextReadiness.mutex);
        mailboxNextReadiness.released = stale;
        mailboxNextReadiness.polls = 0;
    }
    const auto swapchain = handle<VkSwapchainKHR>(11);
    const auto realWait = handle<VkSemaphore>(12);
    const uint32_t realImage = 4;
    const VkPresentInfoKHR realInfo{.sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR,
        .waitSemaphoreCount = 1, .pWaitSemaphores = &realWait,
        .swapchainCount = 1, .pSwapchains = &swapchain, .pImageIndices = &realImage};
    const auto newerWait = handle<VkSemaphore>(13);
    const uint32_t newerImage = 3;
    auto newerInfo = realInfo;
    newerInfo.pWaitSemaphores = &newerWait;
    newerInfo.pImageIndices = &newerImage;
    const auto copy = generatedCopy();
    const auto slot = DeferredPresent::Clock::now() + 100ms;
    const DeferredPresent::Readiness readiness{
        .device = handle<VkDevice>(52), .semaphore = handle<VkSemaphore>(41), .value = 9,
        .wait = mailboxWait, .deadline = slot + 1s, .overlap = true,
        .acquireAtDeadline = true, .waitForImage = true, .mailbox = true, .outputInterval = 10ms,
    };
    expect(worker.beginBatch(2, readiness) && worker.enqueueGeneratedCopy(swapchain, nullptr, slot, copy) &&
        worker.enqueue(realInfo, slot + 10ms), "first 2x mailbox batch rejected");
    worker.closeBatch();

    auto newerReadiness = readiness;
    newerReadiness.semaphore = handle<VkSemaphore>(42);
    newerReadiness.wait = mailboxNextWait;
    expect(worker.beginBatch(2, newerReadiness) &&
        worker.enqueueGeneratedCopy(swapchain, nullptr, slot + 20ms, copy) &&
        worker.enqueue(newerInfo, slot + 30ms), "next 2x mailbox batch rejected");
    worker.closeBatch();
    {
        const std::lock_guard lock(mailboxLatch.mutex);
        mailboxLatch.released = true;
    }
    mailboxLatch.changed.notify_all();
    {
        std::unique_lock lock(mailboxNextReadiness.mutex);
        expect(mailboxNextReadiness.changed.wait_for(lock, 5s, [] { return mailboxNextReadiness.polls > 0; }),
            "next 2x batch was not polled at the first batch's start");
        expect(DeferredPresent::Clock::now() < slot, "readiness poll finished after the first generated slot");
        mailboxNextReadiness.released = true;
    }
    mailboxNextReadiness.changed.notify_all();

    const auto first = worker.finish(UINT64_MAX);
    const auto newer = worker.finish(UINT64_MAX);
    expect(first && first->count == 2 && first->result == VK_SUCCESS &&
        newer && newer->count == 2 && newer->result == VK_SUCCESS, "2x mailbox test lost a batch or changed its result");
    {
        const std::lock_guard lock(mailboxNextReadiness.mutex);
        expect(mailboxNextReadiness.polls == 1, "next 2x batch was polled more than once");
    }
    const auto presented = [](const auto& call) {
        return !call.skipped && call.skipReason != DeferredPresent::SkipReason::Mailbox;
    };
    expect(presented(first->calls[1]) && presented(newer->calls[0]) && presented(newer->calls[1]),
        "2x mailbox dropped a real output or an output of the next batch");
    const auto generated = std::pair{2u, handle<VkSemaphore>(72)};
    if (stale) {
        expect(first->calls[0].skipped && first->calls[0].skipReason == DeferredPresent::SkipReason::Mailbox &&
            first->calls[1].scheduled == slot, "stale 2x batch did not give its generated slot to the real output");
        expect(copyAcquireCalls == 1 && copySubmits.size() == 2 &&
            copySubmits[0].count == 0 && copySubmits[1].count == 1,
            "stale 2x generated output acquired an image or queued a copy");
        expect(copyPresents == decltype(copyPresents){{4u, realWait}, generated, {3u, newerWait}},
            "stale 2x batch presented the wrong outputs or order");
    } else {
        expect(presented(first->calls[0]), "late readiness of the next batch dropped an on-time 2x output");
        expect(copyAcquireCalls == 2 && copySubmits.size() == 2 &&
            copySubmits[0].count == 1 && copySubmits[1].count == 1,
            "on-time 2x generated outputs did not each acquire and copy once");
        expect(copyPresents == decltype(copyPresents){generated, {4u, realWait}, generated, {3u, newerWait}},
            "on-time 2x batches presented the wrong outputs or order");
    }
}

void mailboxKeepsOnTimeOutput() {
    mailboxAtTwoX(false);
}

void mailboxStaleBatchAtTwoX() {
    mailboxAtTwoX(true);
}

}

// Wraps the fake present above. The latch is the only difference from its
// contract, so the worker's real present call stays observable.
std::mutex latchMutex;
std::condition_variable latchChanged;
bool latchOpen{true};
bool latchEntered{};
VkResult VKAPI_CALL latchedPresent(VkQueue queue, const VkPresentInfoKHR* info) {
    {
        std::unique_lock lock(latchMutex);
        latchEntered = true;
        latchChanged.notify_all();
        expect(latchChanged.wait_for(lock, 5s, [] { return latchOpen; }),
            "latched present was never released");
    }
    return present(queue, info);
}
void unboundedDrainWaitsForLatchedPresent() {
    // current behaviour, see handoff: unbounded drain. A finite finish returns
    // nullopt while the present is latched; an unbounded finish waits for it.
    {
        const std::lock_guard lock(latchMutex);
        latchOpen = false;
        latchEntered = false;
    }
    auto queue = std::make_shared<DeferredPresentQueue>();
    queue->queue = handle<VkQueue>(7);
    VkSwapchainKHR swapchain = handle<VkSwapchainKHR>(11);
    VkSemaphore wait = handle<VkSemaphore>(12);
    uint32_t image = 0;
    VkPresentInfoKHR info{.sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR,
        .waitSemaphoreCount = 1, .pWaitSemaphores = &wait,
        .swapchainCount = 1, .pSwapchains = &swapchain, .pImageIndices = &image};
    DeferredPresent worker(queue, latchedPresent);
    const auto before = calls.load();
    expect(worker.beginBatch(1), "latched batch rejected");
    expect(worker.enqueue(info, DeferredPresent::Clock::now()), "latched image rejected");
    worker.closeBatch();
    {
        std::unique_lock lock(latchMutex);
        expect(latchChanged.wait_for(lock, 5s, [] { return latchEntered; }),
            "worker never entered the latched present");
    }
    expect(!worker.finish(1'000'000), "finite drain completed while its present was latched");

    std::mutex drainMutex;
    std::condition_variable drainChanged;
    bool drainReturned{};
    std::optional<DeferredPresent::Completion> drained;
    std::thread drain([&] {
        auto completion = worker.finish(UINT64_MAX);
        const std::lock_guard lock(drainMutex);
        drained = std::move(completion);
        drainReturned = true;
        drainChanged.notify_all();
    });
    {
        std::unique_lock lock(drainMutex);
        expect(!drainChanged.wait_for(lock, 50ms, [&] { return drainReturned; }),
            "unbounded drain returned while its present was still latched");
    }
    {
        const std::lock_guard lock(latchMutex);
        latchOpen = true;
    }
    latchChanged.notify_all();
    {
        std::unique_lock lock(drainMutex);
        expect(drainChanged.wait_for(lock, 5s, [&] { return drainReturned; }),
            "unbounded drain did not return after the latch was released");
    }
    drain.join();
    expect(drained && drained->count == 1 && calls == before + 1,
        "released unbounded drain dropped or duplicated the latched image");
}

// Test seam for F9b. Production sets stopping only in ~DeferredPresent, after every
// batch has retired, so the stop-during-wait case is reached through this struct.
namespace fgvk::layer {
struct DeferredPresentTestAccess {
    static void requestStop(DeferredPresent& worker) {
        {
            const std::lock_guard lock(worker.mutex);
            worker.stopping = true;
        }
        worker.changed.notify_all();
    }
    // RP1: presets the worker's real present lead before a batch is admitted (the worker reads it on the batch's first output).
    static void setRealLead(DeferredPresent& worker, const std::chrono::nanoseconds lead) {
        const std::lock_guard lock(worker.mutex);
        worker.realPresentLead.lead = lead;
    }
};
}

// Internal real outputs. The fake callbacks script the lower acquire and record
// what the worker submitted, so the worker's contract is observable without Vulkan.
namespace {
struct InternalFake {
    VkResult abandonResult{VK_SUCCESS};
    int notReadyPolls{};
    VkResult failure{VK_SUCCESS};
    uint32_t lowerIndex{7};
    VkSemaphore presentWait{};
    VkResult submitResult{VK_SUCCESS};
    int tryCalls{}, submits{}, abandons{};
    uint32_t submittedApplication{}, submittedLower{}, abandonedApplication{};
    VkSemaphore submittedContinuation{}, abandonedContinuation{};
    // When the worker submitted the copy. The test reads it after taking the completion.
    DeferredPresent::Clock::time_point submittedAt{};
    // Set by the worker's submit; the test thread polls it.
    std::atomic_bool submitted{};
    // Sleeps inside the lower callbacks, so the D6 lock-hold timings are nonzero.
    bool slow{};
    // FI2: the call-side copy (InternalRealCopy::callPrepare). A VK_NOT_READY callResult leaves the image for the
    // worker; any other result consumes it, as the real submit does.
    int callCalls{};
    VkResult callResult{VK_SUCCESS};
    uint32_t callLower{4};
    VkSemaphore callWait{};
    VkQueue callQueue{};
    VkSemaphore callContinuation{};
    // XH2 repro: while set and false, the lower acquire is not ready (see internalRealStallHoldsNextBatch).
    std::atomic_bool* gate{};
};
// XH2a: a lower acquire reports its LowerPoll reason when the caller asks (poll may be null: the take-time preparation).
void reportPoll(LowerPoll* poll, const LowerPoll reason) {
    if (poll) *poll = reason;
}
VkResult fakeTryAcquire(void* owner, uint32_t* lowerIndex, LowerPoll* poll) {
    auto& state = *static_cast<InternalFake*>(owner);
    ++state.tryCalls;
    if (state.gate && !state.gate->load()) {
        reportPoll(poll, LowerPoll::Acquire);
        return VK_NOT_READY;
    }
    if (state.slow) std::this_thread::sleep_for(100us);
    if (state.notReadyPolls > 0) {
        --state.notReadyPolls;
        reportPoll(poll, LowerPoll::Acquire);
        return VK_NOT_READY;
    }
    if (state.failure < 0) {
        reportPoll(poll, LowerPoll::Error);
        return state.failure;
    }
    *lowerIndex = state.lowerIndex;
    reportPoll(poll, LowerPoll::Acquired);
    return VK_SUCCESS;
}
VkResult fakeSubmit(void* owner, VkQueue queue, uint32_t applicationIndex, uint32_t lowerIndex,
        VkSemaphore continuation, VkSemaphore* presentWait) {
    auto& state = *static_cast<InternalFake*>(owner);
    expect(queue == handle<VkQueue>(7), "internal copy submitted on the wrong queue");
    ++state.submits;
    state.submittedAt = DeferredPresent::Clock::now();
    state.submittedApplication = applicationIndex;
    state.submittedLower = lowerIndex;
    state.submittedContinuation = continuation;
    *presentWait = state.presentWait;
    if (state.slow) std::this_thread::sleep_for(100us);
    state.submitted.store(true);
    return state.submitResult;
}
VkResult slowRecordingPresent(VkQueue queue, const VkPresentInfoKHR* info) {
    std::this_thread::sleep_for(100us);
    return recordingPresent(queue, info);
}
VkResult fakeAbandon(void* owner, VkQueue queue, uint32_t applicationIndex, VkSemaphore continuation) {
    auto& state = *static_cast<InternalFake*>(owner);
    expect(queue == handle<VkQueue>(7), "abandon submitted on the wrong queue");
    ++state.abandons;
    state.abandonedApplication = applicationIndex;
    state.abandonedContinuation = continuation;
    return state.abandonResult;
}
DeferredPresent::InternalRealCopy internalCopy(const std::shared_ptr<InternalFake>& fake, uint32_t applicationIndex) {
    return DeferredPresent::InternalRealCopy{
        .owner = fake, .tryAcquire = fakeTryAcquire, .submit = fakeSubmit,
        .abandon = fakeAbandon, .applicationIndex = applicationIndex,
    };
}
// FI2: the call-side copy. It runs at admission on the game queue (handle 9), with the given call budget.
VkResult fakeCallPrepare(void* owner, VkQueue callQueue, [[maybe_unused]] uint32_t callFamily,
        [[maybe_unused]] uint32_t applicationIndex, VkSemaphore continuation, uint32_t* lowerIndex,
        VkSemaphore* presentWait, bool* consumed) {
    auto& state = *static_cast<InternalFake*>(owner);
    ++state.callCalls;
    state.callQueue = callQueue;
    state.callContinuation = continuation;
    *consumed = state.callResult != VK_NOT_READY;
    if (!*consumed) return VK_NOT_READY;
    *lowerIndex = state.callLower;
    *presentWait = state.callWait;
    return state.callResult;
}
DeferredPresent::InternalRealCopy internalCallCopy(const std::shared_ptr<InternalFake>& fake, uint32_t applicationIndex,
        uint32_t callBudget) {
    return DeferredPresent::InternalRealCopy{
        .owner = fake, .tryAcquire = fakeTryAcquire, .submit = fakeSubmit,
        .abandon = fakeAbandon, .applicationIndex = applicationIndex,
        .callPrepare = fakeCallPrepare, .callQueue = handle<VkQueue>(9), .callFamily = 0,
        .callBudget = callBudget,
    };
}
}

// (a) Lower images that are not ready are polled, never skipped: the output is
// presented once, after its deadline, with the lower index and presentWait the
// worker obtained from its callbacks.
void internalRealRetriesThenPresents() {
    auto queue = std::make_shared<DeferredPresentQueue>();
    queue->queue = handle<VkQueue>(7);
    DeferredPresent worker(queue, recordingPresent);
    copyPresents.clear();
    const auto swapchain = handle<VkSwapchainKHR>(11);
    const auto continuation = handle<VkSemaphore>(12);
    uint32_t applicationImage = 1;
    const VkPresentInfoKHR info{.sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR,
        .waitSemaphoreCount = 1, .pWaitSemaphores = &continuation,
        .swapchainCount = 1, .pSwapchains = &swapchain, .pImageIndices = &applicationImage};
    auto fake = std::make_shared<InternalFake>();
    fake->notReadyPolls = 3;
    fake->lowerIndex = 6;
    fake->presentWait = handle<VkSemaphore>(95);
    const auto copy = internalCopy(fake, 1);
    auto broken = copy;
    broken.submit = nullptr;
    const auto deadline = DeferredPresent::Clock::now() + 5ms;
    expect(worker.beginBatch(1), "internal real batch rejected");
    expect(!worker.enqueueInternalReal(info, deadline, broken),
        "internal real output admitted without every callback");
    expect(worker.enqueueInternalReal(info, deadline, copy), "internal real output rejected");
    worker.closeBatch();
    const auto completion = worker.finish(UINT64_MAX);
    expect(completion && completion->count == 1 && completion->result == VK_SUCCESS &&
        !completion->calls[0].skipped, "internal real output was skipped or failed");
    expect(completion->calls[0].started >= deadline, "internal real output presented before its deadline");
    expect(completion->calls[0].imageIndex == 6 && completion->calls[0].workerCopy &&
        !completion->calls[0].generated && completion->calls[0].presentWait == handle<VkSemaphore>(95),
        "internal real output did not record the lower index, presentWait and worker copy");
    expect(fake->tryCalls == 4 && fake->submits == 1 && fake->abandons == 0,
        "internal real output did not poll three times and then submit once");
    expect(fake->submittedApplication == 1 && fake->submittedLower == 6 &&
        fake->submittedContinuation == continuation,
        "internal copy used the wrong application image, lower index or continuation");
    expect(copyPresents.size() == 1 && copyPresents[0] == std::pair{6u, handle<VkSemaphore>(95)},
        "internal real output was not presented exactly once with the lower index and presentWait");
}

// (b) The worker keeps polling for a real output when the join times out.
void internalRealSurvivesJoinTimeout() {
    auto queue = std::make_shared<DeferredPresentQueue>();
    queue->queue = handle<VkQueue>(7);
    DeferredPresent worker(queue, recordingPresent);
    copyPresents.clear();
    const auto swapchain = handle<VkSwapchainKHR>(11);
    const auto continuation = handle<VkSemaphore>(12);
    uint32_t applicationImage = 0;
    const VkPresentInfoKHR info{.sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR,
        .waitSemaphoreCount = 1, .pWaitSemaphores = &continuation,
        .swapchainCount = 1, .pSwapchains = &swapchain, .pImageIndices = &applicationImage};
    auto fake = std::make_shared<InternalFake>();
    fake->notReadyPolls = 20;
    fake->lowerIndex = 3;
    fake->presentWait = handle<VkSemaphore>(96);
    const auto now = DeferredPresent::Clock::now();
    expect(worker.beginBatch(1, {.latestOutput = now,
        .outputInterval = 10ms}), "internal batch rejected");
    expect(worker.enqueueInternalReal(info, now, internalCopy(fake, 0)), "internal output rejected");
    worker.closeBatch();
    std::optional<DeferredPresent::Completion> completion;
    for (int attempt = 0; attempt < 5000 && !completion; ++attempt)
        completion = worker.finish(1'000'000);
    expect(completion && completion->count == 1 && completion->result == VK_SUCCESS &&
        !completion->calls[0].skipped, "join timeout skipped the internal real output");
    expect(fake->abandons == 0 && fake->submits == 1 && copyPresents.size() == 1 &&
        copyPresents[0] == std::pair{3u, handle<VkSemaphore>(96)},
        "internal real output did not present exactly once after the join timeout");
}

// (c) A lower error abandons the application image once and the batch carries the error.
void internalRealErrorAbandonsOnce() {
    auto queue = std::make_shared<DeferredPresentQueue>();
    queue->queue = handle<VkQueue>(7);
    DeferredPresent worker(queue, recordingPresent);
    copyPresents.clear();
    const auto swapchain = handle<VkSwapchainKHR>(11);
    const auto continuation = handle<VkSemaphore>(12);
    uint32_t applicationImage = 2;
    const VkPresentInfoKHR info{.sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR,
        .waitSemaphoreCount = 1, .pWaitSemaphores = &continuation,
        .swapchainCount = 1, .pSwapchains = &swapchain, .pImageIndices = &applicationImage};
    auto fake = std::make_shared<InternalFake>();
    fake->notReadyPolls = 1;
    fake->failure = VK_ERROR_OUT_OF_DATE_KHR;
    expect(worker.beginBatch(1), "failing internal batch rejected");
    expect(worker.enqueueInternalReal(info, DeferredPresent::Clock::now(), internalCopy(fake, 2)),
        "failing internal output rejected");
    worker.closeBatch();
    const auto completion = worker.finish(UINT64_MAX);
    expect(completion && completion->count == 1 && completion->result == VK_ERROR_OUT_OF_DATE_KHR &&
        completion->calls[0].skipped && completion->calls[0].result == VK_ERROR_OUT_OF_DATE_KHR,
        "a lower error was not carried by the completion");
    expect(fake->abandons == 1 && fake->abandonedApplication == 2 &&
        fake->abandonedContinuation == continuation && fake->submits == 0 && copyPresents.empty(),
        "a lower error did not abandon the application image exactly once without presenting");
}

// (d) Only driver-paced pairs dispense with the wait before a private real.
void internalRealAfterGenerated(DeferredPresent::GeneratedCopy::Metering policy) {
    using Metering = DeferredPresent::GeneratedCopy::Metering;
    auto queue = std::make_shared<DeferredPresentQueue>();
    queue->queue = handle<VkQueue>(7);
    DeferredPresent worker(queue, policy == Metering::Off ? recordingPresent : meteringPresent);
    copySubmits.clear(); copyPresents.clear(); copyAcquireCalls = 0;
    copyAcquireResult = VK_SUCCESS; copyAcquireImage = 2;
    const auto swapchain = handle<VkSwapchainKHR>(11);
    uint32_t applicationImage = 1;
    const auto continuation = handle<VkSemaphore>(63);
    const VkPresentInfoKHR info{.sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR,
        .waitSemaphoreCount = 1, .pWaitSemaphores = &continuation,
        .swapchainCount = 1, .pSwapchains = &swapchain, .pImageIndices = &applicationImage};
    auto fake = std::make_shared<InternalFake>();
    fake->lowerIndex = 5;
    fake->presentWait = handle<VkSemaphore>(97);
    const auto interval = 80ms;
    const auto now = DeferredPresent::Clock::now();
    auto generated = generatedCopy();
    generated.giveUp = 1s;
    generated.metering = policy;
    const VkPresentModeKHR immediate = VK_PRESENT_MODE_IMMEDIATE_KHR;
    const VkSwapchainPresentModeInfoEXT mode{.sType = VK_STRUCTURE_TYPE_SWAPCHAIN_PRESENT_MODE_INFO_EXT,
        .swapchainCount = 1, .pPresentModes = &immediate};
    expect(worker.beginBatch(2, {.overlap = true, .outputInterval = interval}),
        "internal copy-tail batch rejected");
    expect(worker.enqueueGeneratedCopy(swapchain, policy == Metering::Off ? nullptr : &mode, now, generated) &&
        worker.enqueueInternalReal(info, now + 1ms, internalCopy(fake, 1)),
        "internal copy-tail outputs rejected");
    worker.closeBatch();
    const auto completion = worker.finish(UINT64_MAX);
    expect(completion && completion->count == 2 && completion->result == VK_SUCCESS &&
        !completion->calls[0].skipped && !completion->calls[1].skipped,
        "internal output after a generated copy was skipped");
    const auto& g = completion->calls[0];
    const auto& r = completion->calls[1];
    expect(!g.meteringNoWait && !r.meteringFrames && r.started >= g.finished,
        "metering reordered presents or restarted the batch on the real");
    if (policy == Metering::DriverPaced) {
        expect(g.meteringFrames == 2 && g.meteringFeedback == 73 && r.meteringNoWait &&
            r.scheduled == g.started && r.started < g.started + interval,
            "driver-paced real waited for the CPU deadline or lost the request");
    } else {
        expect(!r.meteringNoWait && r.scheduled >= g.scheduled + interval && r.started >= r.scheduled,
            "the CPU-paced real after a worker generated copy lost its copy-tail spacing");
    }
    expect(copyPresents.size() == 2 && copyPresents[0] == std::pair{2u, handle<VkSemaphore>(72)} &&
        copyPresents[1] == std::pair{5u, handle<VkSemaphore>(97)},
        "the generated copy and the internal real output were presented in the wrong order");
}

// (e) Teardown while an internal output polls ends with exactly one outcome: the
// output is presented or the application image is abandoned, never neither.
void internalRealTeardownPresentsOrAbandons() {
    for (unsigned mode = 0; mode < 2; ++mode) {
        auto queue = std::make_shared<DeferredPresentQueue>();
        queue->queue = handle<VkQueue>(7);
        copyPresents.clear();
        const auto swapchain = handle<VkSwapchainKHR>(11);
        const auto continuation = handle<VkSemaphore>(12);
        uint32_t applicationImage = 0;
        const VkPresentInfoKHR info{.sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR,
            .waitSemaphoreCount = 1, .pWaitSemaphores = &continuation,
            .swapchainCount = 1, .pSwapchains = &swapchain, .pImageIndices = &applicationImage};
        auto fake = std::make_shared<InternalFake>();
        fake->notReadyPolls = 2;
        fake->lowerIndex = 4;
        fake->presentWait = handle<VkSemaphore>(98);
        if (mode == 1) fake->failure = VK_ERROR_SURFACE_LOST_KHR;
        {
            DeferredPresent worker(queue, recordingPresent);
            expect(worker.beginBatch(1), "teardown batch rejected");
            expect(worker.enqueueInternalReal(info, DeferredPresent::Clock::now(), internalCopy(fake, 0)),
                "teardown internal output rejected");
            worker.closeBatch();
        }
        const auto presented = copyPresents.size();
        const auto abandoned = static_cast<size_t>(fake->abandons);
        expect(presented + abandoned == 1, "teardown neither presented nor abandoned the polling output");
        expect(mode == 0 ? presented == 1 && fake->submits == 1 : abandoned == 1 && fake->submits == 0,
            "teardown ended the polling output with the wrong outcome");
    }
}

// (d) F9b: a real with a free lower image is acquired and copied when the worker takes
// it, before its deadline. The present still waits for the deadline, and the completion
// records the preparation.
void internalRealPreparedBeforeDeadline() {
    auto queue = std::make_shared<DeferredPresentQueue>();
    queue->queue = handle<VkQueue>(7);
    DeferredPresent worker(queue, recordingPresent);
    copyPresents.clear();
    const auto swapchain = handle<VkSwapchainKHR>(11);
    const auto continuation = handle<VkSemaphore>(12);
    uint32_t applicationImage = 1;
    const VkPresentInfoKHR info{.sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR,
        .waitSemaphoreCount = 1, .pWaitSemaphores = &continuation,
        .swapchainCount = 1, .pSwapchains = &swapchain, .pImageIndices = &applicationImage};
    auto fake = std::make_shared<InternalFake>();
    fake->lowerIndex = 3;
    fake->presentWait = handle<VkSemaphore>(99);
    // A wide margin: the worker must reach the preparation before this deadline under load.
    const auto deadline = DeferredPresent::Clock::now() + 200ms;
    expect(worker.beginBatch(1), "prepared internal batch rejected");
    expect(worker.enqueueInternalReal(info, deadline, internalCopy(fake, 1)), "prepared internal real rejected");
    worker.closeBatch();
    const auto completion = worker.finish(UINT64_MAX);
    expect(completion && completion->count == 1 && completion->result == VK_SUCCESS &&
        !completion->calls[0].skipped, "prepared internal real was skipped or failed");
    expect(completion->calls[0].internalPrepared, "prepared internal real did not record its preparation");
    expect(fake->tryCalls == 1 && fake->submits == 1 && fake->abandons == 0,
        "preparation did not acquire and submit the lower image exactly once");
    expect(fake->submittedAt < deadline, "lower image was not acquired and copied before the deadline");
    expect(completion->calls[0].started >= deadline, "prepared internal real was presented before its deadline");
    expect(completion->calls[0].imageIndex == 3 && completion->calls[0].presentWait == handle<VkSemaphore>(99) &&
        copyPresents.size() == 1 && copyPresents[0] == std::pair{3u, handle<VkSemaphore>(99)},
        "prepared internal real was not presented once with the prepared lower index and presentWait");
}

// (e) F9b: without a lower image at preparation, the at-deadline poll acquires and copies,
// and the output is not marked prepared.
void internalRealNotPreparedPollsAtDeadline() {
    auto queue = std::make_shared<DeferredPresentQueue>();
    queue->queue = handle<VkQueue>(7);
    DeferredPresent worker(queue, recordingPresent);
    copyPresents.clear();
    const auto swapchain = handle<VkSwapchainKHR>(11);
    const auto continuation = handle<VkSemaphore>(12);
    uint32_t applicationImage = 0;
    const VkPresentInfoKHR info{.sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR,
        .waitSemaphoreCount = 1, .pWaitSemaphores = &continuation,
        .swapchainCount = 1, .pSwapchains = &swapchain, .pImageIndices = &applicationImage};
    auto fake = std::make_shared<InternalFake>();
    fake->notReadyPolls = 1;
    fake->lowerIndex = 4;
    fake->presentWait = handle<VkSemaphore>(100);
    const auto deadline = DeferredPresent::Clock::now() + 20ms;
    expect(worker.beginBatch(1), "unprepared internal batch rejected");
    expect(worker.enqueueInternalReal(info, deadline, internalCopy(fake, 0)), "unprepared internal real rejected");
    worker.closeBatch();
    const auto completion = worker.finish(UINT64_MAX);
    expect(completion && completion->count == 1 && completion->result == VK_SUCCESS &&
        !completion->calls[0].skipped, "unprepared internal real was skipped or failed");
    expect(!completion->calls[0].internalPrepared, "an unprepared internal real was marked prepared");
    expect(fake->tryCalls == 2 && fake->submits == 1 && fake->abandons == 0,
        "the at-deadline poll did not follow the failed preparation");
    expect(fake->submittedAt >= deadline, "copy was submitted before the deadline without a lower image");
    expect(completion->calls[0].started >= deadline && copyPresents.size() == 1 &&
        copyPresents[0] == std::pair{4u, handle<VkSemaphore>(100)},
        "unprepared internal real was not presented once at its deadline");
}

void standaloneRealAcquiresAtDeadlineAndReportsFeedback() {
    auto queue = std::make_shared<DeferredPresentQueue>();
    queue->queue = handle<VkQueue>(7);
    DeferredPresent worker(queue, recordingPresent);
    copyPresents.clear();
    const auto swapchain = handle<VkSwapchainKHR>(11);
    const auto continuation = handle<VkSemaphore>(12);
    const uint32_t applicationImage = 0;
    const VkPresentInfoKHR info{.sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR,
        .waitSemaphoreCount = 1, .pWaitSemaphores = &continuation,
        .swapchainCount = 1, .pSwapchains = &swapchain, .pImageIndices = &applicationImage};
    auto fake = std::make_shared<InternalFake>();
    fake->lowerIndex = 4;
    fake->presentWait = handle<VkSemaphore>(100);
    const DeferredPresent::Readiness readiness{
        .acquireAtDeadline = true,
        .observer = fake,
        .observe = [](void*, PFN_vkQueuePresentKHR lower, VkQueue presentQueue,
                const VkPresentInfoKHR& presentInfo, uint64_t context, uint64_t source,
                bool generated, uint64_t* feedback) {
            expect(context == 123 && source == 456 && !generated, "standalone present lost its identity");
            *feedback = 789;
            return lower(presentQueue, &presentInfo);
        },
        .context = 123,
        .source = 456,
        .trace = true,
        .profile = true,
    };
    const auto deadline = DeferredPresent::Clock::now() + 20ms;
    expect(worker.enqueueInternalReal(info, deadline, internalCopy(fake, 0), {}, 0, nullptr, &readiness),
        "standalone internal real rejected");
    const auto completion = worker.finish(UINT64_MAX);
    expect(completion && completion->count == 1 && completion->result == VK_SUCCESS &&
        completion->calls[0].feedback == 789, "standalone internal real lost its presentation feedback");
    expect(fake->tryCalls == 1 && fake->submits == 1 && fake->submittedAt >= deadline &&
        !completion->calls[0].internalPrepared && copyPresents.size() == 1,
        "standalone internal real did not acquire, copy and present once at its deadline");
    const auto& call = completion->calls[0];
    expect(call.queueLockStarted != DeferredPresent::Clock::time_point{} &&
        call.queueLockAcquired >= call.queueLockStarted &&
        call.lockAcquireNs > 0 && call.lockSubmitNs > 0 && call.lockPresentNs > 0,
        "standalone internal real lost its queue-lock diagnostics");
}

// (f) F9b: a prepared real whose lower image was acquired is presented when stopping is
// set during its wait. No release exists for an acquired image.
void internalRealPreparedPresentsWhenStopping() {
    auto queue = std::make_shared<DeferredPresentQueue>();
    queue->queue = handle<VkQueue>(7);
    copyPresents.clear();
    const auto swapchain = handle<VkSwapchainKHR>(11);
    const auto continuation = handle<VkSemaphore>(12);
    uint32_t applicationImage = 0;
    const VkPresentInfoKHR info{.sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR,
        .waitSemaphoreCount = 1, .pWaitSemaphores = &continuation,
        .swapchainCount = 1, .pSwapchains = &swapchain, .pImageIndices = &applicationImage};
    auto fake = std::make_shared<InternalFake>();
    fake->lowerIndex = 2;
    fake->presentWait = handle<VkSemaphore>(101);
    DeferredPresent worker(queue, recordingPresent);
    expect(worker.beginBatch(1), "stopping internal batch rejected");
    expect(worker.enqueueInternalReal(info, DeferredPresent::Clock::now() + 200ms, internalCopy(fake, 0)),
        "stopping internal real rejected");
    worker.closeBatch();
    for (int attempt = 0; attempt < 50000 && !fake->submitted.load(); ++attempt)
        std::this_thread::sleep_for(100us);
    expect(fake->submitted.load(), "preparation did not submit the lower copy before the stop");
    DeferredPresentTestAccess::requestStop(worker);
    const auto completion = worker.finish(UINT64_MAX);
    expect(completion && completion->count == 1 && completion->result == VK_SUCCESS &&
        !completion->calls[0].skipped, "a prepared real was abandoned while stopping");
    expect(completion->calls[0].internalPrepared && fake->tryCalls == 1 && fake->submits == 1 &&
        fake->abandons == 0, "a prepared real while stopping was not kept as prepared");
    expect(copyPresents.size() == 1 && copyPresents[0] == std::pair{2u, handle<VkSemaphore>(101)},
        "a prepared real while stopping was not presented with its lower image");
}

// (g) F9b: a preparation tryAcquire error abandons the application image once and settles
// the job: no wait, no second acquire, no present.
void internalRealPreparationErrorAbandonsOnce() {
    auto queue = std::make_shared<DeferredPresentQueue>();
    queue->queue = handle<VkQueue>(7);
    DeferredPresent worker(queue, recordingPresent);
    copyPresents.clear();
    const auto swapchain = handle<VkSwapchainKHR>(11);
    const auto continuation = handle<VkSemaphore>(12);
    uint32_t applicationImage = 2;
    const VkPresentInfoKHR info{.sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR,
        .waitSemaphoreCount = 1, .pWaitSemaphores = &continuation,
        .swapchainCount = 1, .pSwapchains = &swapchain, .pImageIndices = &applicationImage};
    auto fake = std::make_shared<InternalFake>();
    fake->failure = VK_ERROR_OUT_OF_DATE_KHR;
    const auto deadline = DeferredPresent::Clock::now() + 1s;
    expect(worker.beginBatch(1), "failing preparation batch rejected");
    expect(worker.enqueueInternalReal(info, deadline, internalCopy(fake, 2)),
        "failing preparation output rejected");
    worker.closeBatch();
    const auto completion = worker.finish(UINT64_MAX);
    expect(completion && completion->count == 1 && completion->result == VK_ERROR_OUT_OF_DATE_KHR &&
        completion->calls[0].skipped && completion->calls[0].skipReason == DeferredPresent::SkipReason::Error &&
        completion->calls[0].result == VK_ERROR_OUT_OF_DATE_KHR,
        "a preparation error was not carried as an Error skip");
    expect(completion->calls[0].finished < deadline, "a settled preparation waited for its deadline");
    expect(fake->tryCalls == 1 && fake->abandons == 1 && fake->abandonedApplication == 2 &&
        fake->abandonedContinuation == continuation && fake->submits == 0 && copyPresents.empty(),
        "a preparation error did not abandon the application image exactly once without presenting");
}

// (h) F9b: a preparation submit error does not abandon: submitCopyLocked has already freed
// the image. The job is an Error skip with the submit result and the prepared lower index.
void internalRealPreparationSubmitErrorSkipsWithoutAbandon() {
    auto queue = std::make_shared<DeferredPresentQueue>();
    queue->queue = handle<VkQueue>(7);
    DeferredPresent worker(queue, recordingPresent);
    copyPresents.clear();
    const auto swapchain = handle<VkSwapchainKHR>(11);
    const auto continuation = handle<VkSemaphore>(12);
    uint32_t applicationImage = 3;
    const VkPresentInfoKHR info{.sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR,
        .waitSemaphoreCount = 1, .pWaitSemaphores = &continuation,
        .swapchainCount = 1, .pSwapchains = &swapchain, .pImageIndices = &applicationImage};
    auto fake = std::make_shared<InternalFake>();
    fake->lowerIndex = 6;
    fake->submitResult = VK_ERROR_DEVICE_LOST;
    const auto deadline = DeferredPresent::Clock::now() + 1s;
    expect(worker.beginBatch(1), "failing submit batch rejected");
    expect(worker.enqueueInternalReal(info, deadline, internalCopy(fake, 3)),
        "failing submit output rejected");
    worker.closeBatch();
    const auto completion = worker.finish(UINT64_MAX);
    expect(completion && completion->count == 1 && completion->result == VK_ERROR_DEVICE_LOST &&
        completion->calls[0].skipped && completion->calls[0].skipReason == DeferredPresent::SkipReason::Error &&
        completion->calls[0].result == VK_ERROR_DEVICE_LOST && completion->calls[0].imageIndex == 6,
        "a preparation submit error was not carried as an Error skip with its lower index");
    expect(completion->calls[0].finished < deadline, "a settled submit error waited for its deadline");
    expect(fake->tryCalls == 1 && fake->submits == 1 && fake->abandons == 0 && copyPresents.empty(),
        "a preparation submit error abandoned the image, polled again or presented");
}

// (j) D6: the lock-hold split is recorded on the completion's call only with the pacing
// profile. Each field is the longest worker call under queue->mutex for that output.
void internalRealLockSplitIsProfileOnly() {
    for (unsigned mode = 0; mode < 2; ++mode) {
        auto queue = std::make_shared<DeferredPresentQueue>();
        queue->queue = handle<VkQueue>(7);
        DeferredPresent worker(queue, slowRecordingPresent);
        copyPresents.clear();
        const auto swapchain = handle<VkSwapchainKHR>(11);
        const auto continuation = handle<VkSemaphore>(12);
        uint32_t applicationImage = 0;
        const VkPresentInfoKHR info{.sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR,
            .waitSemaphoreCount = 1, .pWaitSemaphores = &continuation,
            .swapchainCount = 1, .pSwapchains = &swapchain, .pImageIndices = &applicationImage};
        auto fake = std::make_shared<InternalFake>();
        fake->slow = true;
        fake->lowerIndex = 5;
        fake->presentWait = handle<VkSemaphore>(102);
        expect(worker.beginBatch(1, {.profile = mode == 1}), "lock split batch rejected");
        expect(worker.enqueueInternalReal(info, DeferredPresent::Clock::now() + 5ms, internalCopy(fake, 0)),
            "lock split internal real rejected");
        worker.closeBatch();
        const auto completion = worker.finish(UINT64_MAX);
        expect(completion && completion->count == 1 && !completion->calls[0].skipped,
            "lock split internal real was skipped or failed");
        const auto& call = completion->calls[0];
        if (mode == 0)
            expect(call.lockAcquireNs == 0 && call.lockSubmitNs == 0 && call.lockPresentNs == 0,
                "the lock-hold split was recorded without the pacing profile");
        else
            expect(call.lockAcquireNs > 0 && call.lockSubmitNs > 0 && call.lockPresentNs > 0,
                "the lock-hold split was not recorded on the completion's call with the pacing profile");
    }
}

// F9c: submitPrivate and the private queue's tail timeline. The fake records what the
// driver would receive for each submit, and returns the result the test scripts.
namespace {
struct PrivateSubmit {
    const VkSubmitInfo* info{};
    VkQueue queue{};
    uint32_t commands{};
    VkFence fence{};
    bool chained{};
    VkStructureType chain{};
    std::vector<VkSemaphore> waits, signals;
    std::vector<uint64_t> waitValues, signalValues;
};
std::vector<PrivateSubmit> privateSubmits;
VkResult privateSubmitResult{VK_SUCCESS};
VkResult VKAPI_CALL recordPrivateSubmit(VkQueue queue, uint32_t count, const VkSubmitInfo* info, VkFence fence) {
    expect(count == 1, "a private submit did not submit exactly one batch");
    PrivateSubmit record;
    record.info = info; record.queue = queue; record.commands = info->commandBufferCount; record.fence = fence;
    record.chained = info->pNext != nullptr;
    if (info->pNext) {
        std::memcpy(&record.chain, info->pNext, sizeof(record.chain));
        if (record.chain == VK_STRUCTURE_TYPE_TIMELINE_SEMAPHORE_SUBMIT_INFO) {
            const auto* timeline = static_cast<const VkTimelineSemaphoreSubmitInfo*>(info->pNext);
            record.waitValues.assign(timeline->pWaitSemaphoreValues,
                timeline->pWaitSemaphoreValues + timeline->waitSemaphoreValueCount);
            record.signalValues.assign(timeline->pSignalSemaphoreValues,
                timeline->pSignalSemaphoreValues + timeline->signalSemaphoreValueCount);
        }
    }
    record.waits.assign(info->pWaitSemaphores, info->pWaitSemaphores + info->waitSemaphoreCount);
    record.signals.assign(info->pSignalSemaphores, info->pSignalSemaphores + info->signalSemaphoreCount);
    privateSubmits.push_back(std::move(record));
    return privateSubmitResult;
}
}

void privateSubmitWithoutTailIsUnchanged() {
    DeferredPresentQueue queue;
    queue.queue = handle<VkQueue>(7);
    privateSubmits.clear(); privateSubmitResult = VK_SUCCESS;
    const std::array waits{handle<VkSemaphore>(21)};
    const std::array signals{handle<VkSemaphore>(22)};
    const VkSubmitInfo info{
        .sType = VK_STRUCTURE_TYPE_SUBMIT_INFO,
        .waitSemaphoreCount = 1, .pWaitSemaphores = waits.data(),
        .signalSemaphoreCount = 1, .pSignalSemaphores = signals.data(),
    };
    expect(submitPrivate(queue, recordPrivateSubmit, info, handle<VkFence>(31)) == VK_SUCCESS,
        "a submit without a tail failed");
    expect(privateSubmits.size() == 1 && privateSubmits[0].info == &info &&
        privateSubmits[0].queue == handle<VkQueue>(7) && privateSubmits[0].fence == handle<VkFence>(31) &&
        !privateSubmits[0].chained && privateSubmits[0].signals == std::vector{handle<VkSemaphore>(22)},
        "a submit without a tail was not passed through unchanged");
    expect(queue.tailNext == 0 && queue.tailSubmitted.load() == 0,
        "a submit without a tail advanced a tail");
}

void privateSubmitAppendsTail() {
    DeferredPresentQueue queue;
    queue.queue = handle<VkQueue>(7);
    queue.tail = handle<VkSemaphore>(90);
    privateSubmits.clear(); privateSubmitResult = VK_SUCCESS;
    // A timeline signal at 5 and a binary signal, with one binary wait.
    const std::array waits{handle<VkSemaphore>(21)};
    const std::array signals{handle<VkSemaphore>(40), handle<VkSemaphore>(41)};
    const std::array signalValues{uint64_t{5}, uint64_t{0}};
    const VkTimelineSemaphoreSubmitInfo timeline{
        .sType = VK_STRUCTURE_TYPE_TIMELINE_SEMAPHORE_SUBMIT_INFO,
        .signalSemaphoreValueCount = 2, .pSignalSemaphoreValues = signalValues.data(),
    };
    const VkSubmitInfo info{
        .sType = VK_STRUCTURE_TYPE_SUBMIT_INFO, .pNext = &timeline,
        .waitSemaphoreCount = 1, .pWaitSemaphores = waits.data(),
        .signalSemaphoreCount = 2, .pSignalSemaphores = signals.data(),
    };
    expect(submitPrivate(queue, recordPrivateSubmit, info, VK_NULL_HANDLE) == VK_SUCCESS,
        "a tailed submit failed");
    expect(privateSubmits.size() == 1, "a tailed submit was not made exactly once");
    const auto& record = privateSubmits.front();
    expect(record.signals == std::vector{handle<VkSemaphore>(40), handle<VkSemaphore>(41), handle<VkSemaphore>(90)} &&
        record.signalValues == std::vector<uint64_t>{5, 0, 1},
        "the tail was not appended after the existing signals with the value tailNext + 1");
    expect(record.waits == std::vector{handle<VkSemaphore>(21)} && record.waitValues.empty(),
        "the wait list of a tailed submit changed");
    expect(queue.tailNext == 1 && queue.tailSubmitted.load() == 1,
        "a successful tailed submit did not advance the tail");

    // Binary-only signals take value 0 and the tail takes the next value.
    const std::array binary{handle<VkSemaphore>(42)};
    const VkSubmitInfo second{
        .sType = VK_STRUCTURE_TYPE_SUBMIT_INFO,
        .signalSemaphoreCount = 1, .pSignalSemaphores = binary.data(),
    };
    expect(submitPrivate(queue, recordPrivateSubmit, second, VK_NULL_HANDLE) == VK_SUCCESS,
        "a binary tailed submit failed");
    expect(privateSubmits.size() == 2 &&
        privateSubmits[1].signals == std::vector{handle<VkSemaphore>(42), handle<VkSemaphore>(90)} &&
        privateSubmits[1].signalValues == std::vector<uint64_t>{0, 2},
        "a binary signal did not take value 0 with the tail at its next value");
    expect(queue.tailNext == 2 && queue.tailSubmitted.load() == 2,
        "the second tailed submit did not advance the tail");

    const std::array many{handle<VkSemaphore>(45), handle<VkSemaphore>(46), handle<VkSemaphore>(47)};
    const VkSubmitInfo larger{.sType = VK_STRUCTURE_TYPE_SUBMIT_INFO,
        .signalSemaphoreCount = 3, .pSignalSemaphores = many.data()};
    expect(submitPrivate(queue, recordPrivateSubmit, larger, VK_NULL_HANDLE) == VK_SUCCESS &&
        privateSubmits.back().signals == std::vector{many[0], many[1], many[2], queue.tail} &&
        privateSubmits.back().signalValues == std::vector<uint64_t>{0, 0, 0, 3},
        "a signal list larger than the fixed worker storage lost its tail");
}

void privateSubmitFailureLeavesTail() {
    DeferredPresentQueue queue;
    queue.queue = handle<VkQueue>(7);
    queue.tail = handle<VkSemaphore>(90);
    privateSubmits.clear();
    const std::array signals{handle<VkSemaphore>(40)};
    const VkSubmitInfo info{
        .sType = VK_STRUCTURE_TYPE_SUBMIT_INFO,
        .signalSemaphoreCount = 1, .pSignalSemaphores = signals.data(),
    };
    privateSubmitResult = VK_ERROR_DEVICE_LOST;
    expect(submitPrivate(queue, recordPrivateSubmit, info, VK_NULL_HANDLE) == VK_ERROR_DEVICE_LOST,
        "a failed tailed submit reported success");
    expect(queue.tailNext == 0 && queue.tailSubmitted.load() == 0,
        "a failed tailed submit advanced the tail");
    privateSubmitResult = VK_SUCCESS;
    expect(submitPrivate(queue, recordPrivateSubmit, info, VK_NULL_HANDLE) == VK_SUCCESS &&
        privateSubmits.size() == 2 && privateSubmits[1].signalValues == std::vector<uint64_t>{0, 1} &&
        queue.tailNext == 1 && queue.tailSubmitted.load() == 1,
        "the retry did not reuse the tail value that was never published");
}

void privateSubmitForeignChainBypassesTail() {
    DeferredPresentQueue queue;
    queue.queue = handle<VkQueue>(7);
    queue.tail = handle<VkSemaphore>(90);
    privateSubmits.clear(); privateSubmitResult = VK_SUCCESS;
    const std::array signals{handle<VkSemaphore>(40)};
    const VkSemaphoreSignalInfo foreign{.sType = VK_STRUCTURE_TYPE_SEMAPHORE_SIGNAL_INFO};
    const VkSubmitInfo withForeign{
        .sType = VK_STRUCTURE_TYPE_SUBMIT_INFO, .pNext = &foreign,
        .signalSemaphoreCount = 1, .pSignalSemaphores = signals.data(),
    };
    expect(submitPrivate(queue, recordPrivateSubmit, withForeign, VK_NULL_HANDLE) == VK_SUCCESS &&
        privateSubmits.size() == 1 && privateSubmits[0].info == &withForeign &&
        privateSubmits[0].signals == std::vector{handle<VkSemaphore>(40)},
        "a foreign pNext chain was not submitted unchanged");
    // A timeline whose own pNext is set is not understood either.
    const std::array nestedValues{uint64_t{3}};
    const VkTimelineSemaphoreSubmitInfo nested{
        .sType = VK_STRUCTURE_TYPE_TIMELINE_SEMAPHORE_SUBMIT_INFO, .pNext = &foreign,
        .signalSemaphoreValueCount = 1, .pSignalSemaphoreValues = nestedValues.data(),
    };
    const VkSubmitInfo withNested{
        .sType = VK_STRUCTURE_TYPE_SUBMIT_INFO, .pNext = &nested,
        .signalSemaphoreCount = 1, .pSignalSemaphores = signals.data(),
    };
    expect(submitPrivate(queue, recordPrivateSubmit, withNested, VK_NULL_HANDLE) == VK_SUCCESS &&
        privateSubmits.size() == 2 && privateSubmits[1].info == &withNested &&
        privateSubmits[1].signals == std::vector{handle<VkSemaphore>(40)},
        "a timeline with its own pNext was not submitted unchanged");
    expect(queue.tailNext == 0 && queue.tailSubmitted.load() == 0,
        "an unsupported chain advanced the tail");
}

// D7b: true when no history record was written.
bool historyUnwritten(const DeferredPresentQueue& queue) {
    if (queue.recentNext != 0) return false;
    for (const auto& record : queue.recent)
        if (record.tail != 0) return false;
    return true;
}

// D7b: with history set, a successful tailed submit writes one record with its tail value,
// tag and wait count. Entries are written at recentNext % 16, so the 17th submit wraps to slot 0.
// D7c: the record also carries the tag's skip reason and source ordinal.
void privateSubmitRecordsHistory() {
    DeferredPresentQueue queue;
    queue.queue = handle<VkQueue>(7);
    queue.tail = handle<VkSemaphore>(90);
    queue.history = true;
    privateSubmits.clear(); privateSubmitResult = VK_SUCCESS;
    const std::array waits{handle<VkSemaphore>(21), handle<VkSemaphore>(23)};
    const std::array signals{handle<VkSemaphore>(40)};
    const VkSubmitInfo info{
        .sType = VK_STRUCTURE_TYPE_SUBMIT_INFO,
        .waitSemaphoreCount = 2, .pWaitSemaphores = waits.data(),
        .signalSemaphoreCount = 1, .pSignalSemaphores = signals.data(),
    };
    const SubmitTag copy{.kind = submitKindCopy, .applicationIndex = 3, .lowerIndex = 1, .source = 42};
    expect(submitPrivate(queue, recordPrivateSubmit, info, handle<VkFence>(31), copy) == VK_SUCCESS,
        "a tagged submit with history failed");
    expect(queue.recentNext == 1 && queue.recent[0].tail == 1 &&
        queue.recent[0].kind == submitKindCopy && queue.recent[0].applicationIndex == 3 &&
        queue.recent[0].lowerIndex == 1 && queue.recent[0].waits == 2 &&
        queue.recent[0].fence == handle<VkFence>(31),
        "a successful submit did not write one record with its tail value, tag and wait count");
    expect(queue.recent[0].reason == 0 && queue.recent[0].source == 42,
        "a copy record did not carry its tag's source with no skip reason");
    for (size_t slot = 1; slot < queue.recent.size(); ++slot)
        expect(queue.recent[slot].tail == 0, "a successful submit wrote more than one record");

    // D7c: a generated skip records its reason and its batch ordinal.
    const SubmitTag skip{.kind = submitKindGeneratedSkip, .applicationIndex = UINT32_MAX,
        .lowerIndex = UINT32_MAX, .reason = static_cast<uint8_t>(DeferredPresent::SkipReason::Acquire),
        .source = 43};
    expect(submitPrivate(queue, recordPrivateSubmit, info, VK_NULL_HANDLE, skip) == VK_SUCCESS &&
        queue.recentNext == 2 && queue.recent[1].tail == 2 &&
        queue.recent[1].kind == submitKindGeneratedSkip &&
        queue.recent[1].reason == static_cast<uint8_t>(DeferredPresent::SkipReason::Acquire) &&
        queue.recent[1].source == 43,
        "a generated skip did not record its skip reason and source");

    // An untagged submit records unknown with no indices, reason or source. The 17th submit
    // overwrites slot 0.
    for (uint32_t submitted = 3; submitted <= 17; ++submitted)
        expect(submitPrivate(queue, recordPrivateSubmit, info, VK_NULL_HANDLE) == VK_SUCCESS,
            "an untagged submit with history failed");
    expect(queue.recentNext == 17 && queue.recent[0].tail == 17 &&
        queue.recent[0].kind == submitKindUnknown && queue.recent[0].applicationIndex == UINT32_MAX &&
        queue.recent[0].lowerIndex == UINT32_MAX && queue.recent[0].fence == VK_NULL_HANDLE &&
        queue.recent[0].reason == 0 && queue.recent[0].source == 0 &&
        queue.recent[1].tail == 2 && queue.recent[1].kind == submitKindGeneratedSkip &&
        queue.recent[1].source == 43,
        "the history did not wrap at recentNext % 16 with the newest record in its slot");
}

// D7c: the probe names skip reasons in SkipReason order, and an unknown value has its own name.
void skipReasonNamesFollowEnumOrder() {
    const std::array<const char*, 8> expected{
        "none", "readiness", "stopping", "expedite", "giveup", "acquire", "mailbox", "error"};
    for (size_t reason = 0; reason < expected.size(); ++reason)
        expect(std::strcmp(DeferredPresent::skipReasonName(static_cast<uint8_t>(reason)), expected[reason]) == 0,
            "a skip reason name is not in SkipReason order");
    expect(std::strcmp(DeferredPresent::skipReasonName(200), "unknown") == 0,
        "an out-of-range skip reason has no unknown name");
}

// D7b: a failed submit writes no history record, and the next successful one takes its slot.
void privateSubmitHistoryIgnoresFailure() {
    DeferredPresentQueue queue;
    queue.queue = handle<VkQueue>(7);
    queue.tail = handle<VkSemaphore>(90);
    queue.history = true;
    privateSubmits.clear();
    const std::array signals{handle<VkSemaphore>(40)};
    const VkSubmitInfo info{
        .sType = VK_STRUCTURE_TYPE_SUBMIT_INFO,
        .signalSemaphoreCount = 1, .pSignalSemaphores = signals.data(),
    };
    const SubmitTag release{.kind = submitKindRelease, .applicationIndex = 2};
    privateSubmitResult = VK_ERROR_DEVICE_LOST;
    expect(submitPrivate(queue, recordPrivateSubmit, info, VK_NULL_HANDLE, release) == VK_ERROR_DEVICE_LOST,
        "a failed tagged submit reported success");
    expect(historyUnwritten(queue), "a failed submit wrote a history record");
    privateSubmitResult = VK_SUCCESS;
    expect(submitPrivate(queue, recordPrivateSubmit, info, VK_NULL_HANDLE, release) == VK_SUCCESS &&
        queue.recentNext == 1 && queue.recent[0].tail == 1 && queue.recent[0].kind == submitKindRelease &&
        queue.recent[0].applicationIndex == 2,
        "the retry after a failed submit did not record the release in slot 0");
}

// D7b: without history, a successful submit writes nothing and the tail still advances.
void privateSubmitWithoutHistoryRecordsNothing() {
    DeferredPresentQueue queue;
    queue.queue = handle<VkQueue>(7);
    queue.tail = handle<VkSemaphore>(90);
    privateSubmits.clear(); privateSubmitResult = VK_SUCCESS;
    const std::array signals{handle<VkSemaphore>(40)};
    const VkSubmitInfo info{
        .sType = VK_STRUCTURE_TYPE_SUBMIT_INFO,
        .signalSemaphoreCount = 1, .pSignalSemaphores = signals.data(),
    };
    const SubmitTag copy{.kind = submitKindCopy, .applicationIndex = 3, .lowerIndex = 1};
    expect(submitPrivate(queue, recordPrivateSubmit, info, VK_NULL_HANDLE, copy) == VK_SUCCESS &&
        queue.tailNext == 1, "a submit without history did not succeed and advance the tail");
    expect(historyUnwritten(queue), "a submit without history wrote a history record");
}

void generatedCopyAddsPrivateTail() {
    auto queue = std::make_shared<DeferredPresentQueue>();
    queue->queue = handle<VkQueue>(7);
    queue->tail = handle<VkSemaphore>(90);
    DeferredPresent worker(queue, recordingPresent);
    privateSubmits.clear(); copyPresents.clear(); copyAcquireCalls = 0;
    copyAcquireResult = VK_SUCCESS; copyAcquireImage = 2; privateSubmitResult = VK_SUCCESS;
    const auto swapchain = handle<VkSwapchainKHR>(11);
    const auto realWait = handle<VkSemaphore>(12);
    uint32_t realImage = 4;
    const VkPresentInfoKHR realInfo{.sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR,
        .waitSemaphoreCount = 1, .pWaitSemaphores = &realWait,
        .swapchainCount = 1, .pSwapchains = &swapchain, .pImageIndices = &realImage};
    auto copy = generatedCopy();
    copy.submit = recordPrivateSubmit;
    const auto deadline = DeferredPresent::Clock::now();
    expect(worker.beginBatch(2), "tailed generated copy batch rejected");
    expect(worker.enqueueGeneratedCopy(swapchain, nullptr, deadline, copy), "tailed generated copy rejected");
    expect(worker.enqueue(realInfo, deadline + 1ms), "real output rejected after tailed generated copy");
    worker.closeBatch();
    const auto completion = worker.finish(UINT64_MAX);
    expect(completion && completion->count == 2 && completion->result == VK_SUCCESS &&
        !completion->calls[0].skipped && !completion->calls[1].skipped,
        "tailed generated copy was skipped or changed the batch result");
    expect(privateSubmits.size() == 1, "tailed generated copy was not submitted exactly once");
    const auto& submit = privateSubmits.front();
    expect(submit.queue == handle<VkQueue>(7) && submit.commands == 1 && submit.fence == handle<VkFence>(64) &&
        submit.waits == std::vector{handle<VkSemaphore>(61), handle<VkSemaphore>(62)} &&
        submit.signals == std::vector{handle<VkSemaphore>(72), handle<VkSemaphore>(63), handle<VkSemaphore>(90)} &&
        submit.signalValues == std::vector<uint64_t>{0, 0, 1},
        "tailed generated copy did not append the tail after its present and continuation signals");
    expect(queue->tailNext == 1 && queue->tailSubmitted.load() == 1,
        "tailed generated copy did not advance the tail");
    expect(copyPresents.size() == 2 && copyPresents[0] == std::pair{2u, handle<VkSemaphore>(72)} &&
        copyPresents[1] == std::pair{4u, realWait},
        "tailed generated copy changed the presentation order");
}

void generatedSkipAddsPrivateTail() {
    auto queue = std::make_shared<DeferredPresentQueue>();
    queue->queue = handle<VkQueue>(7);
    queue->tail = handle<VkSemaphore>(90);
    DeferredPresent worker(queue, recordingPresent);
    privateSubmits.clear(); copyPresents.clear(); copyAcquireCalls = 0;
    copyAcquireResult = VK_NOT_READY; privateSubmitResult = VK_SUCCESS;
    const auto swapchain = handle<VkSwapchainKHR>(11);
    const auto realWait = handle<VkSemaphore>(12);
    uint32_t realImage = 4;
    const VkPresentInfoKHR realInfo{.sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR,
        .waitSemaphoreCount = 1, .pWaitSemaphores = &realWait,
        .swapchainCount = 1, .pSwapchains = &swapchain, .pImageIndices = &realImage};
    auto copy = generatedCopy();
    copy.submit = recordPrivateSubmit;
    const auto deadline = DeferredPresent::Clock::now();
    expect(worker.beginBatch(2), "tailed skip batch rejected");
    expect(worker.enqueueGeneratedCopy(swapchain, nullptr, deadline, copy), "tailed skip copy rejected");
    expect(worker.enqueue(realInfo, deadline + 1ms), "real output rejected after tailed skip");
    worker.closeBatch();
    const auto completion = worker.finish(UINT64_MAX);
    expect(completion && completion->count == 2 && completion->calls[0].skipped &&
        completion->calls[0].result == VK_SUCCESS && !completion->calls[1].skipped,
        "tailed skip was not a successful skip ahead of the real output");
    expect(privateSubmits.size() == 1, "tailed skip was not submitted exactly once");
    const auto& submit = privateSubmits.front();
    expect(submit.commands == 0 && submit.fence == handle<VkFence>(64) &&
        submit.waits == std::vector{handle<VkSemaphore>(62)} &&
        submit.signals == std::vector{handle<VkSemaphore>(63), handle<VkSemaphore>(90)} &&
        submit.signalValues == std::vector<uint64_t>{0, 1},
        "tailed skip did not signal the continuation with the tail");
    expect(queue->tailNext == 1 && queue->tailSubmitted.load() == 1,
        "tailed skip did not advance the tail");
    expect(copyPresents.size() == 1 && copyPresents[0] == std::pair{4u, realWait},
        "tailed skip presented the skipped image or lost the real output");
    copyAcquireResult = VK_SUCCESS;
}

// D7d: true when no lower record was written.
bool lowerUnwritten(const DeferredPresentQueue& queue) {
    if (queue.lowerNext != 0) return false;
    for (const auto& record : queue.lower)
        if (record.startNs != 0) return false;
    return true;
}

// D7d: noteLower writes nothing without history. With history it writes one record with the current
// tail value, and the 25th record wraps into slot 0 of the 24 entries.
void lowerRecordsFollowHistory() {
    DeferredPresentQueue queue;
    queue.queue = handle<VkQueue>(7);
    const auto swapchain = handle<VkSwapchainKHR>(11);
    queue.noteLower(lowerOpPresentReal, swapchain, 3, VK_SUCCESS, 42, 100, 150);
    expect(lowerUnwritten(queue), "a lower record was written without history");
    queue.history = true;
    queue.tailNext = 5;
    queue.noteLower(lowerOpPresentReal, swapchain, 3, VK_SUCCESS, 42, 100, 150);
    const LowerRecord& first = queue.lower[0];
    expect(queue.lowerNext == 1 && first.tail == 5 && first.op == lowerOpPresentReal &&
        first.lowerIndex == 3 && first.source == 42 && first.swapchain == 11 &&
        first.result == VK_SUCCESS && first.startNs == 100 && first.endNs == 150,
        "a noted lower call did not record its op, lower index, source, swapchain, tail and times");
    for (int64_t start = 101; start <= 124; ++start)
        queue.noteLower(lowerOpAcquireReal, swapchain, UINT32_MAX, VK_SUCCESS, 0, start, start + 1);
    expect(queue.lowerNext == 25 && queue.lower[0].startNs == 124 && queue.lower[1].startNs == 101 &&
        queue.lower[0].op == lowerOpAcquireReal,
        "the 25th lower record did not wrap into slot 0");
}

// D7d: beginCall and endCall set and clear the in-flight op, and do nothing without history.
void inFlightCallFollowsHistory() {
    DeferredPresentQueue queue;
    queue.beginCall(lowerOpPresentReal, 3);
    expect(queue.callOp.load() == lowerOpNone, "an in-flight call was noted without history");
    queue.history = true;
    queue.beginCall(lowerOpPresentReal, 3);
    expect(queue.callOp.load() == lowerOpPresentReal && queue.callLower.load() == 3 &&
        queue.callSinceNs.load() > 0, "beginCall did not set the op, lower index and start");
    queue.endCall();
    expect(queue.callOp.load() == lowerOpNone, "endCall did not clear the in-flight op");
}

// D7d: a synchronous present reaches the queue either way. With history it leaves one
// lowerOpPresentSync record with its lower index and swapchain, and no call in flight.
void synchronousPresentIsNoted() {
    DeferredPresentQueue queue;
    queue.queue = handle<VkQueue>(7);
    const auto swapchain = handle<VkSwapchainKHR>(11);
    const auto wait = handle<VkSemaphore>(12);
    uint32_t image = 4;
    const VkPresentInfoKHR info{.sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR,
        .waitSemaphoreCount = 1, .pWaitSemaphores = &wait,
        .swapchainCount = 1, .pSwapchains = &swapchain, .pImageIndices = &image};
    copyPresents.clear();
    expect(queue.presentNow(recordingPresent, info) == VK_SUCCESS && copyPresents.size() == 1 &&
        copyPresents[0] == std::pair{4u, wait}, "a synchronous present did not reach the queue");
    expect(lowerUnwritten(queue), "a synchronous present was noted without history");
    queue.history = true;
    expect(queue.presentNow(recordingPresent, info) == VK_SUCCESS && copyPresents.size() == 2 &&
        copyPresents[1] == std::pair{4u, wait}, "a noted synchronous present did not reach the queue");
    const LowerRecord& record = queue.lower[0];
    expect(queue.lowerNext == 1 && record.op == lowerOpPresentSync && record.lowerIndex == 4 &&
        record.swapchain == 11 && record.source == 0 && record.result == VK_SUCCESS &&
        record.startNs > 0 && record.endNs >= record.startNs && queue.callOp.load() == lowerOpNone,
        "a synchronous present did not record one lowerOpPresentSync entry");
}

// D7d: a generated output and an internal real output each leave one lower record, with their
// lower index and source, when history is set. Without history nothing is recorded.
void presentsAreNotedWithHistory() {
    for (const bool history : {false, true}) {
        auto queue = std::make_shared<DeferredPresentQueue>();
        queue->queue = handle<VkQueue>(7);
        queue->history = history;
        DeferredPresent worker(queue, recordingPresent);
        copyPresents.clear();
        const auto swapchain = handle<VkSwapchainKHR>(11);
        const auto generatedWait = handle<VkSemaphore>(12);
        const auto realWait = handle<VkSemaphore>(13);
        uint32_t generatedImage = 5;
        uint32_t realImage = 4;
        const VkPresentInfoKHR generatedInfo{.sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR,
            .waitSemaphoreCount = 1, .pWaitSemaphores = &generatedWait,
            .swapchainCount = 1, .pSwapchains = &swapchain, .pImageIndices = &generatedImage};
        const VkPresentInfoKHR realInfo{.sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR,
            .waitSemaphoreCount = 1, .pWaitSemaphores = &realWait,
            .swapchainCount = 1, .pSwapchains = &swapchain, .pImageIndices = &realImage};
        auto fake = std::make_shared<InternalFake>();
        fake->lowerIndex = 6;
        fake->presentWait = handle<VkSemaphore>(95);
        DeferredPresent::Readiness ready;
        ready.source = 77;
        const auto deadline = DeferredPresent::Clock::now();
        expect(worker.beginBatch(2, ready), "noted batch rejected");
        expect(worker.enqueue(generatedInfo, deadline, true), "noted generated output rejected");
        expect(worker.enqueueInternalReal(realInfo, deadline, internalCopy(fake, 1)),
            "noted internal real output rejected");
        worker.closeBatch();
        const auto completion = worker.finish(UINT64_MAX);
        expect(completion && completion->count == 2 && completion->result == VK_SUCCESS,
            "noted batch was skipped or failed");
        expect(copyPresents.size() == 2 && copyPresents[0] == std::pair{5u, generatedWait} &&
            copyPresents[1] == std::pair{6u, handle<VkSemaphore>(95)},
            "noted outputs were not presented once each with their lower image and wait");
        if (!history) {
            expect(lowerUnwritten(*queue), "outputs were noted without history");
            continue;
        }
        expect(queue->lowerNext == 2, "noted outputs did not leave one record each");
        const LowerRecord& generated = queue->lower[0];
        const LowerRecord& real = queue->lower[1];
        expect(generated.op == lowerOpPresentGenerated && generated.lowerIndex == 5 &&
            generated.source == 77 && generated.swapchain == 11 && generated.result == VK_SUCCESS,
            "the generated output record lacks its op, lower index, source or swapchain");
        expect(real.op == lowerOpPresentReal && real.lowerIndex == 6 &&
            real.source == 77 && real.swapchain == 11 && real.result == VK_SUCCESS,
            "the internal real record lacks its op, lower index, source or swapchain");
    }
}

namespace {
// One lower image pool shared by generated and internal-real callbacks. These
// tests measure outstanding acquisitions, submission times and lower order.
struct PreparedPool {
    uint32_t next{}, held{}, peak{};
    unsigned attempts{}, misses{};
    bool failAcquire{}, failSubmit{};
    VkFence acquireFence{};
    unsigned acquireFencePolls{}, acquireFenceResets{};
    VkResult presentResult{VK_SUCCESS};
    std::vector<uint32_t> order;
    std::vector<DeferredPresent::Clock::time_point> acquiredAt, copiedAt;
    std::atomic_uint submitted{};
    std::atomic_bool holdSubmission{}, releaseSubmission{};
};
PreparedPool* preparedPool{};
VkResult poolAcquire(uint32_t* image) {
    auto& pool = *preparedPool;
    ++pool.attempts;
    if (pool.failAcquire) return VK_ERROR_OUT_OF_DATE_KHR;
    if (pool.misses) { --pool.misses; return VK_NOT_READY; }
    *image = pool.next++;
    ++pool.held;
    pool.peak = std::max(pool.peak, pool.held);
    expect(pool.held <= workerHeldLowerImages, "the worker held more than one lower image");
    pool.acquiredAt.push_back(DeferredPresent::Clock::now());
    return VK_SUCCESS;
}
VkResult VKAPI_CALL preparedAcquire(VkDevice, VkSwapchainKHR, uint64_t timeout,
        VkSemaphore, VkFence fence, uint32_t* image) {
    expect(timeout == 0, "early generated acquire blocked");
    preparedPool->acquireFence = fence;
    return poolAcquire(image);
}
VkResult VKAPI_CALL preparedSubmit(VkQueue queue, uint32_t count, const VkSubmitInfo* info, VkFence fence) {
    if (preparedPool->failSubmit && info->commandBufferCount) {
        preparedPool->failSubmit = false;
        return VK_ERROR_DEVICE_LOST;
    }
    const auto result = copySubmit(queue, count, info, fence);
    preparedPool->copiedAt.push_back(DeferredPresent::Clock::now());
    ++preparedPool->submitted;
    if (preparedPool->holdSubmission.load()) {
        const auto limit = DeferredPresent::Clock::now() + 2s;
        while (!preparedPool->releaseSubmission.load() && DeferredPresent::Clock::now() < limit)
            std::this_thread::sleep_for(100us);
        expect(preparedPool->releaseSubmission.load(), "test did not release the preparation callback");
    }
    return result;
}
VkResult VKAPI_CALL preparedPresent(VkQueue, const VkPresentInfoKHR* info) {
    auto& pool = *preparedPool;
    expect(pool.held > 0, "prepared present returned an unacquired lower image");
    --pool.held;
    pool.order.push_back(info->pImageIndices[0]);
    return pool.presentResult;
}
VkResult poolRealAcquire(void*, uint32_t* image, LowerPoll* poll) {
    const VkResult result = poolAcquire(image);
    reportPoll(poll, result == VK_SUCCESS ? LowerPoll::Acquired : result < 0 ? LowerPoll::Error : LowerPoll::Acquire);
    return result;
}
VkResult poolRealSubmit(void*, VkQueue, uint32_t, uint32_t, VkSemaphore, VkSemaphore* wait) {
    *wait = handle<VkSemaphore>(100);
    return VK_SUCCESS;
}
VkResult poolRealAbandon(void*, VkQueue, uint32_t, VkSemaphore) { return VK_SUCCESS; }
DeferredPresent::GeneratedCopy preparedCopy() {
    auto copy = generatedCopy();
    copy.acquire = preparedAcquire;
    copy.submit = preparedSubmit;
    copy.internalImages = true;
    copy.imageCount = 8;
    for (uint32_t i = 0; i < copy.imageCount; ++i) {
        copy.copies[i] = handle<VkCommandBuffer>(80 + i);
        copy.presentWaits[i] = handle<VkSemaphore>(70 + i);
    }
    return copy;
}

// At 2x, 3x and 4x only the next output is prepared. Each lower present returns
// its image before the next acquire; the following internal real uses that pool.
void generatedPreparedOrderAndBudget() {
    for (const size_t multiplier : {2u, 3u, 4u}) {
        auto pool = std::make_shared<PreparedPool>();
        preparedPool = pool.get();
        copySubmits.clear();
        auto queue = std::make_shared<DeferredPresentQueue>();
        queue->queue = handle<VkQueue>(7);
        DeferredPresent worker(queue, preparedPresent);
        const auto swapchain = handle<VkSwapchainKHR>(11);
        const auto wait = handle<VkSemaphore>(12);
        const uint32_t image = 4;
        const VkPresentInfoKHR real{.sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR,
            .waitSemaphoreCount = 1, .pWaitSemaphores = &wait,
            .swapchainCount = 1, .pSwapchains = &swapchain, .pImageIndices = &image};
        const auto first = DeferredPresent::Clock::now() + 60ms;
        expect(worker.beginBatch(multiplier, {.overlap = true, .outputInterval = 10ms}),
            "prepared multiplier batch rejected");
        for (size_t i = 0; i + 1 < multiplier; ++i)
            expect(worker.enqueueGeneratedCopy(swapchain, nullptr, first + 10ms * i, preparedCopy()),
                "prepared generated output rejected");
        const DeferredPresent::InternalRealCopy realCopy{.owner = pool, .tryAcquire = poolRealAcquire,
            .submit = poolRealSubmit, .abandon = poolRealAbandon};
        expect(worker.enqueueInternalReal(real, first + 10ms * (multiplier - 1), realCopy),
            "prepared internal real rejected");
        worker.closeBatch();
        const auto done = worker.finish(UINT64_MAX);
        expect(done && done->count == multiplier && done->result == VK_SUCCESS,
            "prepared multiplier batch failed");
        expect(done->readyAt == DeferredPresent::Clock::time_point{} &&
            done->slack == DeferredPresent::Clock::duration{},
            "a batch without a readiness wait reported readiness or margin data");
        expect(pool->held == 0 && pool->peak <= 2 && pool->order.size() == multiplier,
            "prepared multiplier batch leaked or over-acquired images");
        for (size_t i = 0; i < multiplier; ++i) {
            expect(pool->order[i] == i && !done->calls[i].skipped,
                "prepared lower outputs changed order");
            if (i + 1 < multiplier)
                expect(done->calls[i].generatedPrepared &&
                    pool->copiedAt[i] < done->calls[i].scheduled &&
                    done->calls[i].started >= done->calls[i].scheduled,
                    "generated copy was not submitted before its unchanged present slot");
        }
        expect(copySubmits.size() == multiplier - 1,
            "prepared generated work was submitted more than once");
    }
}

// A failed early acquire must not consume staged work. The existing deadline
// acquire then submits exactly once. The direct and non-overlap gates do not try early.
void generatedPreparationFallbackAndGates(bool disabled = false) {
    for (unsigned mode = disabled ? 3 : 0; mode < (disabled ? 4u : 3u); ++mode) {
        PreparedPool pool;
        preparedPool = &pool;
        if (mode == 0) pool.misses = 1;
        copySubmits.clear();
        auto queue = std::make_shared<DeferredPresentQueue>();
        queue->queue = handle<VkQueue>(7);
        DeferredPresent worker(queue, preparedPresent);
        auto copy = preparedCopy();
        if (mode == 1) copy.internalImages = false;
        const auto due = DeferredPresent::Clock::now() + 60ms;
        expect(worker.beginBatch(1, {.overlap = mode != 2, .profile = mode == 0}), "fallback batch rejected");
        expect(worker.enqueueGeneratedCopy(handle<VkSwapchainKHR>(11), nullptr, due, copy),
            "fallback generated output rejected");
        worker.closeBatch();
        const auto done = worker.finish(UINT64_MAX);
        expect(done && done->count == 1 && !done->calls[0].skipped &&
            !done->calls[0].generatedPrepared && pool.held == 0 &&
            pool.attempts == (mode == 0 ? 2u : 1u) && copySubmits.size() == 1 &&
            pool.acquiredAt[0] >= due, "fallback or preparation gate changed deadline delivery");
        const auto& call = done->calls[0];
        if (mode == 0)
            expect(call.copyAcquireReturned >= due && call.copyAcquireReturned <= call.copySubmitStarted &&
                call.copySubmitStarted <= call.copySubmitReturned && call.copySubmitReturned <= call.started,
                "fallback timestamps must identify the acquire that returned an image and the submitted copy");
        else
            expect(call.copyAcquireReturned == DeferredPresent::Clock::time_point{} &&
                call.copySubmitStarted == DeferredPresent::Clock::time_point{} &&
                call.copySubmitReturned == DeferredPresent::Clock::time_point{},
                "disabled profiling recorded generated copy timestamps");
    }
}
// Retirement drains the worker before resources die (the destructor is that
// drain). An out-of-date lower present still consumes the prepared image once.
void generatedPreparedRetirement() {
    PreparedPool pool;
    preparedPool = &pool;
    pool.presentResult = VK_ERROR_OUT_OF_DATE_KHR;
    copySubmits.clear();
    {
        auto queue = std::make_shared<DeferredPresentQueue>();
        queue->queue = handle<VkQueue>(7);
        DeferredPresent worker(queue, preparedPresent);
        expect(worker.beginBatch(1, {.overlap = true}), "retiring batch rejected");
        expect(worker.enqueueGeneratedCopy(handle<VkSwapchainKHR>(11), nullptr,
            DeferredPresent::Clock::now() + 60ms, preparedCopy()), "retiring copy rejected");
        worker.closeBatch();
        const auto limit = DeferredPresent::Clock::now() + 2s;
        while (!pool.submitted.load() && DeferredPresent::Clock::now() < limit)
            std::this_thread::sleep_for(100us);
        expect(pool.submitted.load() == 1, "retirement did not reach early preparation");
    }
    expect(pool.held == 0 && pool.order.size() == 1 && copySubmits.size() == 1,
        "retirement lost or duplicated a prepared image");
}
void generatedPreparedStop() {
    PreparedPool pool;
    pool.holdSubmission = true;
    preparedPool = &pool;
    copySubmits.clear();
    auto queue = std::make_shared<DeferredPresentQueue>();
    queue->queue = handle<VkQueue>(7);
    DeferredPresent worker(queue, preparedPresent);
    const auto due = DeferredPresent::Clock::now() + 2s;
    expect(worker.beginBatch(1, {.latestOutput = due, .overlap = true}), "stop batch rejected");
    expect(worker.enqueueGeneratedCopy(handle<VkSwapchainKHR>(11), nullptr,
        due, preparedCopy()), "stop copy rejected");
    worker.closeBatch();
    const auto limit = DeferredPresent::Clock::now() + 2s;
    while (!pool.submitted.load() && DeferredPresent::Clock::now() < limit)
        std::this_thread::sleep_for(100us);
    expect(pool.submitted.load() == 1, "stop did not reach early preparation");
    DeferredPresentTestAccess::requestStop(worker);
    pool.releaseSubmission = true;
    const auto done = worker.finish(1'000'000'000);
    expect(done && done->count == 1 && done->calls[0].generatedPrepared &&
        !done->calls[0].skipped && pool.held == 0 && pool.order.size() == 1 && copySubmits.size() == 1,
        "stop stranded a prepared image or failed to finish");
}
// Errors must consume the staging/continuation contract once without retrying
// an acquire or submitting a failed copy twice.
void generatedPreparationErrors() {
    for (const bool submitFailure : {false, true}) {
        PreparedPool pool;
        preparedPool = &pool;
        pool.failAcquire = !submitFailure;
        pool.failSubmit = submitFailure;
        copySubmits.clear();
        auto queue = std::make_shared<DeferredPresentQueue>();
        queue->queue = handle<VkQueue>(7);
        DeferredPresent worker(queue, preparedPresent);
        expect(worker.beginBatch(1, {.overlap = true}), "error preparation batch rejected");
        expect(worker.enqueueGeneratedCopy(handle<VkSwapchainKHR>(11), nullptr,
            DeferredPresent::Clock::now() + 60ms, preparedCopy()), "error preparation rejected");
        worker.closeBatch();
        const auto done = worker.finish(UINT64_MAX);
        expect(done && done->count == 1 && done->calls[0].skipped && done->result < 0 &&
            pool.attempts == 1 && pool.order.empty() && copySubmits.size() == 1 &&
            copySubmits[0].count == 0 && copySubmits[0].waits == (submitFailure ? 2u : 1u) &&
            copySubmits[0].signals == 1, "early error retried or double-consumed staged work");
        // As in the old submit-error path, device-loss cleanup owns the acquired
        // lower image when no copy could be submitted; no present waits on it.
    }
}
}

namespace {
// L2 (low_latency): readiness at a simulated instant. The wait returns once the value's instant has
// passed, within its timeout, and otherwise times out at the timeout.
std::array<DeferredPresent::Clock::time_point, 3> simulatedReady{};
VkResult VKAPI_CALL readyAtInstant(VkDevice, const VkSemaphoreWaitInfo* info, uint64_t timeout) {
    const auto ready = simulatedReady.at(info->pValues[0]);
    const auto limit = DeferredPresent::Clock::now() + std::chrono::nanoseconds(static_cast<int64_t>(timeout));
    if (ready > limit) {
        std::this_thread::sleep_until(limit);
        return VK_TIMEOUT;
    }
    std::this_thread::sleep_until(ready);
    return VK_SUCCESS;
}
struct ReleasedPair {
    std::optional<DeferredPresent::Completion> first, second;
    DeferredPresent::Clock::time_point start{};
};
// Batch A is ready 10 ms after the start and batch B `readyB` after it.
// B is admitted while A is still outputting and can start with generated copies.
ReleasedPair releasedPair(const bool justInTime, const std::chrono::milliseconds readyB,
        const bool generated = false,
        const bool batchHold = true, const bool acquireAtDeadline = false,
        const size_t secondCount = 2, const std::chrono::milliseconds interval = 8ms,
        const PFN_vkAcquireNextImageKHR secondGeneratedAcquire = copyAcquire) {
    auto queue = std::make_shared<DeferredPresentQueue>();
    queue->queue = handle<VkQueue>(7);
    VkSwapchainKHR swapchain = handle<VkSwapchainKHR>(11);
    VkSemaphore wait = handle<VkSemaphore>(12);
    uint32_t image = 0;
    VkPresentInfoKHR info{.sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR,
        .waitSemaphoreCount = 1, .pWaitSemaphores = &wait,
        .swapchainCount = 1, .pSwapchains = &swapchain, .pImageIndices = &image};
    DeferredPresent worker(queue, timedPresent);
    ReleasedPair pair;
    pair.start = DeferredPresent::Clock::now();
    simulatedReady[1] = pair.start + 10ms;
    simulatedReady[2] = pair.start + readyB;
    if (generated) {
        copySubmits.clear();
        copyAcquireResult = VK_SUCCESS;
        copyAcquireImage = 2;
    }
    expect(worker.beginBatch(2, {.device = handle<VkDevice>(21), .semaphore = handle<VkSemaphore>(31),
            .value = 1, .wait = readyAtInstant, .deadline = pair.start + 1s, .overlap = true,
            .justInTime = justInTime, .batchHold = batchHold, .outputInterval = interval}),
        "first released batch rejected");
    expect(worker.enqueue(info, pair.start), "first released batch's first output rejected");
    image = 1;
    expect(worker.enqueue(info, pair.start + interval), "first released batch's second output rejected");
    worker.closeBatch();
    expect(worker.beginBatch(secondCount, {.device = handle<VkDevice>(21), .semaphore = handle<VkSemaphore>(31),
            .value = 2, .wait = readyAtInstant, .deadline = pair.start + 1s, .overlap = true,
            .justInTime = justInTime, .batchHold = batchHold, .acquireAtDeadline = acquireAtDeadline,
            .outputInterval = interval, .profile = acquireAtDeadline}),
        "second released batch rejected while the first was outputting");
    if (generated) {
        auto copy = generatedCopy();
        copy.internalImages = true;
        for (size_t index = 0; index + 1 < secondCount; ++index) {
            copy.acquire = index == 1 ? secondGeneratedAcquire : copyAcquire;
            expect(worker.enqueueGeneratedCopy(swapchain, nullptr, pair.start + interval * static_cast<int64_t>(index),
                copy), "second released batch's generated output rejected");
        }
    } else {
        image = 2;
        expect(worker.enqueue(info, pair.start), "second released batch's first output rejected");
    }
    image = 3;
    expect(worker.enqueue(info, pair.start + interval * static_cast<int64_t>(secondCount - 1)),
        "second released batch's real output rejected");
    worker.closeBatch();
    pair.first = worker.finish(UINT64_MAX);
    pair.second = worker.finish(UINT64_MAX);
    return pair;
}
bool releasedPairCompleted(const ReleasedPair& pair) {
    return pair.first && pair.second && pair.first->count == 2 && pair.second->count == 2 &&
        !pair.first->calls[0].skipped && !pair.first->calls[1].skipped &&
        !pair.second->calls[0].skipped && !pair.second->calls[1].skipped;
}
// The chain (worker run(): previousScheduled + interval - interval / 16) holds the next batch's first output
// to the previous batch's last output: its scheduled slot, or its actual start when that came first.
DeferredPresent::Clock::time_point chainedFloorAfter(const DeferredPresent::Completion& previous,
        const std::chrono::nanoseconds interval) {
    const auto& last = previous.calls[previous.count - 1];
    return std::min(last.scheduled, last.started) + interval - interval / 16;
}
// L3 (low_latency): a released batch starts 0 to 4 ms after its own readiness, phase-locked to the batch
// cadence (batch_phase.hpp). Batch A is ready 10 ms after the start and starts at 12 ms. Batch B becomes
// ready one batch period after A's readiness (2 × 8 ms), the steady cadence, so the lock starts it 2 ms
// after its readiness.
void justInTimeBatchStartsAtItsReadiness() {
    const auto interval = 8ms;
    const auto justInTime = releasedPair(true, 26ms);
    expect(releasedPairCompleted(justInTime), "just-in-time released pair did not complete");
    const auto readyB = justInTime.start + 26ms;
    const auto& firstOfB = justInTime.second->calls[0];
    expect(firstOfB.scheduled >= readyB && firstOfB.scheduled < readyB + 4ms,
        "just-in-time batch did not start within [0, 4 ms] of its own readiness");
    // Planned slots, not actual starts: the worker keeps absolute slots (nextOutputDeadline), so a first output that
    // wakes late under load does not move the next slot.
    expect(justInTime.second->calls[1].scheduled >= firstOfB.scheduled + interval,
        "just-in-time batch lost its spacing from its first output");

    // The same two batches without just-in-time keep the chained start.
    const auto chained = releasedPair(false, 26ms);
    expect(releasedPairCompleted(chained), "chained released pair did not complete");
    expect(chained.second->calls[0].scheduled >= chainedFloorAfter(*chained.first, interval),
        "chained batch was not held to the previous batch's planned phase");
}
// L2 (low_latency): a batch ready before the previous real output started keeps a quarter interval after
// that real output's actual start. Its phase lock still starts it at or after that bound.
void justInTimeBatchKeepsQuarterIntervalAfterPreviousReal() {
    const auto interval = 8ms;
    const auto early = releasedPair(true, 12ms);
    expect(releasedPairCompleted(early), "early-ready released pair did not complete");
    const auto previousReal = early.first->calls[1].started;
    const auto& firstOfB = early.second->calls[0];
    expect(firstOfB.scheduled >= previousReal + interval / 4,
        "a batch ready before the previous real output started did not keep a quarter interval after it");
    expect(firstOfB.scheduled < chainedFloorAfter(*early.first, interval),
        "a batch ready before the previous real output started was held to the planned phase");
}

void deadlineAcquireUsesTheNormalPacingSchedule() {
    constexpr auto interval = 8ms;
    const auto pair = releasedPair(true, 12ms, true, false, true);
    expect(releasedPairCompleted(pair), "deadline-acquire released pair did not complete");
    const auto previousReal = pair.first->calls[1].started;
    const auto& generated = pair.second->calls[0];
    const auto realSlot = std::max(pair.second->readyAt, previousReal + interval / 4) + interval;
    const auto midpoint = previousReal + (realSlot - previousReal) / 2;
    expect(generated.scheduled >= midpoint - 1ns && generated.scheduled <= midpoint + 1ns,
        "deadline acquire did not distribute the early gap across both slots");
    expect(generated.copyAcquireReturned >= generated.scheduled,
        "the worker acquired before the first generated slot");
}
void holdOffSpreadsAnEarlyGapAcrossThreeGeneratedSlots() {
    constexpr auto interval = 20ms;
    const auto pair = releasedPair(true, 12ms, true, false, true, 4, interval);
    expect(pair.first && pair.second && pair.first->count == 2 && pair.second->count == 4,
        "four-output hold-off batch did not complete");
    const auto previousReal = pair.first->calls[1].started;
    const auto& batch = *pair.second;
    const auto realSlot = std::max(batch.readyAt, previousReal + interval / 4) + 3 * interval;
    const auto spacedInterval = (realSlot - previousReal) / 4;
    for (size_t index = 0; index < batch.count; ++index) {
        const auto& call = batch.calls[index];
        expect(!call.skipped && call.generated == (index < 3), "hold-off output order changed");
        const auto expected = realSlot - spacedInterval * static_cast<int64_t>(3 - index);
        const auto rounding = index < 3 ? 3ns : 0ns;
        expect(call.scheduled >= expected - rounding && call.scheduled <= expected + rounding,
            "hold-off batch did not evenly distribute its generated slots around the original real slot");
    }
}
VkResult VKAPI_CALL stalledCopyAcquire(VkDevice device, VkSwapchainKHR swapchain, uint64_t timeout,
        VkSemaphore semaphore, VkFence fence, uint32_t* image) {
    std::this_thread::sleep_for(20ms);
    return copyAcquire(device, swapchain, timeout, semaphore, fence, image);
}
void holdOffRecoversAfterSecondGeneratedAcquireStalls() {
    constexpr auto interval = 20ms;
    const auto pair = releasedPair(true, 12ms, true, false, true, 4, interval, stalledCopyAcquire);
    expect(pair.first && pair.second && pair.first->count == 2 && pair.second->count == 4,
        "stalled four-output batch did not complete");
    const auto& batch = *pair.second;
    for (size_t index = 0; index < batch.count; ++index)
        expect(!batch.calls[index].skipped && batch.calls[index].generated == (index < 3),
            "stalled batch skipped or reordered an output");
    const auto previousReal = pair.first->calls[1].started;
    const auto firstSlot = std::max(batch.readyAt, previousReal + interval / 4);
    expect(batch.calls[0].scheduled > firstSlot, "test batch did not compress its generated slots");
    const auto& stalled = batch.calls[1];
    const auto& next = batch.calls[2];
    expect(stalled.copyAcquireReturned >= stalled.scheduled + interval,
        "second generated acquire did not stall for a full slot");
    expect(next.scheduled == stalled.started + interval / 4,
        "worker did not schedule the next frame a quarter interval after the late present");
    const auto originalRealSlot = firstSlot + 3 * interval;
    expect(batch.calls[3].scheduled == std::max(originalRealSlot, next.started + interval / 4),
        "worker shifted the real frame beyond its original slot and minimum spacing");
}
// BH1 (batch_hold): the same just-in-time pair with the hold on and off. On, batch B starts 2 ms after its readiness
// (the phase lock, as in justInTimeBatchStartsAtItsReadiness). Off, it starts at its readiness with no lock and no
// margin, and its spacing is kept.
void justInTimeBatchHoldOffStartsAtReadiness() {
    const auto interval = 8ms;
    const auto on = releasedPair(true, 26ms, false, true);
    const auto off = releasedPair(true, 26ms, false, false);
    expect(releasedPairCompleted(on) && releasedPairCompleted(off),
        "batch hold pair did not complete");
    expect(on.second->batchPhaseHold > 1ms && on.second->batchPhaseHold < 3ms,
        "batch hold on did not hold the batch about 2 ms after its readiness");
    expect(on.second->calls[0].scheduled == on.second->readyAt + on.second->batchPhaseHold,
        "batch hold on did not start the first output at its readiness plus the hold");
    expect(off.second->batchPhaseHold == 0ns,
        "batch hold off still held the batch after its readiness");
    expect(off.second->calls[0].scheduled == off.second->readyAt,
        "batch hold off did not start the first output at its readiness");
    expect(off.second->calls[1].scheduled >= off.second->calls[0].scheduled + interval,
        "batch hold off lost its spacing from its first output");
}
// BH2 (batch_hold, low_latency off): a batch that is not just in time takes the same phase-locked hold. Batch B is
// ready 26 ms after the start, and its lock starts it 2 ms later. The chained floor (27.5 ms here) is 0.5 ms earlier,
// so the hold sets the start, and the batch starts at its readiness plus the recorded hold.
void chainedBatchHoldStartsAfterReadiness() {
    const auto interval = 8ms;
    const auto on = releasedPair(false, 26ms, false, true);
    expect(releasedPairCompleted(on), "low-latency-off batch hold pair did not complete");
    expect(on.second->batchPhaseHold > 1ms && on.second->batchPhaseHold < 3ms,
        "batch hold on did not hold a batch that is not just in time about 2 ms after its readiness");
    expect(on.second->calls[0].scheduled == on.second->readyAt + on.second->batchPhaseHold,
        "batch hold on did not start a batch that is not just in time at its readiness plus the hold");
    expect(on.second->calls[1].scheduled >= on.second->calls[0].scheduled + interval,
        "batch hold on lost the spacing of a batch that is not just in time");
}
// BH2: the same batch shape with the hold off, ready 30 ms after the start (after the chained floor): it starts at its
// readiness, with no lock and no margin.
void chainedBatchHoldOffStartsAtReadiness() {
    const auto off = releasedPair(false, 30ms, false, false);
    expect(releasedPairCompleted(off), "low-latency-off batch hold off pair did not complete");
    expect(off.second->batchPhaseHold == 0ns,
        "batch hold off still held a batch that is not just in time after its readiness");
    expect(off.second->calls[0].scheduled == off.second->readyAt,
        "batch hold off did not start a batch that is not just in time at its readiness");
}
// BH2: a batch ready 20 ms after the start has its schedule (the chained floor) well after its readiness plus the
// hold, so the hold does not move it: it starts at the schedule with the hold on and with it off.
void chainedBatchHoldKeepsItsSchedule() {
    const auto interval = 8ms;
    for (const bool batchHold : {true, false}) {
        const auto pair = releasedPair(false, 20ms, false, batchHold);
        expect(releasedPairCompleted(pair), "low-latency-off batch schedule pair did not complete");
        expect(pair.second->calls[0].scheduled == chainedFloorAfter(*pair.first, interval),
            "a batch ready well before its schedule was moved off its schedule by the batch hold");
    }
}

}

// X3: the empty submits the worker makes to signal an application present fence that no lower
// present received. Each one is recorded in order.
namespace {
std::mutex fenceSignalMutex;
std::vector<VkFence> fenceSignals;
VkResult VKAPI_CALL fenceSubmit(VkQueue queue, uint32_t count, const VkSubmitInfo* info, VkFence fence) {
    expect(queue == handle<VkQueue>(7) && count == 0 && info == nullptr,
        "application present fence was not signalled by an empty submit on the private queue");
    const std::lock_guard lock(fenceSignalMutex);
    fenceSignals.push_back(fence);
    return VK_SUCCESS;
}
std::vector<VkFence> signalledFences() {
    const std::lock_guard lock(fenceSignalMutex);
    return fenceSignals;
}
void clearSignalledFences() {
    const std::lock_guard lock(fenceSignalMutex);
    fenceSignals.clear();
}
// Lower callbacks for an internal output that never becomes ready, so the worker is still
// inside the job when it is asked to stop.
struct StoppingFake {
    std::atomic_int polls{};
    std::atomic_int abandons{};
};
VkResult stoppingTryAcquire(void* owner, uint32_t*, LowerPoll* poll) {
    ++static_cast<StoppingFake*>(owner)->polls;
    reportPoll(poll, LowerPoll::Acquire);
    return VK_NOT_READY;
}
VkResult stoppingSubmit(void*, VkQueue, uint32_t, uint32_t, VkSemaphore, VkSemaphore*) {
    expect(false, "a stopped internal output was copied");
    return VK_ERROR_UNKNOWN;
}
VkResult stoppingAbandon(void* owner, VkQueue queue, uint32_t, VkSemaphore) {
    expect(queue == handle<VkQueue>(7), "abandon submitted on the wrong queue");
    ++static_cast<StoppingFake*>(owner)->abandons;
    return VK_SUCCESS;
}
}


namespace {
struct WorkerFailures {
    VkPresentModeKHR activeMode{VK_PRESENT_MODE_IMMEDIATE_KHR};
    std::vector<VkPresentModeKHR> lowerModes;
    VkResult failure{VK_SUCCESS};
    VkSemaphore rejectStaged{};
    unsigned rejections{}, failedSubmits{}, failedPresents{};
    bool rejectDrain{};
};
WorkerFailures failures;

VkResult VKAPI_CALL captureWorkerPresent(VkQueue queue, const VkPresentInfoKHR* info) {
    for (auto node = static_cast<const VkBaseInStructure*>(info->pNext); node; node = node->pNext)
        if (node->sType == VK_STRUCTURE_TYPE_SWAPCHAIN_PRESENT_MODE_INFO_EXT)
            failures.activeMode = *reinterpret_cast<const VkSwapchainPresentModeInfoEXT*>(node)->pPresentModes;
    failures.lowerModes.push_back(failures.activeMode);
    if (!failures.rejectStaged && failures.failedPresents < failures.rejections) {
        ++failures.failedPresents;
        return failures.failure;
    }
    return recordingPresent(queue, info);
}

VkResult VKAPI_CALL failSkip(VkQueue queue, uint32_t count, const VkSubmitInfo* submit, VkFence fence) {
    if (!submit->commandBufferCount && submit->signalSemaphoreCount &&
            submit->pWaitSemaphores[submit->waitSemaphoreCount - 1] == failures.rejectStaged &&
            failures.failedSubmits < failures.rejections) {
        ++failures.failedSubmits;
        return failures.failure;
    }
    return copySubmit(queue, count, submit, fence);
}

VkResult VKAPI_CALL recordDrain(VkQueue queue, uint32_t count, const VkSubmitInfo* submit, VkFence fence) {
    if (!count) return fenceSubmit(queue, count, submit, fence);
    expect(!submit->commandBufferCount && !submit->signalSemaphoreCount,
        "an emergency drain produced a new binary signal or command");
    if (failures.rejectDrain) return failures.failure;
    return copySubmit(queue, count, submit, fence);
}

struct QueuedBatches {
    std::shared_ptr<DeferredPresentQueue> queue = std::make_shared<DeferredPresentQueue>();
    const VkDevice device = handle<VkDevice>(52);
    const VkSwapchainKHR swapchain = handle<VkSwapchainKHR>(11);
    DeferredPresent worker{queue, captureWorkerPresent, device, recordDrain};
    std::array<std::shared_ptr<InternalFake>, 3> images{};

    QueuedBatches() {
        queue->queue = handle<VkQueue>(7);
        failures = {};
        copySubmits.clear();
        copyPresents.clear();
        clearSignalledFences();
        copyAcquireCalls = copyAcquireBusyCalls = 0;
        copyAcquireResult = VK_SUCCESS;
        copyAcquireImage = 2;
        const std::lock_guard lock(mailboxLatch.mutex);
        mailboxLatch.released = false;
    }

    void add(uint32_t image, size_t multiplier = 2, VkPresentModeKHR mode = VK_PRESENT_MODE_MAX_ENUM_KHR,
            bool mailbox = true) {
        const auto due = DeferredPresent::Clock::now();
        expect(worker.beginBatch(multiplier, {.device = device, .semaphore = handle<VkSemaphore>(41),
            .value = 9, .wait = image ? nullptr : mailboxWait, .overlap = true,
            .acquireAtDeadline = image != 0, .waitForImage = true, .mailbox = mailbox}),
            "replacement test batch rejected");
        const VkSwapchainPresentModeInfoEXT modes{.sType = VK_STRUCTURE_TYPE_SWAPCHAIN_PRESENT_MODE_INFO_EXT,
            .swapchainCount = 1, .pPresentModes = &mode};
        const auto* chain = mode == VK_PRESENT_MODE_MAX_ENUM_KHR ? nullptr : &modes;
        VkSemaphore continuation{};
        for (size_t j = 1; j < multiplier; ++j) {
            auto copy = generatedCopy();
            copy.submit = failSkip;
            copy.internalImages = true;
            copy.preceding = continuation;
            copy.staged = handle<VkSemaphore>(100 + image * 10 + j);
            continuation = copy.continuation = handle<VkSemaphore>(200 + image * 10 + j);
            copy.fence = j + 1 == multiplier ? handle<VkFence>(64 + image) : VK_NULL_HANDLE;
            expect(worker.enqueueGeneratedCopy(swapchain, chain, due, copy), "test generated copy rejected");
        }
        const VkFence fence = handle<VkFence>(300 + image);
        const VkSwapchainPresentFenceInfoEXT fences{.sType = VK_STRUCTURE_TYPE_SWAPCHAIN_PRESENT_FENCE_INFO_EXT,
            .pNext = chain, .swapchainCount = 1, .pFences = &fence};
        const VkPresentInfoKHR info{.sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR, .pNext = &fences,
            .waitSemaphoreCount = 1, .pWaitSemaphores = &continuation,
            .swapchainCount = 1, .pSwapchains = &swapchain, .pImageIndices = &image};
        images[image] = std::make_shared<InternalFake>();
        images[image]->presentWait = handle<VkSemaphore>(90 + image);
        expect(worker.enqueueInternalReal(info, due, internalCopy(images[image], image)), "test real rejected");
        worker.closeBatch();
    }

    void release() {
        {
            const std::lock_guard lock(mailboxLatch.mutex);
            mailboxLatch.released = true;
        }
        mailboxLatch.changed.notify_all();
    }
};

void copyPhaseKeepsThePresentSlot() {
    constexpr int64_t slot = 10'000'000'000;
    constexpr auto marker = slot + 500'000;
    constexpr auto g = marker + 4 * 1'059'000 + 600'000;
    constexpr auto edge = marker + 10 * 1'059'000;
    static_assert(copyPhaseAdvanceNs(slot, marker, g, edge + 100'000) == 160'000);
    static_assert(copyPhaseAdvanceNs(slot, marker, g, edge + 280'000) == 340'000);
    static_assert(copyPhaseAdvanceNs(slot, marker, g, edge + 99'999) == 0);
    static_assert(copyPhaseAdvanceNs(slot, marker, g, edge + 280'001) == 0);
    static_assert(copyPhaseAdvanceNs(0, marker, g, edge + 200'000) == 0);
    static_assert(copyPhaseAdvanceNs(slot, 0, g, edge + 200'000) == 0);
    static_assert(copyPhaseAdvanceNs(slot - 500'000, marker, g, edge + 200'000) == 0);
    static_assert(copyPhaseAdvanceNs(slot, marker, g - 200'000, edge + 200'000) == 0);
    static_assert(copyPhaseAdvanceNs(slot, marker, g, edge + 20 * 1'059'000 + 200'000) == 0);

    // Both probes get one attempt. Only the marker probe needs a prior sample.
    // Scheduling jitter can miss the window, so allow a few attempts under load.
    struct Probe {
        CopyPhase phase;
        bool haveMarker, busy, hold;
        uint32_t advance;
    };
    constexpr Probe probes[]{
        {CopyPhase::Off, true, false, false, 0},
        {CopyPhase::Marker, true, false, false, 310'000},
        {CopyPhase::Marker, true, true, false, 310'000},
        {CopyPhase::Marker, false, false, false, 0},
        {CopyPhase::Fixed, false, false, false, 300'000},
        {CopyPhase::Fixed, true, true, false, 300'000},
        {CopyPhase::Fixed, true, false, true, 0},
    };
    for (const auto& [phase, haveMarker, busy, hold, advance] : probes) {
        bool tested{};
        for (int attempt = 0; attempt < 8 && !tested; ++attempt) {
            auto queue = std::make_shared<DeferredPresentQueue>();
            queue->queue = handle<VkQueue>(7);
            const auto prior = DeferredPresent::Clock::now() + 1ms;
            const auto stamp = std::make_shared<int64_t>(haveMarker ? steadyNanoseconds(prior + 500us) : 0);
            queue->marker = stamp;
            queue->readMarkerSamples = [](void*, uint64_t*, PresentMarkerSample*, size_t) noexcept -> size_t { return 0; };
            queue->markAfterPresent = [](void* owner, VkQueue, uint64_t, uint64_t, uint64_t, bool generated) noexcept -> int64_t {
                return generated ? *static_cast<int64_t*>(owner) : 0;
            };
            DeferredPresent worker(queue, recordingPresent);
            copySubmits.clear();
            copyPresents.clear();
            auto copy = generatedCopy();
            copy.internalImages = true;
            const auto sc = handle<VkSwapchainKHR>(11);
            const uint32_t image{};
            const VkPresentInfoKHR real{.sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR,
                .waitSemaphoreCount = 1, .pWaitSemaphores = &copy.continuation,
                .swapchainCount = 1, .pSwapchains = &sc, .pImageIndices = &image};
            expect(worker.enqueue(real, prior) && worker.finish(UINT64_MAX).has_value(), "copy phase prior real");
            auto fake = std::make_shared<InternalFake>();
            fake->notReadyPolls = busy ? 1 : 0;
            fake->presentWait = handle<VkSemaphore>(95);
            const auto due = prior + 11340us;
            expect(worker.beginBatch(2, {.overlap = true, .batchHold = hold, .acquireAtDeadline = true,
                    .outputInterval = 5ms, .context = 1, .source = 2, .profile = true, .copyPhase = phase}) &&
                worker.enqueueGeneratedCopy(sc, nullptr, prior + 5336us, copy) &&
                worker.enqueueInternalReal(real, due, internalCopy(fake, image)), "copy phase admission");
            worker.closeBatch();
            const auto done = worker.finish(UINT64_MAX);
            expect(done && done->count == 2 && done->result == VK_SUCCESS &&
                copyPresents.size() == 3 && fake->submits == 1, "copy phase duplicated or lost an output");
            const auto& call = done->calls[1];
            expect(call.scheduled >= due && call.started >= call.scheduled &&
                call.offset == 0ns && !done->calls[0].copyPhaseNs, "copy phase moved a present");
            if (advance && !call.copyPhaseNs) continue;
            expect(call.copyPhaseNs == advance &&
                call.internalPrepared == (advance && !busy) && fake->tryCalls == (busy ? 2 : 1),
                "copy phase ignored the control, missing marker, or busy lower image");
            if (call.internalPrepared) {
                expect(fake->submittedAt >= call.scheduled - std::chrono::nanoseconds{advance},
                    "real copy ran too early");
                if (fake->submittedAt >= call.scheduled) continue;
            } else {
                expect(fake->submittedAt >= call.scheduled, "ordinary real copy ran before its slot");
            }
            tested = true;
        }
        expect(tested, "no copy phase window observed");
    }
}

void replacementCarriesPresentMode() {
    constexpr auto omitted = VK_PRESENT_MODE_MAX_ENUM_KHR;
    constexpr auto immediate = VK_PRESENT_MODE_IMMEDIATE_KHR;
    constexpr auto mailbox = VK_PRESENT_MODE_MAILBOX_KHR;
    constexpr auto fifo = VK_PRESENT_MODE_FIFO_KHR;
    for (const auto& modes : std::vector<std::vector<VkPresentModeKHR>>{
            {mailbox, omitted}, {mailbox, omitted, omitted}, {mailbox, immediate, omitted},
            {mailbox, omitted, immediate}, {immediate, immediate, immediate}, {fifo, omitted}}) {
        QueuedBatches batches;
        const bool replace = modes.front() != fifo;
        for (size_t i = 0; i < modes.size(); ++i)
            batches.add(static_cast<uint32_t>(i), 2, modes[i], replace);
        batches.release();
        VkPresentModeKHR expected = immediate;
        std::vector<VkPresentModeKHR> lowerModes;
        for (size_t i = 0; i < modes.size(); ++i) {
            if (modes[i] != omitted) expected = modes[i];
            const bool stale = replace && i + 1 < modes.size();
            if (!stale) lowerModes.insert(lowerModes.end(), 2, expected);
            const auto batch = batches.worker.finish(1'000'000'000);
            expect(batch && batch->count == 2 && batch->calls[0].skipped == stale &&
                batch->calls[1].skipped == stale, "present mode changed whole-batch skip decisions");
        }
        expect(failures.lowerModes == lowerModes, "a replacement lost or replayed a persistent mode change");
    }
}


void lowerFailureDrainsOnce() {
    for (const auto error : {VK_ERROR_OUT_OF_HOST_MEMORY, VK_ERROR_OUT_OF_DEVICE_MEMORY}) {
        for (const bool internal : {false, true}) {
            for (const bool persistent : {false, true}) {
                for (const bool rejectDrain : {false, true}) {
                    if (!persistent && rejectDrain) continue;
                    QueuedBatches batches;
                    failures.failure = error;
                    failures.rejections = persistent ? 2 : 1;
                    failures.rejectDrain = rejectDrain;
                    const auto wait = handle<VkSemaphore>(11);
                    const auto copied = handle<VkSemaphore>(90);
                    const auto fence = handle<VkFence>(internal ? 300 : 301);
                    const uint64_t id = 16;
                    const VkPresentIdKHR ids{.sType = VK_STRUCTURE_TYPE_PRESENT_ID_KHR,
                        .swapchainCount = 1, .pPresentIds = &id};
                    const VkSwapchainPresentFenceInfoEXT fences{
                        .sType = VK_STRUCTURE_TYPE_SWAPCHAIN_PRESENT_FENCE_INFO_EXT,
                        .pNext = &ids, .swapchainCount = 1, .pFences = &fence,
                    };
                    const uint32_t image = 0;
                    const VkPresentInfoKHR info{.sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR,
                        .pNext = &fences, .waitSemaphoreCount = 1, .pWaitSemaphores = &wait,
                        .swapchainCount = 1, .pSwapchains = &batches.swapchain, .pImageIndices = &image};
                    auto fake = std::make_shared<InternalFake>();
                    fake->presentWait = copied;
                    expect(internal ? batches.worker.enqueueInternalReal(info, DeferredPresent::Clock::now(),
                        internalCopy(fake, image)) : batches.worker.enqueue(info, DeferredPresent::Clock::now()),
                        "allocation failure test job rejected");
                    const auto done = batches.worker.finish(1'000'000'000);
                    expect(done && done->count == 1 && done->result == (persistent ? error : VK_SUCCESS) &&
                        done->calls[0].skipped == persistent && failures.lowerModes.size() == 2 &&
                        done->calls[0].unsubmittedPresentFence == (rejectDrain ? fence : VK_NULL_HANDLE),
                        "lower allocation failure lost its retry, result, or fence disposition");
                    expect(copyPresents.size() == (persistent ? 0u : 1u) &&
                        copySubmits.size() == (persistent && !rejectDrain ? 1u : 0u) &&
                        signalledFences().empty(), "a wait or fence was lost or consumed twice");
                    if (!copySubmits.empty()) {
                        const auto& drain = copySubmits.front();
                        expect(drain.waits == 1 && drain.waitSemaphores[0] == (internal ? copied : wait) &&
                            drain.fence == fence, "the release fence did not follow the copy wait");
                    }
                    if (!persistent) continue;
                    expect(DeferredPresent::waitForPresent(batches.device, batches.swapchain, id, 0,
                        [](uint64_t, uint64_t) { return VK_SUCCESS; }) == error,
                        "a rejected present ID was sent to the driver");
                    // Even a later private real must not reacquire the stranded lower image.
                    auto later = std::make_shared<InternalFake>();
                    const auto nextWait = handle<VkSemaphore>(12);
                    auto next = info;
                    next.pNext = nullptr;
                    next.pWaitSemaphores = &nextWait;
                    expect(batches.worker.enqueueInternalReal(next, DeferredPresent::Clock::now(),
                        internalCopy(later, image)), "failed-swapchain drain rejected");
                    const auto retired = batches.worker.finish(1'000'000'000);
                    expect(retired && retired->result == error && !later->tryCalls && !later->submits &&
                        later->abandons == 1 && later->abandonedContinuation == nextWait,
                        "the failed worker reacquired an image or stranded a later real");
                }
            }
        }
    }
}

void generatedLowerFailureKeepsItsContinuation() {
    QueuedBatches batches;
    failures.failure = VK_ERROR_OUT_OF_DEVICE_MEMORY;
    failures.rejections = 2;
    batches.add(0);
    batches.release();
    const auto done = batches.worker.finish(1'000'000'000);
    const auto& image = *batches.images[0];
    expect(done && done->result == failures.failure && done->count == 2 &&
        done->calls[0].skipped && done->calls[1].skipped && copySubmits.size() == 2 &&
        copySubmits[0].signals == 2 && copySubmits[1].waits == 1 &&
        copySubmits[1].waitSemaphores[0] == copySubmits[0].signalSemaphores[0] &&
        image.abandons == 1 && image.abandonedContinuation == copySubmits[0].signalSemaphores[1] &&
        signalledFences() == std::vector{handle<VkFence>(300)},
        "a failed lower generated present lost the copy wait or its valid continuation");
}

void rejectedSkipDrainReportsMissingFence() {
    QueuedBatches batches;
    failures.failure = VK_ERROR_OUT_OF_HOST_MEMORY;
    failures.rejections = 2;
    failures.rejectStaged = handle<VkSemaphore>(101);
    failures.rejectDrain = true;
    batches.add(0);
    batches.add(1);
    batches.release();
    const auto done = batches.worker.finish(1'000'000'000);
    expect(done && done->result == failures.failure && done->calls[0].unsubmittedRenderFence == handle<VkFence>(64) &&
        !batches.images[0]->abandonedContinuation, "a permanently rejected drain retained an unsignallable slot fence");
}

void failedSkipNeverWaitsForMissingSignal() {
    for (const auto error : {VK_ERROR_OUT_OF_HOST_MEMORY, VK_ERROR_OUT_OF_DEVICE_MEMORY})
        for (const size_t multiplier : {2u, 4u})
            for (size_t failed = 1; failed < multiplier; ++failed)
                for (const bool persistent : {false, true}) {
                    QueuedBatches batches;
                    failures.failure = error;
                    failures.rejectStaged = handle<VkSemaphore>(100 + failed);
                    failures.rejections = persistent ? 2 : 1;
                    batches.add(0, multiplier);
                    batches.add(1);
                    batches.release();
                    const auto first = batches.worker.finish(1'000'000'000);
                    const auto next = batches.worker.finish(1'000'000'000);
                    expect(first && first->count == multiplier && next && next->count == 2 &&
                        first->result == (persistent ? error : VK_SUCCESS) &&
                        failures.failedSubmits == failures.rejections, "failed skip retry or join was incorrect");
                    expect(copySubmits.size() == multiplier, "generated work was lost or double submitted");
                    for (size_t i = 1; i < multiplier; ++i) {
                        const auto& submit = copySubmits[i - 1];
                        const bool chained = i > 1 && (!persistent || i <= failed);
                        expect(submit.waits == (chained ? 2u : 1u) &&
                            submit.waitSemaphores[submit.waits - 1] == handle<VkSemaphore>(100 + i) &&
                            (!chained || submit.waitSemaphores[0] == handle<VkSemaphore>(199 + i)) &&
                            submit.signals == (persistent && i >= failed ? 0u : 1u),
                            "a generated drain lost a producer or waited on a missing signal");
                        expect(submit.fence == (i + 1 == multiplier ? handle<VkFence>(64) : VK_NULL_HANDLE),
                            "a failed skip lost the slot fence");
                    }
                    const auto& image = *batches.images[0];
                    expect(image.tryCalls == 0 && image.abandons == 1 && !image.submits &&
                        image.abandonedContinuation == (persistent ? VK_NULL_HANDLE :
                            handle<VkSemaphore>(199 + multiplier)), "real waited for the failed generated signal");
                    expect(signalledFences() == (persistent ? std::vector{handle<VkFence>(300), handle<VkFence>(301)}
                        : std::vector{handle<VkFence>(300)}), "failed skip did not settle the present fences");
                }
}
}

// Block A until B and C are queued. Neither stale batch may consume a lower image
// or a future output slot. The generated chain still releases its private real.
void mailboxReplacesPrivateBatches(const bool mailbox, const bool releaseError, const bool onlyId2 = false) {
    auto queue = std::make_shared<DeferredPresentQueue>();
    queue->queue = handle<VkQueue>(7);
    const auto device = handle<VkDevice>(52);
    const auto swapchain = handle<VkSwapchainKHR>(11);
    DeferredPresent worker(queue, recordingPresent, device, fenceSubmit);
    copySubmits.clear();
    copyPresents.clear();
    clearSignalledFences();
    copyAcquireCalls = copyAcquireBusyCalls = 0;
    copyAcquireResult = VK_SUCCESS;
    copyAcquireImage = 2;
    {
        const std::lock_guard lock(mailboxLatch.mutex);
        mailboxLatch.released = false;
    }
    uint64_t id{};
    const auto future = DeferredPresent::Clock::now() + 1s;
    std::array<std::shared_ptr<InternalFake>, 3> images;
    const std::array<size_t, 3> limits{2, 4, 2};
    for (size_t i = 0; i < limits.size(); ++i) {
        const auto due = mailbox && i < 2 ? future : DeferredPresent::Clock::now();
        expect(worker.beginBatch(limits[i], {.device = device, .semaphore = handle<VkSemaphore>(41),
            .value = 9, .wait = i == 0 ? mailboxWait : nullptr, .deadline = future, .overlap = true,
            .justInTime = true, .acquireAtDeadline = i != 1, .waitForImage = true, .mailbox = mailbox}),
            "private mailbox batch rejected");
        VkSemaphore continuation{};
        for (size_t j = 1; j < limits[i]; ++j) {
            auto copy = generatedCopy();
            copy.internalImages = true;
            copy.preceding = continuation;
            copy.staged = handle<VkSemaphore>(100 + i * 10 + j);
            continuation = copy.continuation = handle<VkSemaphore>(200 + i * 10 + j);
            if (j + 1 != limits[i]) copy.fence = VK_NULL_HANDLE;
            expect(worker.enqueueGeneratedCopy(swapchain, nullptr, due, copy),
                "private mailbox generated output rejected");
        }
        const auto fence = handle<VkFence>(300 + i);
        const VkSwapchainPresentFenceInfoEXT fences{
            .sType = VK_STRUCTURE_TYPE_SWAPCHAIN_PRESENT_FENCE_INFO_EXT,
            .swapchainCount = 1, .pFences = &fence,
        };
        id = 501 + i;
        const VkPresentIdKHR appId{.sType = VK_STRUCTURE_TYPE_PRESENT_ID_KHR, .pNext = &fences,
            .swapchainCount = 1, .pPresentIds = &id};
        const void* chain = &appId;
#if defined(VK_KHR_present_id2)
        const VkPresentId2KHR tag{.sType = VK_STRUCTURE_TYPE_PRESENT_ID_2_KHR, .pNext = &fences,
            .swapchainCount = 1, .pPresentIds = &id};
        if (onlyId2 || i == 1) chain = &tag;
#endif
        const auto image = static_cast<uint32_t>(i);
        const VkPresentInfoKHR info{.sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR, .pNext = chain,
            .waitSemaphoreCount = 1, .pWaitSemaphores = &continuation,
            .swapchainCount = 1, .pSwapchains = &swapchain, .pImageIndices = &image};
        images[i] = std::make_shared<InternalFake>();
        if (releaseError && i == 0) images[i]->abandonResult = VK_ERROR_DEVICE_LOST;
        expect(worker.enqueueInternalReal(info, due, internalCopy(images[i], image)),
            "private mailbox real rejected");
        worker.closeBatch();
    }
    unsigned driverWaits{};
    const auto wait = [&](uint64_t target, bool application = true) {
        return DeferredPresent::waitForPresent(device, swapchain, target, 0,
            [&](uint64_t lowerId, uint64_t) {
                ++driverWaits;
                expect(lowerId == target, "mailbox changed the presented ID");
                return VK_SUCCESS;
            }, application);
    };
    expect(wait(501) == VK_TIMEOUT && driverWaits == 0, "an undecided ID reached a lower wait");
    {
        const std::lock_guard lock(mailboxLatch.mutex);
        mailboxLatch.released = true;
    }
    mailboxLatch.changed.notify_all();
    for (size_t i = 0; i < limits.size(); ++i) {
        const auto batch = worker.finish(UINT64_MAX);
        const bool replaced = mailbox && i < 2;
        const bool failed = releaseError && i == 0;
        expect(batch && batch->count == limits[i] &&
            batch->result == (failed ? VK_ERROR_DEVICE_LOST : VK_SUCCESS),
            "mailbox lost a completion or swallowed the release error");
        for (size_t j = 0; j < limits[i]; ++j) {
            const auto& call = batch->calls[j];
            const auto reason = failed && !call.generated ? DeferredPresent::SkipReason::Error :
                replaced ? DeferredPresent::SkipReason::Mailbox : DeferredPresent::SkipReason::None;
            expect(call.skipped == replaced && call.skipReason == reason,
                "mailbox partially replaced a private batch or dropped the newest output");
            if (replaced) expect(call.finished < future, "a replaced output waited for its slot");
        }
        const auto& image = *images[i];
        if (replaced)
            expect(image.tryCalls == 0 && image.submits == 0 && image.abandons == 1 &&
                image.abandonedApplication == i &&
                image.abandonedContinuation == handle<VkSemaphore>(200 + i * 10 + limits[i] - 1),
                "a replaced real acquired, copied or failed to release its private image once");
        else
            expect(image.tryCalls == 1 && image.submits == 1 && image.abandons == 0,
                "a retained real did not present normally");
    }
    if (mailbox) {
        expect(wait(501) == (releaseError ? VK_ERROR_DEVICE_LOST : VK_SUCCESS) &&
            wait(502) == VK_SUCCESS && wait(502, false) == VK_TIMEOUT && driverWaits == 0,
            "a replaced ID hung, reached the driver, or confirmed display feedback");
        expect(wait(503) == VK_SUCCESS && driverWaits == 1 && wait(502) == VK_SUCCESS &&
            driverWaits == 1, "a later completion lost a replacement or bypassed the lower wait");
    }
    expect(copyAcquireCalls == (mailbox ? 1u : 5u) && copySubmits.size() == 5 &&
        copyPresents.size() == (mailbox ? 2u : 8u), "mailbox acquired or presented a replaced output");
    if (mailbox) {
        for (size_t i = 0; i < 4; ++i)
            expect(!copySubmits[i].count && copySubmits[i].signals == 1 &&
                copySubmits[i].waits == (i < 2 ? 1u : 2u), "skipped copy lost its continuation");
        expect(copySubmits[3].waitSemaphores[0] == copySubmits[2].signalSemaphores[0] &&
            copySubmits[3].signalSemaphores[0] == images[1]->abandonedContinuation &&
            copySubmits[3].fence == handle<VkFence>(64), "stale 4x batch broke its final dependency");
    }
    expect(signalledFences() == (mailbox ? std::vector{handle<VkFence>(300), handle<VkFence>(301)}
        : std::vector<VkFence>{}), "replacement did not signal exactly the skipped application fences");
}

// (X3a) An internal output that ends skipped on an acquire error signals its application fence
// exactly once, and only when the application passed one. It never reaches a lower present.
void skippedInternalRealSignalsItsFenceOnce() {
    for (const bool withFence : {false, true}) {
        auto queue = std::make_shared<DeferredPresentQueue>();
        queue->queue = handle<VkQueue>(7);
        DeferredPresent worker(queue, recordingPresent, VK_NULL_HANDLE, fenceSubmit);
        copyPresents.clear();
        clearSignalledFences();
        const auto swapchain = handle<VkSwapchainKHR>(11);
        const auto continuation = handle<VkSemaphore>(12);
        const auto fence = handle<VkFence>(0x41);
        VkSwapchainPresentFenceInfoEXT fences{
            .sType = VK_STRUCTURE_TYPE_SWAPCHAIN_PRESENT_FENCE_INFO_EXT,
            .swapchainCount = 1, .pFences = &fence,
        };
        uint32_t applicationImage = 2;
        const VkPresentInfoKHR info{.sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR,
            .pNext = withFence ? &fences : nullptr,
            .waitSemaphoreCount = 1, .pWaitSemaphores = &continuation,
            .swapchainCount = 1, .pSwapchains = &swapchain, .pImageIndices = &applicationImage};
        auto fake = std::make_shared<InternalFake>();
        fake->notReadyPolls = 1;
        fake->failure = VK_ERROR_OUT_OF_DATE_KHR;
        expect(worker.beginBatch(1), "fenced failing internal batch rejected");
        expect(worker.enqueueInternalReal(info, DeferredPresent::Clock::now(), internalCopy(fake, 2)),
            "fenced failing internal output rejected");
        worker.closeBatch();
        const auto completion = worker.finish(UINT64_MAX);
        expect(completion && completion->count == 1 && completion->calls[0].skipped &&
            fake->abandons == 1 && fake->submits == 0 && copyPresents.empty(),
            "failing internal output did not skip after abandoning its image once");
        expect(signalledFences() == (withFence ? std::vector{fence} : std::vector<VkFence>{}),
            "a skipped job's application present fence was not signalled exactly once");
    }
}

// (X3b) An internal output still waiting for its deadline when the worker stops ends skipped as
// Stopping, and its application fence is signalled exactly once.
void stoppedInternalRealSignalsItsFenceOnce() {
    auto queue = std::make_shared<DeferredPresentQueue>();
    queue->queue = handle<VkQueue>(7);
    DeferredPresent worker(queue, recordingPresent, VK_NULL_HANDLE, fenceSubmit);
    clearSignalledFences();
    const auto swapchain = handle<VkSwapchainKHR>(11);
    const auto continuation = handle<VkSemaphore>(12);
    const auto fence = handle<VkFence>(0x42);
    VkSwapchainPresentFenceInfoEXT fences{
        .sType = VK_STRUCTURE_TYPE_SWAPCHAIN_PRESENT_FENCE_INFO_EXT,
        .swapchainCount = 1, .pFences = &fence,
    };
    uint32_t applicationImage = 1;
    const VkPresentInfoKHR info{.sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR,
        .pNext = &fences,
        .waitSemaphoreCount = 1, .pWaitSemaphores = &continuation,
        .swapchainCount = 1, .pSwapchains = &swapchain, .pImageIndices = &applicationImage};
    auto fake = std::make_shared<StoppingFake>();
    const DeferredPresent::InternalRealCopy copy{
        .owner = fake, .tryAcquire = stoppingTryAcquire, .submit = stoppingSubmit,
        .abandon = stoppingAbandon, .applicationIndex = 1,
    };
    expect(worker.beginBatch(1), "stopped internal batch rejected");
    // A long deadline keeps the job in flight until the stop, even under a loaded test run.
    expect(worker.enqueueInternalReal(info, DeferredPresent::Clock::now() + 500ms, copy),
        "stopped internal output rejected");
    worker.closeBatch();
    // Stop only once the worker is inside the job, so the job is not dropped before it starts.
    for (int waited = 0; fake->polls.load() == 0 && waited < 5000; ++waited)
        std::this_thread::sleep_for(1ms);
    expect(fake->polls.load() > 0, "the worker never started the internal output");
    DeferredPresentTestAccess::requestStop(worker);
    const auto completion = worker.finish(UINT64_MAX);
    expect(completion && completion->count == 1 && completion->calls[0].skipped &&
        completion->calls[0].skipReason == DeferredPresent::SkipReason::Stopping &&
        fake->abandons == 1,
        "stopped internal output did not skip as Stopping after abandoning its image once");
    expect(signalledFences() == std::vector{fence},
        "a stopped job's application present fence was not signalled exactly once");
}

void preparedInternalRealCompletesLocallyAfterSwapchainError(bool failDrain) {
    auto queue = std::make_shared<DeferredPresentQueue>();
    queue->queue = handle<VkQueue>(7);
    DeferredPresent worker(queue, recordingPresent, VK_NULL_HANDLE, fenceSubmit);
    copyPresents.clear();
    clearSignalledFences();
    const auto swapchain = handle<VkSwapchainKHR>(11);
    const auto continuation = handle<VkSemaphore>(12);
    const auto copyWait = handle<VkSemaphore>(95);
    const auto fence = handle<VkFence>(0x44);
    const VkSwapchainPresentFenceInfoEXT fences{
        .sType = VK_STRUCTURE_TYPE_SWAPCHAIN_PRESENT_FENCE_INFO_EXT,
        .swapchainCount = 1, .pFences = &fence,
    };
    const uint32_t applicationImage = 2;
    const VkPresentInfoKHR info{.sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR,
        .pNext = &fences, .waitSemaphoreCount = 1, .pWaitSemaphores = &continuation,
        .swapchainCount = 1, .pSwapchains = &swapchain, .pImageIndices = &applicationImage};
    auto fake = std::make_shared<InternalFake>();
    fake->callWait = copyWait;
    auto copy = internalCallCopy(fake, applicationImage, 4);
    if (failDrain) fake->abandonResult = VK_ERROR_OUT_OF_HOST_MEMORY;
    copy.rejectPrepared = [](void* owner, VkSemaphore copied, VkFence applicationFence, bool& drained) {
        auto& state = *static_cast<InternalFake*>(owner);
        expect(copied == state.callWait && applicationFence == handle<VkFence>(0x44),
            "rejected prepared output lost the copy wait or application fence");
        ++state.abandons;
        drained = state.abandonResult == VK_SUCCESS;
        return drained ? VK_ERROR_OUT_OF_DATE_KHR : state.abandonResult;
    };
    expect(worker.beginBatch(1), "rejected prepared batch did not open");
    expect(worker.enqueueInternalReal(info, DeferredPresent::Clock::now(), copy),
        "prepared output was not admitted");
    worker.closeBatch();
    const auto completion = worker.finish(UINT64_MAX);
    expect(completion && completion->count == 1 && completion->calls[0].skipped &&
        completion->result == (failDrain ? VK_ERROR_OUT_OF_HOST_MEMORY : VK_ERROR_OUT_OF_DATE_KHR) &&
        completion->calls[0].unsubmittedPresentFence == (failDrain ? fence : VK_NULL_HANDLE),
        "prepared output did not propagate the swapchain error and its fence state");
    expect(fake->callCalls == 1 && fake->abandons == 1 && copyPresents.empty() && signalledFences().empty(),
        "prepared output was not rejected locally exactly once");
}

// (X3c) A present whose lower present received the fence never gets a layer signal, whatever that
// present returned: plain and internal outputs, with success, out-of-date and surface loss.
void presentedJobsKeepTheirFenceForTheLowerPresent() {
    for (const VkResult lower : {VK_SUCCESS, VK_ERROR_OUT_OF_DATE_KHR,
#if defined(VK_EXT_present_timing)
            VK_ERROR_PRESENT_TIMING_QUEUE_FULL_EXT,
#endif
            VK_ERROR_SURFACE_LOST_KHR}) {
        for (const bool internal : {false, true}) {
            lowerResult = lower;
            const auto before = calls.load();
            auto queue = std::make_shared<DeferredPresentQueue>();
            queue->queue = handle<VkQueue>(7);
            DeferredPresent worker(queue, present, VK_NULL_HANDLE, fenceSubmit);
            clearSignalledFences();
            const auto swapchain = handle<VkSwapchainKHR>(11);
            const auto continuation = handle<VkSemaphore>(12);
            const auto fence = handle<VkFence>(0x43);
            VkSwapchainPresentFenceInfoEXT fences{
                .sType = VK_STRUCTURE_TYPE_SWAPCHAIN_PRESENT_FENCE_INFO_EXT,
                .swapchainCount = 1, .pFences = &fence,
            };
            uint32_t applicationImage = 0;
            const VkPresentInfoKHR info{.sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR,
                .pNext = &fences,
                .waitSemaphoreCount = 1, .pWaitSemaphores = &continuation,
                .swapchainCount = 1, .pSwapchains = &swapchain, .pImageIndices = &applicationImage};
            const auto deadline = DeferredPresent::Clock::now();
            auto fake = std::make_shared<InternalFake>();
            fake->presentWait = handle<VkSemaphore>(95);
            expect(worker.beginBatch(1), "fenced presented batch rejected");
            const bool admitted = internal
                ? worker.enqueueInternalReal(info, deadline, internalCopy(fake, 0))
                : worker.enqueue(info, deadline);
            expect(admitted, "fenced presented output rejected");
            worker.closeBatch();
            const auto completion = worker.finish(UINT64_MAX);
            expect(completion && completion->count == 1 && !completion->calls[0].skipped &&
                completion->calls[0].result == lower,
                "fenced presented output was skipped or lost its lower result");
            expect(observedFence == fence && calls == before + 1,
                "an enqueued lower present was retried or lost the application present fence");
            expect(signalledFences().empty(),
                "the layer signalled a present fence that the lower present had received");
        }
    }
    lowerResult = VK_SUCCESS;
}

// RA1: two outputs of one batch, admitted with Reflex IDs 7 and 8, present on the worker each inside its own
// out-of-band pair, one pair after the other: 10(7), present, 11(7), 10(8), present, 11(8).
namespace {
struct SentMarker {
    uint64_t presentId{};
    VkLatencyMarkerNV marker{};
    // Lower presents finished when the marker was sent.
    size_t presentsDone{};
    bool operator==(const SentMarker& other) const {
        return presentId == other.presentId && marker == other.marker && presentsDone == other.presentsDone;
    }
};
std::mutex sentMarkerMutex;
std::vector<SentMarker> sentMarkers;
void VKAPI_CALL recordSentMarker(VkDevice device, VkSwapchainKHR swapchain, const VkSetLatencyMarkerInfoNV* info) {
    expect(device == handle<VkDevice>(9) && swapchain == handle<VkSwapchainKHR>(11) && info,
        "a worker marker went to the wrong device or swapchain");
    const auto presentsDone = presentedIds().size();
    const std::lock_guard lock(sentMarkerMutex);
    sentMarkers.push_back({info->presentID, info->marker, presentsDone});
}
}

void reflexMarkersEncloseEachWorkerPresent() {
    clearPresentLog();
    {
        const std::lock_guard lock(sentMarkerMutex);
        sentMarkers.clear();
    }
    lowerResult = VK_SUCCESS;
    auto queue = std::make_shared<DeferredPresentQueue>();
    queue->queue = handle<VkQueue>(7);
    DeferredPresent worker(queue, present);
    worker.setReflexMarkers({.device = handle<VkDevice>(9), .mark = recordSentMarker});
    const auto swapchain = handle<VkSwapchainKHR>(11);
    const auto wait = handle<VkSemaphore>(12);
    uint32_t image = 0;
    const VkPresentInfoKHR info{.sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR,
        .waitSemaphoreCount = 1, .pWaitSemaphores = &wait,
        .swapchainCount = 1, .pSwapchains = &swapchain, .pImageIndices = &image};
    const auto deadline = DeferredPresent::Clock::now();
    expect(worker.beginBatch(2), "reflex batch rejected");
    expect(worker.enqueue(info, deadline, false, {}, false, 7), "the output with Reflex ID 7 was rejected");
    image = 1;
    expect(worker.enqueue(info, deadline, false, {}, false, 8), "the output with Reflex ID 8 was rejected");
    worker.closeBatch();
    const auto completion = worker.finish(UINT64_MAX);
    expect(completion && completion->count == 2 && !completion->calls[0].skipped && !completion->calls[1].skipped &&
        completion->calls[0].result == VK_SUCCESS && completion->calls[1].result == VK_SUCCESS,
        "a Reflex output was skipped or lost its lower result");
    std::vector<SentMarker> sent;
    {
        const std::lock_guard lock(sentMarkerMutex);
        sent = sentMarkers;
    }
    const std::vector<SentMarker> expected{
        {7, VK_LATENCY_MARKER_OUT_OF_BAND_PRESENT_START_NV, 0},
        {7, VK_LATENCY_MARKER_OUT_OF_BAND_PRESENT_END_NV, 1},
        {8, VK_LATENCY_MARKER_OUT_OF_BAND_PRESENT_START_NV, 1},
        {8, VK_LATENCY_MARKER_OUT_OF_BAND_PRESENT_END_NV, 2},
    };
    expect(sent == expected, "the worker's out-of-band pairs did not each enclose one lower present in order");
}

// (X3d) A generated output that skips for want of a lower image signals its application fence once.
void skippedGeneratedCopySignalsItsFenceOnce() {
    auto queue = std::make_shared<DeferredPresentQueue>();
    queue->queue = handle<VkQueue>(7);
    DeferredPresent worker(queue, recordingPresent, VK_NULL_HANDLE, fenceSubmit);
    copySubmits.clear(); copyPresents.clear(); copyAcquireCalls = 0; copyAcquireResult = VK_NOT_READY;
    clearSignalledFences();
    const auto swapchain = handle<VkSwapchainKHR>(11);
    const auto realWait = handle<VkSemaphore>(12);
    const auto fence = handle<VkFence>(0x44);
    VkSwapchainPresentFenceInfoEXT fences{
        .sType = VK_STRUCTURE_TYPE_SWAPCHAIN_PRESENT_FENCE_INFO_EXT,
        .swapchainCount = 1, .pFences = &fence,
    };
    uint32_t realImage = 4;
    const VkPresentInfoKHR realInfo{.sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR,
        .waitSemaphoreCount = 1, .pWaitSemaphores = &realWait,
        .swapchainCount = 1, .pSwapchains = &swapchain, .pImageIndices = &realImage};
    const auto copy = generatedCopy();
    const auto deadline = DeferredPresent::Clock::now();
    expect(worker.beginBatch(2), "fenced skipped generated batch rejected");
    expect(worker.enqueueGeneratedCopy(swapchain, &fences, deadline, copy),
        "fenced skipped generated copy rejected");
    expect(worker.enqueue(realInfo, deadline + 1ms), "real output rejected after fenced skipped generated copy");
    worker.closeBatch();
    const auto completion = worker.finish(UINT64_MAX);
    expect(completion && completion->count == 2 && completion->calls[0].skipped &&
        !completion->calls[1].skipped,
        "fenced generated output was not a skip ahead of the real output");
    expect(copySubmits.size() == 1 && copySubmits.front().fence == handle<VkFence>(64) &&
        copyPresents.size() == 1 && copyPresents[0] == std::pair{4u, realWait},
        "fenced generated skip presented an image or lost the real output");
    expect(signalledFences() == std::vector{fence},
        "a skipped generated output's application present fence was not signalled exactly once");
    copyAcquireResult = VK_SUCCESS;
}

// RP1: a real after a generated output of its batch is presented earlier by the preset lead, and its offset is that lead
// (negative). With the lead off the real keeps its slot. Where the lead would pass the quarter-interval floor after the
// generated output's unmoved start, the real stops at that floor instead.
void realPresentLeadMovesRealEarlier() {
    struct Outcome {
        DeferredPresent::Completion done;
        DeferredPresent::Clock::time_point first;
    };
    const auto leadBatch = [](const bool on, const std::chrono::nanoseconds preset,
            const std::chrono::nanoseconds interval, const bool markersAvailable = true) {
        auto pool = std::make_shared<PreparedPool>();
        preparedPool = pool.get();
        copySubmits.clear();
        auto queue = std::make_shared<DeferredPresentQueue>();
        queue->queue = handle<VkQueue>(7);
        if (markersAvailable) {
            queue->marker = std::make_shared<int>(0);
            queue->readMarkerSamples = [](void*, uint64_t*, PresentMarkerSample*, size_t) noexcept -> size_t {
                return 0;
            };
        }
        setRealPresentLeadConfigured(on);
        DeferredPresent worker(queue, preparedPresent);
        DeferredPresentTestAccess::setRealLead(worker, preset);
        const auto swapchain = handle<VkSwapchainKHR>(11);
        const auto wait = handle<VkSemaphore>(12);
        const uint32_t image = 4;
        const VkPresentInfoKHR real{.sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR,
            .waitSemaphoreCount = 1, .pWaitSemaphores = &wait,
            .swapchainCount = 1, .pSwapchains = &swapchain, .pImageIndices = &image};
        const auto first = DeferredPresent::Clock::now() + 60ms;
        expect(worker.beginBatch(2, {.overlap = true, .outputInterval = interval}), "lead batch rejected");
        expect(worker.enqueueGeneratedCopy(swapchain, nullptr, first, preparedCopy()),
            "lead generated output rejected");
        const DeferredPresent::InternalRealCopy realCopy{.owner = pool, .tryAcquire = poolRealAcquire,
            .submit = poolRealSubmit, .abandon = poolRealAbandon};
        expect(worker.enqueueInternalReal(real, first + interval, realCopy), "lead real rejected");
        worker.closeBatch();
        const auto done = worker.finish(UINT64_MAX);
        setRealPresentLeadConfigured(false);
        expect(done && done->count == 2 && done->result == VK_SUCCESS && !done->calls[0].skipped &&
            !done->calls[1].skipped, "lead batch failed");
        return Outcome{*done, first};
    };
    // ES1: the real is planned one interval after the generated output's unmoved scheduled slot (or its own slot, when
    // that is later), not after its actual start.
    const auto plannedReal = [](const Outcome& outcome, const std::chrono::nanoseconds interval) {
        return std::max(outcome.first, outcome.done.calls[0].scheduled - outcome.done.calls[0].offset) + interval;
    };

    const auto leadOn = leadBatch(true, 1ms, 10ms);
    const auto& generated = leadOn.done.calls[0];
    const auto& leadReal = leadOn.done.calls[1];
    expect(generated.offset == 0ns, "the generated output took an offset from the real present lead");
    expect(leadReal.offset == -1ms && leadReal.scheduled == plannedReal(leadOn, 10ms) - 1ms,
        "the real output was not presented 1 ms earlier with the lead on");

    const auto leadOff = leadBatch(false, 1ms, 10ms);
    expect(leadOff.done.calls[1].offset == 0ns && leadOff.done.calls[1].scheduled == plannedReal(leadOff, 10ms),
        "the real output moved with the lead off");

    const auto noMarkers = leadBatch(true, 1ms, 10ms, false);
    expect(noMarkers.done.calls[1].offset == 0ns &&
            noMarkers.done.calls[1].scheduled == plannedReal(noMarkers, 10ms),
        "the real output moved without an available marker stream");

    // A 3 ms interval and a 2.5 ms lead: the lead would reach 0.5 ms after the generated start, under the quarter-interval
    // floor of 0.75 ms, so the real stops at that floor.
    const auto floorBatch = leadBatch(true, 2500us, 3ms);
    const auto& floorGenerated = floorBatch.done.calls[0];
    const auto& floorReal = floorBatch.done.calls[1];
    // ES1: the real's unmoved slot is its own first + 3 ms; the lead floor still moves it to the start plus a quarter.
    expect(floorReal.scheduled == floorGenerated.unmovedStart() + 750us &&
            floorReal.offset == floorReal.scheduled - (floorBatch.first + 3ms),
        "the real output went before the generated output's start plus a quarter interval");
}

// FI2: a real copied at its present call on the game queue. The copy is made at admission, so the worker never calls
// tryAcquire or submit for it. It is presented at its deadline with the call's lower index and wait, and it is call-held
// from admission until its present returns.
void internalRealCallPreparedAtCall() {
    auto queue = std::make_shared<DeferredPresentQueue>();
    queue->queue = handle<VkQueue>(7);
    DeferredPresent worker(queue, recordingPresent);
    copyPresents.clear();
    const auto swapchain = handle<VkSwapchainKHR>(11);
    const auto continuation = handle<VkSemaphore>(12);
    uint32_t applicationImage = 1;
    const VkPresentInfoKHR info{.sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR,
        .waitSemaphoreCount = 1, .pWaitSemaphores = &continuation,
        .swapchainCount = 1, .pSwapchains = &swapchain, .pImageIndices = &applicationImage};
    auto fake = std::make_shared<InternalFake>();
    fake->callLower = 5;
    fake->callWait = handle<VkSemaphore>(96);
    expect(worker.beginBatch(1), "call-prepared batch rejected");
    InlineCallOutcome outcome{};
    expect(worker.enqueueInternalReal(info, DeferredPresent::Clock::now() + 5ms, internalCallCopy(fake, 1, 4),
            {}, 0, &outcome), "call-prepared internal real rejected");
    expect(outcome == InlineCallOutcome::Call && fake->callCalls == 1, "the copy was not made at the present call");
    expect(fake->callQueue == handle<VkQueue>(9) && fake->callContinuation == continuation,
        "the call copy used the wrong queue or continuation");
    expect(worker.callHeldOutputs() == 1, "a call-prepared real was not counted as call-held before its present");
    worker.closeBatch();
    const auto completion = worker.finish(UINT64_MAX);
    expect(completion && completion->count == 1 && completion->result == VK_SUCCESS &&
        !completion->calls[0].skipped, "call-prepared real was skipped or failed");
    expect(completion->calls[0].callPrepared && completion->calls[0].internalPrepared &&
        !completion->calls[0].workerCopy && completion->calls[0].imageIndex == 5 &&
        completion->calls[0].presentWait == handle<VkSemaphore>(96),
        "call-prepared real did not record its lower index, wait and call copy");
    expect(fake->tryCalls == 0 && fake->submits == 0 && fake->abandons == 0,
        "call-prepared real called the worker's acquire, submit or abandon");
    expect(copyPresents.size() == 1 && copyPresents[0] == std::pair{5u, handle<VkSemaphore>(96)},
        "call-prepared real was not presented exactly once with its lower index and wait");
    expect(worker.callHeldOutputs() == 0, "a presented call-prepared real stayed call-held");
}

// FI2: a call-prepared real in flight when the worker is stopped is still presented, as an F9b prepared real is. The stop
// follows a 50 ms wait, so the worker has taken the job and is inside its 300 ms deadline wait when stopping is set.
void internalRealCallPreparedWhileStopping() {
    auto queue = std::make_shared<DeferredPresentQueue>();
    queue->queue = handle<VkQueue>(7);
    copyPresents.clear();
    const auto swapchain = handle<VkSwapchainKHR>(11);
    const auto continuation = handle<VkSemaphore>(12);
    uint32_t applicationImage = 1;
    const VkPresentInfoKHR info{.sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR,
        .waitSemaphoreCount = 1, .pWaitSemaphores = &continuation,
        .swapchainCount = 1, .pSwapchains = &swapchain, .pImageIndices = &applicationImage};
    auto fake = std::make_shared<InternalFake>();
    fake->callLower = 5;
    fake->callWait = handle<VkSemaphore>(96);
    DeferredPresent worker(queue, recordingPresent);
    expect(worker.beginBatch(1), "stopping call-prepared batch rejected");
    InlineCallOutcome outcome{};
    expect(worker.enqueueInternalReal(info, DeferredPresent::Clock::now() + 300ms, internalCallCopy(fake, 1, 4),
            {}, 0, &outcome) && outcome == InlineCallOutcome::Call, "stopping call-prepared internal real rejected");
    worker.closeBatch();
    std::this_thread::sleep_for(50ms);
    DeferredPresentTestAccess::requestStop(worker);
    const auto completion = worker.finish(UINT64_MAX);
    expect(completion && completion->count == 1 && completion->result == VK_SUCCESS &&
        !completion->calls[0].skipped, "a call-prepared real was abandoned while stopping");
    expect(completion->calls[0].callPrepared && fake->tryCalls == 0 && fake->submits == 0 && fake->abandons == 0,
        "a call-prepared real while stopping called the worker's acquire, submit or abandon");
    expect(copyPresents.size() == 1 && copyPresents[0] == std::pair{5u, handle<VkSemaphore>(96)},
        "a call-prepared real while stopping was not presented with its lower index and wait");
}

// FI2: a refused call copy (no free lower image) leaves the application image for the worker, exactly as today. A zero
// call budget never asks for the copy.
void internalRealCallRefusedFallsBack() {
    for (const bool zeroBudget : {false, true}) {
        auto queue = std::make_shared<DeferredPresentQueue>();
        queue->queue = handle<VkQueue>(7);
        DeferredPresent worker(queue, recordingPresent);
        copyPresents.clear();
        const auto swapchain = handle<VkSwapchainKHR>(11);
        const auto continuation = handle<VkSemaphore>(12);
        uint32_t applicationImage = 1;
        const VkPresentInfoKHR info{.sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR,
            .waitSemaphoreCount = 1, .pWaitSemaphores = &continuation,
            .swapchainCount = 1, .pSwapchains = &swapchain, .pImageIndices = &applicationImage};
        auto fake = std::make_shared<InternalFake>();
        fake->callResult = VK_NOT_READY;
        fake->lowerIndex = 6;
        fake->presentWait = handle<VkSemaphore>(95);
        expect(worker.beginBatch(1), "refused call-copy batch rejected");
        InlineCallOutcome outcome = InlineCallOutcome::Call;
        expect(worker.enqueueInternalReal(info, DeferredPresent::Clock::now() + 5ms,
                internalCallCopy(fake, 1, zeroBudget ? 0 : 4), {}, 0, &outcome),
            "refused call copy rejected the internal real");
        // FP1: a zero budget refuses before the copy (budget); a not-ready lower image is an acquire fallback.
        expect(!inlineCallServed(outcome) && outcome == (zeroBudget ? InlineCallOutcome::Budget : InlineCallOutcome::Acquire),
            "a refused call copy was not classified by its reason");
        expect(worker.callHeldOutputs() == 0, "a refused call copy was counted as call-held");
        expect(fake->callCalls == (zeroBudget ? 0 : 1),
            "a zero call budget asked for the copy, or a budget that allows it did not");
        worker.closeBatch();
        const auto completion = worker.finish(UINT64_MAX);
        expect(completion && completion->count == 1 && completion->result == VK_SUCCESS &&
            !completion->calls[0].skipped, "a refused call copy was skipped");
        expect(!completion->calls[0].callPrepared && completion->calls[0].workerCopy &&
            completion->calls[0].imageIndex == 6, "a refused call copy did not fall back to the worker copy");
        expect(fake->tryCalls == 1 && fake->submits == 1 && fake->abandons == 0,
            "the worker did not acquire and submit once after a refused call copy");
        expect(copyPresents.size() == 1 && copyPresents[0] == std::pair{6u, handle<VkSemaphore>(95)},
            "a refused call copy was not presented once by the worker with its own lower image");
    }
}

// FI2: a call copy whose submit fails has consumed the application image. The job settles as an error skip: nothing is
// presented, and the image is neither acquired nor abandoned again.
void internalRealCallSubmitErrorSettles() {
    auto queue = std::make_shared<DeferredPresentQueue>();
    queue->queue = handle<VkQueue>(7);
    DeferredPresent worker(queue, recordingPresent);
    copyPresents.clear();
    const auto swapchain = handle<VkSwapchainKHR>(11);
    const auto continuation = handle<VkSemaphore>(12);
    uint32_t applicationImage = 1;
    const VkPresentInfoKHR info{.sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR,
        .waitSemaphoreCount = 1, .pWaitSemaphores = &continuation,
        .swapchainCount = 1, .pSwapchains = &swapchain, .pImageIndices = &applicationImage};
    auto fake = std::make_shared<InternalFake>();
    fake->callResult = VK_ERROR_DEVICE_LOST;
    expect(worker.beginBatch(1), "failed call-copy batch rejected");
    InlineCallOutcome outcome{};
    expect(worker.enqueueInternalReal(info, DeferredPresent::Clock::now() + 5ms, internalCallCopy(fake, 1, 4),
            {}, 0, &outcome), "failed call copy rejected the internal real");
    expect(outcome == InlineCallOutcome::Other && fake->callCalls == 1,
        "the consumed call copy was not admitted as prepared, or its error was not classified as other");
    worker.closeBatch();
    const auto completion = worker.finish(UINT64_MAX);
    expect(completion && completion->count == 1 && completion->calls[0].skipped &&
        completion->calls[0].skipReason == DeferredPresent::SkipReason::Error,
        "a failed call copy did not settle as an error skip");
    expect(fake->tryCalls == 0 && fake->submits == 0 && fake->abandons == 0,
        "a failed call copy was acquired, submitted or abandoned again");
    expect(copyPresents.empty(), "a failed call copy was presented");
    expect(worker.callHeldOutputs() == 0, "a settled failed call copy stayed call-held");
}

// FI2 rule 2: a call budget of one holds one real at the call. A second real in the same batch finds no room, so it is
// not copied at the call and takes the worker's copy, which does not count toward the call budget.
void internalRealCallBudgetLimitsSecondReal() {
    auto queue = std::make_shared<DeferredPresentQueue>();
    queue->queue = handle<VkQueue>(7);
    DeferredPresent worker(queue, recordingPresent);
    copyPresents.clear();
    const auto swapchain = handle<VkSwapchainKHR>(11);
    const auto continuation = handle<VkSemaphore>(12);
    uint32_t applicationImage = 1;
    const VkPresentInfoKHR info{.sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR,
        .waitSemaphoreCount = 1, .pWaitSemaphores = &continuation,
        .swapchainCount = 1, .pSwapchains = &swapchain, .pImageIndices = &applicationImage};
    auto fake = std::make_shared<InternalFake>();
    fake->callLower = 5;
    fake->callWait = handle<VkSemaphore>(96);
    fake->lowerIndex = 6;
    fake->presentWait = handle<VkSemaphore>(95);
    expect(worker.beginBatch(2), "two-output call batch rejected");
    InlineCallOutcome first{}, second{};
    expect(worker.enqueueInternalReal(info, DeferredPresent::Clock::now() + 2ms, internalCallCopy(fake, 1, 1),
            {}, 0, &first), "first call real rejected");
    expect(worker.enqueueInternalReal(info, DeferredPresent::Clock::now() + 4ms, internalCallCopy(fake, 2, 1),
            {}, 0, &second), "second call real rejected");
    expect(first == InlineCallOutcome::Call && second == InlineCallOutcome::Budget && fake->callCalls == 1,
        "a call budget of one did not hold exactly one call copy, or the second real was not budget-refused");
    expect(worker.callHeldOutputs() == 1, "the held call copy was not the only call-held output");
    worker.closeBatch();
    const auto completion = worker.finish(UINT64_MAX);
    expect(completion && completion->count == 2 && completion->result == VK_SUCCESS &&
        !completion->calls[0].skipped && !completion->calls[1].skipped, "a budget-limited batch was skipped or failed");
    expect(completion->calls[0].callPrepared && completion->calls[0].imageIndex == 5,
        "the first real was not presented from its call copy");
    expect(!completion->calls[1].callPrepared && completion->calls[1].workerCopy &&
        completion->calls[1].imageIndex == 6, "the second real did not take the worker copy");
    expect(fake->tryCalls == 1 && fake->submits == 1 && fake->abandons == 0,
        "the second real did not acquire and submit once on the worker");
    expect(copyPresents.size() == 2 && copyPresents[0] == std::pair{5u, handle<VkSemaphore>(96)} &&
        copyPresents[1] == std::pair{6u, handle<VkSemaphore>(95)},
        "the budget-limited batch was not presented once per real with its own lower image");
}

// A busy queue leaves the copy for the worker.
void internalRealCallLockMissFallsBack() {
    auto queue = std::make_shared<DeferredPresentQueue>();
    queue->queue = handle<VkQueue>(7);
    DeferredPresent worker(queue, recordingPresent);
    copyPresents.clear();
    const auto swapchain = handle<VkSwapchainKHR>(11);
    const auto continuation = handle<VkSemaphore>(12);
    uint32_t applicationImage = 1;
    const VkPresentInfoKHR info{.sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR,
        .waitSemaphoreCount = 1, .pWaitSemaphores = &continuation,
        .swapchainCount = 1, .pSwapchains = &swapchain, .pImageIndices = &applicationImage};
    auto fake = std::make_shared<InternalFake>();
    fake->lowerIndex = 6;
    fake->presentWait = handle<VkSemaphore>(95);
    expect(worker.beginBatch(1), "lock-miss batch rejected");
    InlineCallOutcome outcome{};
    {
        const std::lock_guard held(queue->mutex);
        expect(worker.enqueueInternalReal(info, DeferredPresent::Clock::now() + 5ms,
                internalCallCopy(fake, 1, 4), {}, 0, &outcome), "lock-miss real rejected");
    }
    expect(outcome == InlineCallOutcome::Lock && fake->callCalls == 0,
        "a busy queue was not classified as lock");
    worker.closeBatch();
    const auto completion = worker.finish(UINT64_MAX);
    expect(completion && completion->count == 1 && !completion->calls[0].skipped &&
        !completion->calls[0].callPrepared && completion->calls[0].workerCopy,
        "a lock-miss real did not fall back to the worker copy");
    expect(copyPresents.size() == 1 && copyPresents[0] == std::pair{6u, handle<VkSemaphore>(95)},
        "a lock-miss real was not presented once by the worker");
}

namespace {
// XH2a: a scripted lower acquire for one worker real. Its first scripted reason is the take-time preparation's poll
// (prepareInternalReal), which is not counted. Each later reason is a poll of presentInternalReal, and each one that
// finds no image sleeps 5 ms. After the script the acquire succeeds, or abandons on an Error reason.
struct PollScript {
    std::vector<LowerPoll> reasons;
    size_t next{};
    std::atomic_int submits{}, abandons{};
};
VkResult scriptedPollAcquire(void* owner, uint32_t* lowerIndex, LowerPoll* poll) {
    auto& script = *static_cast<PollScript*>(owner);
    if (script.next == script.reasons.size()) {
        *lowerIndex = 5;
        reportPoll(poll, LowerPoll::Acquired);
        return VK_SUCCESS;
    }
    const LowerPoll reason = script.reasons[script.next++];
    std::this_thread::sleep_for(5ms);
    reportPoll(poll, reason);
    return reason == LowerPoll::Error ? VK_ERROR_OUT_OF_DATE_KHR : VK_NOT_READY;
}
VkResult scriptedPollSubmit(void* owner, VkQueue queue, uint32_t, uint32_t, VkSemaphore, VkSemaphore* presentWait) {
    expect(queue == handle<VkQueue>(7), "scripted real submitted on the wrong queue");
    ++static_cast<PollScript*>(owner)->submits;
    *presentWait = handle<VkSemaphore>(97);
    return VK_SUCCESS;
}
VkResult scriptedPollAbandon(void* owner, VkQueue, uint32_t, VkSemaphore) {
    ++static_cast<PollScript*>(owner)->abandons;
    return VK_SUCCESS;
}
}

// XH2a: a worker real's polls are counted by reason, its wait is kept as the window's maximum, and a take resets both. The
// wait runs from the first counted poll that finds no image to the acquire. Its three later sleeps (the second, third and fourth
// counted polls) make at least 15 ms.
void workerRealPollsAreCounted() {
    auto queue = std::make_shared<DeferredPresentQueue>();
    queue->queue = handle<VkQueue>(7);
    DeferredPresent worker(queue, recordingPresent);
    copyPresents.clear();
    const auto swapchain = handle<VkSwapchainKHR>(11);
    const auto continuation = handle<VkSemaphore>(12);
    uint32_t applicationImage = 1;
    const VkPresentInfoKHR info{.sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR,
        .waitSemaphoreCount = 1, .pWaitSemaphores = &continuation,
        .swapchainCount = 1, .pSwapchains = &swapchain, .pImageIndices = &applicationImage};
    // One real with the scripted reasons. The script stays owned here, since the worker may still hold the real.
    struct RealRun {
        std::shared_ptr<PollScript> script;
        WorkerRealPollCounts counts;
        bool skipped{};
    };
    const auto runReal = [&](std::vector<LowerPoll> reasons) {
        RealRun run{.script = std::make_shared<PollScript>()};
        run.script->reasons = std::move(reasons);
        const DeferredPresent::InternalRealCopy copy{
            .owner = run.script, .tryAcquire = scriptedPollAcquire, .submit = scriptedPollSubmit,
            .abandon = scriptedPollAbandon, .applicationIndex = 1,
        };
        expect(worker.beginBatch(1), "scripted real batch rejected");
        expect(worker.enqueueInternalReal(info, DeferredPresent::Clock::now(), copy), "scripted real rejected");
        worker.closeBatch();
        const auto completion = worker.finish(UINT64_MAX);
        expect(completion && completion->count == 1, "scripted real did not complete");
        run.skipped = completion->calls[0].skipped;
        run.counts = worker.takeWorkerRealPollCounts();
        return run;
    };
    // The take-time preparation's poll is the only one: the deadline poll acquires at once. Nothing is counted, no wait.
    const auto fast = runReal({LowerPoll::Acquire});
    expect(!fast.skipped && fast.script->submits == 1 && fast.script->abandons == 0, "the fast real was not presented once");
    expect(fast.counts.fence == 0 && fast.counts.acquire == 0 && fast.counts.error == 0 &&
        fast.counts.waitMaxUs == 0, "a poll that acquired at once was counted or waited");
    // Preparation, then two fence and two acquire misses, then a successful acquire.
    const auto waited = runReal({LowerPoll::Acquire, LowerPoll::Fence, LowerPoll::Fence, LowerPoll::Acquire,
        LowerPoll::Acquire});
    expect(!waited.skipped && waited.script->submits == 1 && waited.script->abandons == 0 && waited.script->next == 5,
        "the waiting real was not presented once after its polls");
    expect(waited.counts.fence == 2 && waited.counts.acquire == 2 &&
        waited.counts.error == 0, "the waiting real's polls were counted under the wrong reason");
    expect(waited.counts.waitMaxUs >= 15000, "the real's wait was shorter than its scripted sleeps");
    // Preparation, then an acquire miss and an error that abandons the real.
    const auto errored = runReal({LowerPoll::Acquire, LowerPoll::Acquire, LowerPoll::Error});
    expect(errored.skipped && errored.script->submits == 0 && errored.script->abandons == 1,
        "the errored real was not abandoned once");
    expect(errored.counts.error == 1 && errored.counts.fence == 0 &&
        errored.counts.acquire == 1, "the errored real's polls were counted under the wrong reason");
    const auto again = worker.takeWorkerRealPollCounts();
    expect(again.fence == 0 && again.acquire == 0 && again.error == 0 && again.waitMaxUs == 0,
        "a take did not reset the worker real poll counts");
}

// The worker holds queue->mutex while this fake present waits for the test to open the gate.
std::atomic<bool> presentGate{};
std::atomic<bool> presentEntered{};
VkResult VKAPI_CALL gatedPresent(VkQueue queue, const VkPresentInfoKHR* info) {
    presentEntered.store(true);
    while (!presentGate.load()) std::this_thread::yield();
    return recordingPresent(queue, info);
}
// XH2 repro (run only with --repro-xh2, not part of the suite). Batch A is a generated output, then one real whose lower
// image is not free: its call copy is refused and the gate keeps the worker's lower acquire not ready, so the worker polls
// it from A's deadline (presentInternalReal). The game's next present call admits batch B on this thread while the worker
// still owns A, as completeDeferredPresentRetainingOverlap and beginDeferredPresentBatch do: finish() retains the newest
// sealed batch, then beginBatch admits the next overlapping one. B is a generated output, then two reals, all ready at
// once. The game stalls 350 ms, the gate opens at the following present call, and both batches are finished in order.
// Prints one line with each output's lateness (started minus its requested deadline) and B's real output spacing.
// Exit 0: B's first output (its generated output, which the worker reaches first) started within 50 ms of its deadline,
// so the defect did not reproduce. Exit 1: it did, because the worker ran B behind A's stalled real. Exit 2: the setup was
// not the scenario above. The line ends with reproduced=1 or reproduced=0; CTest matches reproduced=1, so a broken setup
// (no line) fails.
int internalRealStallHoldsNextBatch() {
    using Milliseconds = std::chrono::duration<double, std::milli>;
    const auto require = [](const bool ok, const char* message) {
        if (!ok) { std::cerr << "xh2-repro: setup: " << message << '\n'; std::exit(2); }
    };
    auto queue = std::make_shared<DeferredPresentQueue>();
    queue->queue = handle<VkQueue>(7);
    DeferredPresent worker(queue, recordingPresent);
    copyPresents.clear();
    const auto swapchain = handle<VkSwapchainKHR>(11);
    const auto continuation = handle<VkSemaphore>(12);
    uint32_t applicationImage = 1;
    const VkPresentInfoKHR info{.sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR,
        .waitSemaphoreCount = 1, .pWaitSemaphores = &continuation,
        .swapchainCount = 1, .pSwapchains = &swapchain, .pImageIndices = &applicationImage};
    std::atomic_bool gate{};
    auto stalled = std::make_shared<InternalFake>();
    stalled->callResult = VK_NOT_READY;
    stalled->lowerIndex = 6;
    stalled->presentWait = handle<VkSemaphore>(95);
    stalled->gate = &gate;
    auto next = std::make_shared<InternalFake>();
    next->lowerIndex = 2;
    next->presentWait = handle<VkSemaphore>(96);

    const auto t0 = DeferredPresent::Clock::now();
    // Batch A: a generated output due at t0, then the real due at t0 + 4 ms. The call copy is refused, so the worker owns the
    // real from its deadline. The generated output is copied and presented before the real is polled.
    require(worker.beginBatch(2, {.overlap = true}), "batch A rejected");
    require(worker.enqueueGeneratedCopy(swapchain, nullptr, t0, generatedCopy()), "batch A's generated output rejected");
    InlineCallOutcome outcome{};
    require(worker.enqueueInternalReal(info, t0 + 4ms, internalCallCopy(stalled, 1, 4), {}, 0, &outcome),
        "stalled real rejected");
    require(outcome == InlineCallOutcome::Acquire, "stalled real was not refused at the call");
    worker.closeBatch();
    // The next present call arrives at t0 + 6 ms, while the worker is polling A's real.
    std::this_thread::sleep_until(t0 + 6ms);
    require(worker.pending() && !worker.hasCompletion(), "batch A finished before the next batch was admitted");
    static_cast<void>(worker.finish(UINT64_MAX, true));
    // Batch B: a generated output due at t0 + 7 ms, then two reals due at t0 + 8 and t0 + 12 ms.
    require(worker.beginBatch(3, {.overlap = true}), "batch B was not admitted while batch A was outputting");
    require(worker.enqueueGeneratedCopy(swapchain, nullptr, t0 + 7ms, generatedCopy()),
        "batch B's generated output rejected");
    require(worker.enqueueInternalReal(info, t0 + 8ms, internalCopy(next, 2)), "batch B's first real rejected");
    applicationImage = 3;
    require(worker.enqueueInternalReal(info, t0 + 12ms, internalCopy(next, 3)), "batch B's second real rejected");
    worker.closeBatch();
    // The game stalls 350 ms. The gate opens at the following present call, before anything waits on A.
    std::this_thread::sleep_for(350ms);
    gate.store(true);
    const auto first = worker.finish(UINT64_MAX);
    const auto second = worker.finish(UINT64_MAX);
    require(first && first->count == 2 && !first->calls[0].skipped && !first->calls[1].skipped &&
        first->calls[1].workerCopy && first->calls[1].imageIndex == 6,
        "the stalled real did not present from its worker copy");
    require(second && second->count == 3 && !second->calls[0].skipped && !second->calls[1].skipped &&
        !second->calls[2].skipped, "batch B was skipped or failed");
    require(stalled->tryCalls > 1, "the stalled real was never polled");
    require(copyPresents.size() == 5 && copyPresents[0] == std::pair{2u, handle<VkSemaphore>(72)} &&
        copyPresents[1] == std::pair{6u, handle<VkSemaphore>(95)} &&
        copyPresents[2] == std::pair{2u, handle<VkSemaphore>(72)} &&
        copyPresents[3] == std::pair{2u, handle<VkSemaphore>(96)} &&
        copyPresents[4] == std::pair{2u, handle<VkSemaphore>(96)},
        "the presents were not A's generated output and real, then B's generated output and two reals, in order");

    const auto aLate = Milliseconds(first->calls[1].started - (t0 + 4ms));
    const auto bGenLate = Milliseconds(second->calls[0].started - (t0 + 7ms));
    const auto b0Late = Milliseconds(second->calls[1].started - (t0 + 8ms));
    const auto b1Late = Milliseconds(second->calls[2].started - (t0 + 12ms));
    const auto spacing = Milliseconds(second->calls[2].started - second->calls[1].started);
    std::cout << std::fixed << std::setprecision(1) << "xh2-repro: a_real_late_ms=" << aLate.count()
              << " b0_late_ms=" << b0Late.count() << " b1_late_ms=" << b1Late.count()
              << " b_spacing_ms=" << spacing.count() << " b_gen_late_ms=" << bGenLate.count();
    // B's first output in worker order is its generated output, which waits behind A's stalled real.
    const bool reproduced = std::abs(bGenLate.count()) > 50.0;
    std::cout << " reproduced=" << (reproduced ? 1 : 0) << '\n';
    return reproduced ? 1 : 0;
}

#if defined(VK_EXT_present_timing)
// PT1 helpers. A request is a VkPresentTimingInfoEXT as the application wrote it; the tests keep it, its node and the presents alive
// until the batch that uses them has finished.
VkPresentTimingInfoEXT relativeRequest(const uint64_t target) {
    return VkPresentTimingInfoEXT{.sType = VK_STRUCTURE_TYPE_PRESENT_TIMING_INFO_EXT,
        .flags = VK_PRESENT_TIMING_INFO_PRESENT_AT_RELATIVE_TIME_BIT_EXT, .targetTime = target,
        .timeDomainId = 9, .presentStageQueries = VK_PRESENT_STAGE_QUEUE_OPERATIONS_END_BIT_EXT,
        .targetTimeDomainPresentStage = VK_PRESENT_STAGE_REQUEST_DEQUEUED_BIT_EXT};
}
VkPresentTimingsInfoEXT requestNode(VkPresentTimingInfoEXT* const timing) {
    return VkPresentTimingsInfoEXT{.sType = VK_STRUCTURE_TYPE_PRESENT_TIMINGS_INFO_EXT,
        .swapchainCount = 1, .pTimingInfos = timing};
}
VkPresentInfoKHR presentOf(const void* const chain, const VkSwapchainKHR* const swapchain, const VkSemaphore* const wait,
        const uint32_t* const image) {
    return VkPresentInfoKHR{.sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR, .pNext = chain,
        .waitSemaphoreCount = 1, .pWaitSemaphores = wait,
        .swapchainCount = 1, .pSwapchains = swapchain, .pImageIndices = image};
}
// The request's fields as the driver receives them: the copy must match the application's struct, pNext included.
bool sameRequest(const VkPresentTimingInfoEXT& a, const VkPresentTimingInfoEXT& b) {
    return a.sType == b.sType && a.pNext == b.pNext && a.flags == b.flags && a.targetTime == b.targetTime &&
        a.timeDomainId == b.timeDomainId && a.presentStageQueries == b.presentStageQueries &&
        a.targetTimeDomainPresentStage == b.targetTimeDomainPresentStage;
}
// One batch of a generated output (no chain) then a real output, waited for. Both presents are the caller's.
void relativeBatch(DeferredPresent& worker, const VkPresentInfoKHR& generated, const VkPresentInfoKHR& real) {
    expect(worker.beginBatch(2), "PT1 batch rejected");
    const auto at = DeferredPresent::Clock::now();
    expect(worker.enqueue(generated, at, true) && worker.enqueue(real, at + 5ms), "PT1 outputs rejected");
    worker.closeBatch();
    const auto done = worker.finish(UINT64_MAX);
    expect(done && done->count == 2, "PT1 batch did not complete");
}
#endif

// PT1: a relative application target is split across its batch. The generated output takes T / L once a real before it has remembered
// T, and the real takes T * (L - g) / L for the g generated outputs presented before it. The first batch has nothing remembered.
void relativeTargetSplitsAcrossBatch() {
#if defined(VK_EXT_present_timing)
    auto queue = std::make_shared<DeferredPresentQueue>();
    queue->queue = handle<VkQueue>(7);
    VkSwapchainKHR swapchain = handle<VkSwapchainKHR>(11);
    VkSemaphore wait = handle<VkSemaphore>(12);
    uint32_t image = 0;
    constexpr uint64_t target = 16'666'666;
    VkPresentTimingInfoEXT timing = relativeRequest(target);
    auto node = requestNode(&timing);
    const auto real = presentOf(&node, &swapchain, &wait, &image);
    const auto generated = presentOf(nullptr, &swapchain, &wait, &image);
    DeferredPresent worker(queue, present);
    clearTimingLog();
    lowerResult = VK_SUCCESS;
    relativeBatch(worker, generated, real);
    relativeBatch(worker, generated, real);
    const auto seen = timingRequests();
    expect(seen.size() == 4, "PT1 batches did not present four outputs");
    // Batch one: nothing is remembered, so the generated output has no timing, and the real takes one half.
    VkPresentTimingInfoEXT half = timing;
    half.targetTime = target / 2;
    expect(!seen[0].requested, "a generated output carried a timing request before any relative real");
    expect(seen[1].requested && sameRequest(seen[1].info, half), "the first real did not take its share of the target");
    // Batch two: the generated output takes T / 2 with no feedback stage; the real takes T / 2 with the application's stages.
    VkPresentTimingInfoEXT share = timing;
    share.targetTime = target / 2;
    share.presentStageQueries = 0;
    expect(seen[2].requested && sameRequest(seen[2].info, share),
        "the generated output did not take its share with no feedback stage");
    expect(seen[3].requested && sameRequest(seen[3].info, half), "the second real did not take its share of the target");
    expect(timing.targetTime == target && node.pTimingInfos == &timing, "the application's request was changed");
    const auto counts = worker.takeTimingRelativeCounts();
    expect(counts.real == 2 && counts.generated == 1 && counts.realLastNs == target / 2 &&
        counts.generatedLastNs == target / 2, "the relative target counts did not match the presents");
    expect(worker.takeTimingRelativeCounts().real == 0, "the relative target counts were not taken");
#endif
}

// PT1: a generated output that is skipped presents nothing, so the real after it takes the whole remembered target.
void skippedGeneratedGivesRealFullTarget() {
#if defined(VK_EXT_present_timing)
    auto queue = std::make_shared<DeferredPresentQueue>();
    queue->queue = handle<VkQueue>(7);
    VkSwapchainKHR swapchain = handle<VkSwapchainKHR>(11);
    VkSemaphore wait = handle<VkSemaphore>(12);
    uint32_t image = 0;
    constexpr uint64_t target = 16'666'666;
    VkPresentTimingInfoEXT timing = relativeRequest(target);
    auto node = requestNode(&timing);
    const auto real = presentOf(&node, &swapchain, &wait, &image);
    const auto generated = presentOf(nullptr, &swapchain, &wait, &image);
    DeferredPresent worker(queue, present);
    clearTimingLog();
    lowerResult = VK_SUCCESS;
    relativeBatch(worker, generated, real);
    // The second batch's generated output finds no lower image and is skipped; its real is the only present of that batch.
    const auto copy = generatedCopy();
    copyAcquireResult = VK_NOT_READY;
    expect(worker.beginBatch(2), "PT1 skip batch rejected");
    const auto at = DeferredPresent::Clock::now();
    expect(worker.enqueueGeneratedCopy(swapchain, nullptr, at, copy) && worker.enqueue(real, at + 5ms),
        "PT1 skip outputs rejected");
    worker.closeBatch();
    const auto done = worker.finish(UINT64_MAX);
    copyAcquireResult = VK_SUCCESS;
    expect(done && done->count == 2 && done->calls[0].skipped && !done->calls[1].skipped,
        "the generated output was not skipped");
    const auto seen = timingRequests();
    expect(seen.size() == 3, "a skipped generated output presented");
    VkPresentTimingInfoEXT half = timing;
    half.targetTime = target / 2;
    expect(seen[1].requested && sameRequest(seen[1].info, half), "the first real did not take its share of the target");
    expect(seen[2].requested && sameRequest(seen[2].info, timing),
        "a real after a skipped generated output did not take the whole target");
    // Neither generated output carried a share: the first had nothing remembered and the second was skipped.
    const auto counts = worker.takeTimingRelativeCounts();
    expect(counts.real == 2 && counts.generated == 0, "a generated output without a share was counted");
#endif
}

// PT1: an absolute target, a zero target and a batch of one output (FG off) are forwarded exactly as the application wrote them. A
// real without a relative target leaves nothing to share, and a real without any request forwards none.
void nonRelativeTimingIsForwardedUnchanged() {
#if defined(VK_EXT_present_timing)
    auto queue = std::make_shared<DeferredPresentQueue>();
    queue->queue = handle<VkQueue>(7);
    VkSwapchainKHR swapchain = handle<VkSwapchainKHR>(11);
    VkSemaphore wait = handle<VkSemaphore>(12);
    uint32_t image = 0;
    constexpr uint64_t target = 16'666'666;
    VkPresentTimingInfoEXT absolute{.sType = VK_STRUCTURE_TYPE_PRESENT_TIMING_INFO_EXT, .flags = 0,
        .targetTime = 1'000'000'000'000, .timeDomainId = 9,
        .presentStageQueries = VK_PRESENT_STAGE_QUEUE_OPERATIONS_END_BIT_EXT,
        .targetTimeDomainPresentStage = VK_PRESENT_STAGE_REQUEST_DEQUEUED_BIT_EXT};
    VkPresentTimingInfoEXT zero = relativeRequest(0);
    VkPresentTimingInfoEXT one = relativeRequest(target);
    auto absoluteNode = requestNode(&absolute);
    auto zeroNode = requestNode(&zero);
    auto oneNode = requestNode(&one);
    const auto absoluteReal = presentOf(&absoluteNode, &swapchain, &wait, &image);
    const auto zeroReal = presentOf(&zeroNode, &swapchain, &wait, &image);
    const auto oneReal = presentOf(&oneNode, &swapchain, &wait, &image);
    const auto bareReal = presentOf(nullptr, &swapchain, &wait, &image);
    const auto generated = presentOf(nullptr, &swapchain, &wait, &image);
    DeferredPresent worker(queue, present);
    clearTimingLog();
    lowerResult = VK_SUCCESS;
    // The first real is absolute, so the second batch's generated output has nothing to share.
    relativeBatch(worker, generated, absoluteReal);
    relativeBatch(worker, generated, zeroReal);
    // One output: no generated output to share with, so the real keeps the whole target.
    expect(worker.beginBatch(1), "PT1 single-output batch rejected");
    const auto at = DeferredPresent::Clock::now();
    expect(worker.enqueue(oneReal, at), "PT1 single output rejected");
    worker.closeBatch();
    expect(worker.finish(UINT64_MAX).has_value(), "PT1 single-output batch did not complete");
    expect(worker.beginBatch(1), "PT1 bare batch rejected");
    expect(worker.enqueue(bareReal, DeferredPresent::Clock::now()), "PT1 bare output rejected");
    worker.closeBatch();
    expect(worker.finish(UINT64_MAX).has_value(), "PT1 bare batch did not complete");
    const auto seen = timingRequests();
    expect(seen.size() == 6, "PT1 batches did not present six outputs");
    expect(!seen[0].requested && seen[1].requested && sameRequest(seen[1].info, absolute),
        "an absolute target was changed or a generated output carried timing");
    expect(!seen[2].requested && seen[3].requested && sameRequest(seen[3].info, zero),
        "a zero target was changed or the absolute real left a remembered target");
    expect(seen[4].requested && sameRequest(seen[4].info, one), "a single-output relative target was changed");
    expect(!seen[5].requested, "a real without a request was given one");
    const auto counts = worker.takeTimingRelativeCounts();
    expect(counts.real == 0 && counts.generated == 0, "non-relative or single-output presents were counted");
#endif
}

// PT1: a real without a relative target forgets the remembered one, so the next batch's generated output carries no timing.
void relativeTargetForgottenAfterAbsoluteReal() {
#if defined(VK_EXT_present_timing)
    auto queue = std::make_shared<DeferredPresentQueue>();
    queue->queue = handle<VkQueue>(7);
    VkSwapchainKHR swapchain = handle<VkSwapchainKHR>(11);
    VkSemaphore wait = handle<VkSemaphore>(12);
    uint32_t image = 0;
    constexpr uint64_t target = 16'666'666;
    VkPresentTimingInfoEXT relative = relativeRequest(target);
    VkPresentTimingInfoEXT absolute{.sType = VK_STRUCTURE_TYPE_PRESENT_TIMING_INFO_EXT, .flags = 0,
        .targetTime = 1'000'000'000'000, .timeDomainId = 9,
        .presentStageQueries = VK_PRESENT_STAGE_QUEUE_OPERATIONS_END_BIT_EXT,
        .targetTimeDomainPresentStage = VK_PRESENT_STAGE_REQUEST_DEQUEUED_BIT_EXT};
    auto relativeNode = requestNode(&relative);
    auto absoluteNode = requestNode(&absolute);
    const auto relativeReal = presentOf(&relativeNode, &swapchain, &wait, &image);
    const auto absoluteReal = presentOf(&absoluteNode, &swapchain, &wait, &image);
    const auto generated = presentOf(nullptr, &swapchain, &wait, &image);
    DeferredPresent worker(queue, present);
    clearTimingLog();
    lowerResult = VK_SUCCESS;
    relativeBatch(worker, generated, relativeReal);
    relativeBatch(worker, generated, absoluteReal);
    relativeBatch(worker, generated, relativeReal);
    const auto seen = timingRequests();
    expect(seen.size() == 6, "PT1 batches did not present six outputs");
    VkPresentTimingInfoEXT half = relative;
    half.targetTime = target / 2;
    VkPresentTimingInfoEXT share = half;
    share.presentStageQueries = 0;
    expect(!seen[0].requested && sameRequest(seen[1].info, half), "the first batch did not take its share");
    expect(seen[2].requested && sameRequest(seen[2].info, share), "the second batch's generated output lost the remembered target");
    expect(sameRequest(seen[3].info, absolute), "the absolute real was changed");
    expect(!seen[4].requested, "the generated output after an absolute real still carried the forgotten target");
    expect(sameRequest(seen[5].info, half), "the third batch's real did not take its share");
#endif
}

// PT1: the remembered target is forgotten when an output is on another swapchain, and after the worker's 250 ms gap.
void relativeTargetForgottenOnSwapchainChangeAndGap() {
#if defined(VK_EXT_present_timing)
    auto queue = std::make_shared<DeferredPresentQueue>();
    queue->queue = handle<VkQueue>(7);
    VkSwapchainKHR swapchainA = handle<VkSwapchainKHR>(11);
    VkSwapchainKHR swapchainB = handle<VkSwapchainKHR>(13);
    VkSemaphore wait = handle<VkSemaphore>(12);
    uint32_t image = 0;
    constexpr uint64_t target = 16'666'666;
    VkPresentTimingInfoEXT timing = relativeRequest(target);
    auto node = requestNode(&timing);
    const auto realA = presentOf(&node, &swapchainA, &wait, &image);
    const auto generatedA = presentOf(nullptr, &swapchainA, &wait, &image);
    const auto realB = presentOf(&node, &swapchainB, &wait, &image);
    const auto generatedB = presentOf(nullptr, &swapchainB, &wait, &image);
    DeferredPresent worker(queue, present);
    clearTimingLog();
    lowerResult = VK_SUCCESS;
    relativeBatch(worker, generatedA, realA);
    // The first output on the second swapchain: the target remembered on the first is not shared.
    relativeBatch(worker, generatedB, realB);
    std::this_thread::sleep_for(260ms);
    // After the gap, the remembered target is forgotten even though the swapchain is the same.
    relativeBatch(worker, generatedB, realB);
    const auto seen = timingRequests();
    expect(seen.size() == 6, "PT1 batches did not present six outputs");
    expect(!seen[0].requested, "a generated output carried a target before any relative real");
    expect(!seen[2].requested, "a generated output on another swapchain shared the remembered target");
    expect(!seen[4].requested, "a generated output after the 250 ms gap shared the remembered target");
    VkPresentTimingInfoEXT half = timing;
    half.targetTime = target / 2;
    expect(sameRequest(seen[1].info, half) && sameRequest(seen[3].info, half) && sameRequest(seen[5].info, half),
        "a real did not take its share of the target");
#endif
}

#if defined(VK_EXT_present_timing)
// PT2 helpers. An absolute request is a target with no relative flag, as the application wrote it. The tests keep the requests,
// their nodes and the presents alive until the batches that use them have finished, as the PT1 helpers do.
VkPresentTimingInfoEXT absoluteTarget(const uint64_t target) {
    return VkPresentTimingInfoEXT{.sType = VK_STRUCTURE_TYPE_PRESENT_TIMING_INFO_EXT, .flags = 0,
        .targetTime = target, .timeDomainId = 9, .presentStageQueries = VK_PRESENT_STAGE_QUEUE_OPERATIONS_END_BIT_EXT,
        .targetTimeDomainPresentStage = VK_PRESENT_STAGE_REQUEST_DEQUEUED_BIT_EXT};
}
// One output of a batch: its present, and whether it is a generated output.
struct BatchOutput {
    const VkPresentInfoKHR* info;
    bool generated;
};
// One batch of outputs in order, waited for. Output i is due 5 ms after output i - 1.
void batchOf(DeferredPresent& worker, const std::vector<BatchOutput>& outputs) {
    expect(worker.beginBatch(outputs.size()), "PT2 batch rejected");
    const auto at = DeferredPresent::Clock::now();
    for (size_t i = 0; i < outputs.size(); ++i)
        expect(worker.enqueue(*outputs[i].info, at + 5ms * static_cast<long>(i), outputs[i].generated),
            "PT2 output rejected");
    worker.closeBatch();
    const auto done = worker.finish(UINT64_MAX);
    expect(done && done->count == outputs.size(), "PT2 batch did not complete");
}
// The request a generated output carries when it takes a share of an absolute interval: no feedback slot, no relative flag.
VkPresentTimingInfoEXT absoluteShare(const uint64_t target) {
    return VkPresentTimingInfoEXT{.sType = VK_STRUCTURE_TYPE_PRESENT_TIMING_INFO_EXT, .flags = 0,
        .targetTime = target, .timeDomainId = 9, .presentStageQueries = 0,
        .targetTimeDomainPresentStage = VK_PRESENT_STAGE_REQUEST_DEQUEUED_BIT_EXT};
}
#endif

// PT2: an absolute target is forwarded unchanged. A generated output of a later batch takes A2 + D * k / L, where A2 and A1 are the
// last two absolute reals presented on the swapchain, D = A2 - A1 and k is its place among the batch's generated outputs. The first
// absolute real gives no share: one real is not an interval.
void absoluteTargetSharesItsIntervalAcrossBatch() {
#if defined(VK_EXT_present_timing)
    auto queue = std::make_shared<DeferredPresentQueue>();
    queue->queue = handle<VkQueue>(7);
    VkSwapchainKHR swapchain = handle<VkSwapchainKHR>(11);
    VkSemaphore wait = handle<VkSemaphore>(12);
    uint32_t image = 0;
    constexpr uint64_t base = 1'000'000'000'000;
    constexpr uint64_t interval = 16'666'666;
    VkPresentTimingInfoEXT first = absoluteTarget(base);
    VkPresentTimingInfoEXT second = absoluteTarget(base + interval);
    VkPresentTimingInfoEXT third = absoluteTarget(base + 2 * interval);
    auto firstNode = requestNode(&first);
    auto secondNode = requestNode(&second);
    auto thirdNode = requestNode(&third);
    const auto firstReal = presentOf(&firstNode, &swapchain, &wait, &image);
    const auto secondReal = presentOf(&secondNode, &swapchain, &wait, &image);
    const auto thirdReal = presentOf(&thirdNode, &swapchain, &wait, &image);
    const auto generated = presentOf(nullptr, &swapchain, &wait, &image);
    DeferredPresent worker(queue, present);
    clearTimingLog();
    lowerResult = VK_SUCCESS;
    batchOf(worker, {{&generated, true}, {&firstReal, false}});
    batchOf(worker, {{&generated, true}, {&secondReal, false}});
    batchOf(worker, {{&generated, true}, {&thirdReal, false}});
    const auto seen = timingRequests();
    expect(seen.size() == 6, "PT2 batches did not present six outputs");
    expect(!seen[0].requested && !seen[2].requested, "a generated output shared an interval before a pair of absolute reals");
    expect(seen[1].requested && sameRequest(seen[1].info, first) && seen[3].requested && sameRequest(seen[3].info, second),
        "an absolute real was not forwarded unchanged");
    // The generated output of the third batch follows the second real: A2 + D / 2 with D = A2 - A1.
    expect(seen[4].requested && sameRequest(seen[4].info, absoluteShare(base + interval + interval / 2)),
        "the generated output did not take its share of the absolute interval");
    expect(seen[5].requested && sameRequest(seen[5].info, third), "the third absolute real was changed");
    expect(first.targetTime == base && second.targetTime == base + interval && third.targetTime == base + 2 * interval,
        "the application's absolute targets were changed");
    const auto counts = worker.takeTimingAbsoluteCounts();
    expect(counts.generated == 1 && counts.generatedLeadNs == interval / 2 && counts.appAbsolute == 3 &&
        counts.appRelative == 0 && counts.appZero == 0, "the absolute counts did not match the presents");
    expect(worker.takeTimingAbsoluteCounts().generated == 0, "the absolute counts were not taken");
#endif
}

// PT2: a batch of four outputs. Its three generated outputs take A2 + D / 4, A2 + 2D / 4 and A2 + 3D / 4 in order.
void absoluteShareSplitsFourOutputs() {
#if defined(VK_EXT_present_timing)
    auto queue = std::make_shared<DeferredPresentQueue>();
    queue->queue = handle<VkQueue>(7);
    VkSwapchainKHR swapchain = handle<VkSwapchainKHR>(11);
    VkSemaphore wait = handle<VkSemaphore>(12);
    uint32_t image = 0;
    constexpr uint64_t base = 2'000'000'000'000;
    constexpr uint64_t interval = 16'666'666;
    VkPresentTimingInfoEXT first = absoluteTarget(base);
    VkPresentTimingInfoEXT second = absoluteTarget(base + interval);
    VkPresentTimingInfoEXT third = absoluteTarget(base + 2 * interval);
    auto firstNode = requestNode(&first);
    auto secondNode = requestNode(&second);
    auto thirdNode = requestNode(&third);
    const auto firstReal = presentOf(&firstNode, &swapchain, &wait, &image);
    const auto secondReal = presentOf(&secondNode, &swapchain, &wait, &image);
    const auto thirdReal = presentOf(&thirdNode, &swapchain, &wait, &image);
    const auto generated = presentOf(nullptr, &swapchain, &wait, &image);
    DeferredPresent worker(queue, present);
    clearTimingLog();
    lowerResult = VK_SUCCESS;
    batchOf(worker, {{&generated, true}, {&firstReal, false}});
    batchOf(worker, {{&generated, true}, {&secondReal, false}});
    batchOf(worker, {{&generated, true}, {&generated, true}, {&generated, true}, {&thirdReal, false}});
    const auto seen = timingRequests();
    expect(seen.size() == 8, "PT2 four-output batch did not present four outputs");
    // The pair is (first, second), so D = interval. The shares are D * k / 4 for k = 1, 2, 3.
    for (uint64_t k = 1; k <= 3; ++k) {
        const auto& output = seen[3 + k];
        expect(output.requested && sameRequest(output.info, absoluteShare(base + interval + interval * k / 4)),
            "a generated output of a four-output batch did not take its share");
    }
    expect(seen[7].requested && sameRequest(seen[7].info, third), "the third absolute real was changed");
    const auto counts = worker.takeTimingAbsoluteCounts();
    expect(counts.generated == 3 && counts.generatedLeadNs == interval * 3 / 4, "the four-output counts did not match");
#endif
}

// PT2: an interval wider than 250 ms, or one that does not go forward, gives no share. The next pair that is valid shares again.
void absoluteIntervalLimitsAreRespected() {
#if defined(VK_EXT_present_timing)
    auto queue = std::make_shared<DeferredPresentQueue>();
    queue->queue = handle<VkQueue>(7);
    VkSwapchainKHR swapchain = handle<VkSwapchainKHR>(11);
    VkSemaphore wait = handle<VkSemaphore>(12);
    uint32_t image = 0;
    constexpr uint64_t ms = 1'000'000;
    constexpr uint64_t base = 3'000'000'000'000;
    VkPresentTimingInfoEXT t1 = absoluteTarget(base);
    VkPresentTimingInfoEXT t2 = absoluteTarget(base + 300 * ms);
    VkPresentTimingInfoEXT t3 = absoluteTarget(base + 301 * ms);
    VkPresentTimingInfoEXT t4 = absoluteTarget(base + 317 * ms);
    VkPresentTimingInfoEXT t5 = absoluteTarget(base + 300 * ms);
    VkPresentTimingInfoEXT t6 = absoluteTarget(base + 320 * ms);
    auto n1 = requestNode(&t1);
    auto n2 = requestNode(&t2);
    auto n3 = requestNode(&t3);
    auto n4 = requestNode(&t4);
    auto n5 = requestNode(&t5);
    auto n6 = requestNode(&t6);
    const auto r1 = presentOf(&n1, &swapchain, &wait, &image);
    const auto r2 = presentOf(&n2, &swapchain, &wait, &image);
    const auto r3 = presentOf(&n3, &swapchain, &wait, &image);
    const auto r4 = presentOf(&n4, &swapchain, &wait, &image);
    const auto r5 = presentOf(&n5, &swapchain, &wait, &image);
    const auto r6 = presentOf(&n6, &swapchain, &wait, &image);
    const auto generated = presentOf(nullptr, &swapchain, &wait, &image);
    DeferredPresent worker(queue, present);
    clearTimingLog();
    lowerResult = VK_SUCCESS;
    batchOf(worker, {{&generated, true}, {&r1, false}});
    batchOf(worker, {{&generated, true}, {&r2, false}});
    // The pair (t1, t2) is 300 ms apart: no share.
    batchOf(worker, {{&generated, true}, {&r3, false}});
    // The pair (t2, t3) is 1 ms apart: the share is t3 + 0.5 ms.
    batchOf(worker, {{&generated, true}, {&r4, false}});
    // The pair (t3, t4) is 16 ms apart: the share is t4 + 8 ms.
    batchOf(worker, {{&generated, true}, {&r5, false}});
    // t5 is before t4, so the pair (t4, t5) goes backwards: no share.
    batchOf(worker, {{&generated, true}, {&r6, false}});
    const auto seen = timingRequests();
    expect(seen.size() == 12, "PT2 limit batches did not present twelve outputs");
    expect(!seen[0].requested && !seen[2].requested && !seen[4].requested,
        "a generated output shared an interval before a valid pair");
    expect(seen[6].requested && sameRequest(seen[6].info, absoluteShare(base + 301 * ms + ms / 2)),
        "a 1 ms pair did not give its share");
    expect(seen[8].requested && sameRequest(seen[8].info, absoluteShare(base + 317 * ms + 8 * ms)),
        "a 16 ms pair did not give its share");
    expect(!seen[10].requested, "a backwards pair gave a share");
    expect(sameRequest(seen[5].info, t3) && sameRequest(seen[7].info, t4) && sameRequest(seen[9].info, t5) &&
        sameRequest(seen[11].info, t6), "an absolute real was changed");
#endif
}

// PT2: a zero target forgets the pair, so the generated output after it has no share. The zero target is counted as zero.
void absoluteZeroTargetForgetsThePair() {
#if defined(VK_EXT_present_timing)
    auto queue = std::make_shared<DeferredPresentQueue>();
    queue->queue = handle<VkQueue>(7);
    VkSwapchainKHR swapchain = handle<VkSwapchainKHR>(11);
    VkSemaphore wait = handle<VkSemaphore>(12);
    uint32_t image = 0;
    constexpr uint64_t base = 4'000'000'000'000;
    constexpr uint64_t interval = 16'666'666;
    VkPresentTimingInfoEXT first = absoluteTarget(base);
    VkPresentTimingInfoEXT second = absoluteTarget(base + interval);
    VkPresentTimingInfoEXT zero = absoluteTarget(0);
    VkPresentTimingInfoEXT third = absoluteTarget(base + 3 * interval);
    auto firstNode = requestNode(&first);
    auto secondNode = requestNode(&second);
    auto zeroNode = requestNode(&zero);
    auto thirdNode = requestNode(&third);
    const auto firstReal = presentOf(&firstNode, &swapchain, &wait, &image);
    const auto secondReal = presentOf(&secondNode, &swapchain, &wait, &image);
    const auto zeroReal = presentOf(&zeroNode, &swapchain, &wait, &image);
    const auto thirdReal = presentOf(&thirdNode, &swapchain, &wait, &image);
    const auto generated = presentOf(nullptr, &swapchain, &wait, &image);
    DeferredPresent worker(queue, present);
    clearTimingLog();
    lowerResult = VK_SUCCESS;
    batchOf(worker, {{&generated, true}, {&firstReal, false}});
    batchOf(worker, {{&generated, true}, {&secondReal, false}});
    // The pair is intact here: the generated output shares it. The zero target then forgets the pair.
    batchOf(worker, {{&generated, true}, {&zeroReal, false}});
    batchOf(worker, {{&generated, true}, {&thirdReal, false}});
    const auto seen = timingRequests();
    expect(seen.size() == 8, "PT2 zero batches did not present eight outputs");
    expect(seen[4].requested && sameRequest(seen[4].info, absoluteShare(base + interval + interval / 2)),
        "the generated output before the zero target did not take its share");
    expect(sameRequest(seen[5].info, zero), "the zero target was changed");
    expect(!seen[6].requested, "a generated output after a zero target still shared the forgotten pair");
    expect(sameRequest(seen[7].info, third), "the third absolute real was changed");
    const auto counts = worker.takeTimingAbsoluteCounts();
    expect(counts.generated == 1 && counts.appZero == 1 && counts.appAbsolute == 3,
        "the zero-target counts did not match the presents");
#endif
}

// PT2: a timeDomainId change starts a new pair: an interval is never taken across domains.
void absoluteDomainChangeForgetsThePair() {
#if defined(VK_EXT_present_timing)
    auto queue = std::make_shared<DeferredPresentQueue>();
    queue->queue = handle<VkQueue>(7);
    VkSwapchainKHR swapchain = handle<VkSwapchainKHR>(11);
    VkSemaphore wait = handle<VkSemaphore>(12);
    uint32_t image = 0;
    constexpr uint64_t base = 5'000'000'000'000;
    constexpr uint64_t interval = 16'666'666;
    VkPresentTimingInfoEXT first = absoluteTarget(base);
    VkPresentTimingInfoEXT second = absoluteTarget(base + interval);
    VkPresentTimingInfoEXT third = absoluteTarget(base + 2 * interval);
    third.timeDomainId = 10;
    VkPresentTimingInfoEXT fourth = absoluteTarget(base + 3 * interval);
    fourth.timeDomainId = 10;
    VkPresentTimingInfoEXT fifth = absoluteTarget(base + 4 * interval);
    fifth.timeDomainId = 10;
    auto firstNode = requestNode(&first);
    auto secondNode = requestNode(&second);
    auto thirdNode = requestNode(&third);
    auto fourthNode = requestNode(&fourth);
    auto fifthNode = requestNode(&fifth);
    const auto firstReal = presentOf(&firstNode, &swapchain, &wait, &image);
    const auto secondReal = presentOf(&secondNode, &swapchain, &wait, &image);
    const auto thirdReal = presentOf(&thirdNode, &swapchain, &wait, &image);
    const auto fourthReal = presentOf(&fourthNode, &swapchain, &wait, &image);
    const auto fifthReal = presentOf(&fifthNode, &swapchain, &wait, &image);
    const auto generated = presentOf(nullptr, &swapchain, &wait, &image);
    DeferredPresent worker(queue, present);
    clearTimingLog();
    lowerResult = VK_SUCCESS;
    batchOf(worker, {{&generated, true}, {&firstReal, false}});
    batchOf(worker, {{&generated, true}, {&secondReal, false}});
    // The pair (first, second) is in domain 9: the share uses it. The real after it is in domain 10 and starts a new pair.
    batchOf(worker, {{&generated, true}, {&thirdReal, false}});
    batchOf(worker, {{&generated, true}, {&fourthReal, false}});
    batchOf(worker, {{&generated, true}, {&fifthReal, false}});
    const auto seen = timingRequests();
    expect(seen.size() == 10, "PT2 domain batches did not present ten outputs");
    expect(seen[4].requested && sameRequest(seen[4].info, absoluteShare(base + interval + interval / 2)),
        "the pair in the first domain did not give its share");
    expect(!seen[6].requested, "a generated output shared an interval across a timeDomainId change");
    VkPresentTimingInfoEXT domainShare = absoluteShare(base + 3 * interval + interval / 2);
    domainShare.timeDomainId = 10;
    expect(seen[8].requested && sameRequest(seen[8].info, domainShare),
        "the pair after the domain change did not give its share in the new domain");
#endif
}

// PT2: a relative real switches the live state. The absolute pair is forgotten and the PT1 relative share takes over; the next
// absolute real starts a new pair, so one real gives no share.
void relativeRealSwitchesTheLiveState() {
#if defined(VK_EXT_present_timing)
    auto queue = std::make_shared<DeferredPresentQueue>();
    queue->queue = handle<VkQueue>(7);
    VkSwapchainKHR swapchain = handle<VkSwapchainKHR>(11);
    VkSemaphore wait = handle<VkSemaphore>(12);
    uint32_t image = 0;
    constexpr uint64_t base = 6'000'000'000'000;
    constexpr uint64_t interval = 16'666'666;
    constexpr uint64_t relative = 16'666'666;
    VkPresentTimingInfoEXT first = absoluteTarget(base);
    VkPresentTimingInfoEXT second = absoluteTarget(base + interval);
    VkPresentTimingInfoEXT relativeOne = relativeRequest(relative);
    VkPresentTimingInfoEXT relativeTwo = relativeRequest(relative);
    VkPresentTimingInfoEXT fifth = absoluteTarget(base + 10 * interval);
    VkPresentTimingInfoEXT sixth = absoluteTarget(base + 11 * interval);
    auto firstNode = requestNode(&first);
    auto secondNode = requestNode(&second);
    auto relativeNode = requestNode(&relativeOne);
    auto relativeNodeTwo = requestNode(&relativeTwo);
    auto fifthNode = requestNode(&fifth);
    auto sixthNode = requestNode(&sixth);
    const auto firstReal = presentOf(&firstNode, &swapchain, &wait, &image);
    const auto secondReal = presentOf(&secondNode, &swapchain, &wait, &image);
    const auto relativeReal = presentOf(&relativeNode, &swapchain, &wait, &image);
    const auto relativeRealTwo = presentOf(&relativeNodeTwo, &swapchain, &wait, &image);
    const auto fifthReal = presentOf(&fifthNode, &swapchain, &wait, &image);
    const auto sixthReal = presentOf(&sixthNode, &swapchain, &wait, &image);
    const auto generated = presentOf(nullptr, &swapchain, &wait, &image);
    DeferredPresent worker(queue, present);
    clearTimingLog();
    lowerResult = VK_SUCCESS;
    batchOf(worker, {{&generated, true}, {&firstReal, false}});
    batchOf(worker, {{&generated, true}, {&secondReal, false}});
    // The absolute pair shares into this batch; the relative real then takes the PT1 split, half its target.
    batchOf(worker, {{&generated, true}, {&relativeReal, false}});
    // The live state is relative: the generated output takes the PT1 share, and the relative real its half.
    batchOf(worker, {{&generated, true}, {&relativeRealTwo, false}});
    // The generated output before the absolute real still takes the relative share; the absolute real then forgets it.
    batchOf(worker, {{&generated, true}, {&fifthReal, false}});
    batchOf(worker, {{&generated, true}, {&sixthReal, false}});
    const auto seen = timingRequests();
    expect(seen.size() == 12, "PT2 switch batches did not present twelve outputs");
    expect(seen[4].requested && sameRequest(seen[4].info, absoluteShare(base + interval + interval / 2)),
        "the absolute pair did not share before the relative real");
    VkPresentTimingInfoEXT half = relativeOne;
    half.targetTime = relative / 2;
    VkPresentTimingInfoEXT halfShare = half;
    halfShare.presentStageQueries = 0;
    expect(seen[5].requested && sameRequest(seen[5].info, half), "the relative real did not take its PT1 split");
    expect(seen[6].requested && sameRequest(seen[6].info, halfShare),
        "the generated output after the relative real did not take the PT1 share");
    expect(seen[7].requested && sameRequest(seen[7].info, half), "the second relative real did not take its PT1 split");
    expect(seen[8].requested && sameRequest(seen[8].info, halfShare),
        "the generated output before the absolute real lost the relative target");
    expect(sameRequest(seen[9].info, fifth), "the absolute real after relative targets was changed");
    expect(!seen[10].requested, "a generated output after an absolute real shared a pair of one real");
    expect(sameRequest(seen[11].info, sixth), "the last absolute real was changed");
    const auto counts = worker.takeTimingAbsoluteCounts();
    expect(counts.generated == 1 && counts.appRelative == 2 && counts.appAbsolute == 4,
        "the switch counts did not match the presents");
#endif
}

// PT2: a presented absolute real on another swapchain starts a new pair, and the 250 ms gap of the worker forgets the pair.
void absolutePairForgottenOnSwapchainChangeAndGap() {
#if defined(VK_EXT_present_timing)
    auto queue = std::make_shared<DeferredPresentQueue>();
    queue->queue = handle<VkQueue>(7);
    VkSwapchainKHR swapchainX = handle<VkSwapchainKHR>(11);
    VkSwapchainKHR swapchainY = handle<VkSwapchainKHR>(13);
    VkSemaphore wait = handle<VkSemaphore>(12);
    uint32_t image = 0;
    constexpr uint64_t base = 7'000'000'000'000;
    constexpr uint64_t interval = 16'666'666;
    VkPresentTimingInfoEXT xFirst = absoluteTarget(base);
    VkPresentTimingInfoEXT xSecond = absoluteTarget(base + interval);
    VkPresentTimingInfoEXT yFirst = absoluteTarget(base);
    VkPresentTimingInfoEXT ySecond = absoluteTarget(base + interval);
    VkPresentTimingInfoEXT yThird = absoluteTarget(base + 2 * interval);
    VkPresentTimingInfoEXT yFourth = absoluteTarget(base + 3 * interval);
    auto xFirstNode = requestNode(&xFirst);
    auto xSecondNode = requestNode(&xSecond);
    auto yFirstNode = requestNode(&yFirst);
    auto ySecondNode = requestNode(&ySecond);
    auto yThirdNode = requestNode(&yThird);
    auto yFourthNode = requestNode(&yFourth);
    const auto xFirstReal = presentOf(&xFirstNode, &swapchainX, &wait, &image);
    const auto xSecondReal = presentOf(&xSecondNode, &swapchainX, &wait, &image);
    const auto yFirstReal = presentOf(&yFirstNode, &swapchainY, &wait, &image);
    const auto ySecondReal = presentOf(&ySecondNode, &swapchainY, &wait, &image);
    const auto yThirdReal = presentOf(&yThirdNode, &swapchainY, &wait, &image);
    const auto yFourthReal = presentOf(&yFourthNode, &swapchainY, &wait, &image);
    const auto generatedX = presentOf(nullptr, &swapchainX, &wait, &image);
    const auto generatedY = presentOf(nullptr, &swapchainY, &wait, &image);
    DeferredPresent worker(queue, present);
    clearTimingLog();
    lowerResult = VK_SUCCESS;
    batchOf(worker, {{&generatedX, true}, {&xFirstReal, false}});
    // X has one real: no pair yet.
    batchOf(worker, {{&generatedX, true}, {&xSecondReal, false}});
    // X now holds a pair, but the first output on Y must not share it.
    batchOf(worker, {{&generatedY, true}, {&yFirstReal, false}});
    // Y holds one real: no pair yet.
    batchOf(worker, {{&generatedY, true}, {&ySecondReal, false}});
    // Y holds the pair (yFirst, ySecond): it shares now.
    batchOf(worker, {{&generatedY, true}, {&yThirdReal, false}});
    // After the 250 ms gap the pair is forgotten, although the swapchain is the same.
    std::this_thread::sleep_for(260ms);
    batchOf(worker, {{&generatedY, true}, {&yFourthReal, false}});
    const auto seen = timingRequests();
    expect(seen.size() == 12, "PT2 swapchain batches did not present twelve outputs");
    expect(!seen[0].requested && !seen[2].requested, "a generated output shared a pair before it had two reals");
    expect(!seen[4].requested, "a generated output on another swapchain shared the absolute pair");
    expect(!seen[6].requested, "a generated output shared a pair it had only one real of");
    expect(seen[8].requested && sameRequest(seen[8].info, absoluteShare(base + interval + interval / 2)),
        "the second swapchain's pair did not share after its second real");
    expect(!seen[10].requested, "a generated output after the 250 ms gap shared the forgotten pair");
    expect(sameRequest(seen[11].info, yFourth) && sameRequest(seen[9].info, yThird),
        "an absolute real was changed");
#endif
}

#if defined(VK_EXT_present_timing)
// One batch of outputs in order, waited for; the batch's completion is returned for its output records.
DeferredPresent::Completion completionOf(DeferredPresent& worker, const std::vector<BatchOutput>& outputs) {
    expect(worker.beginBatch(outputs.size()), "PT4 batch rejected");
    const auto at = DeferredPresent::Clock::now();
    for (size_t i = 0; i < outputs.size(); ++i)
        expect(worker.enqueue(*outputs[i].info, at + 5ms * static_cast<long>(i), outputs[i].generated),
            "PT4 output rejected");
    worker.closeBatch();
    auto done = worker.finish(UINT64_MAX);
    expect(done && done->count == outputs.size(), "PT4 batch did not complete");
    return *done;
}
// Whether an output's Call holds exactly this forwarded request.
bool holdsRequest(const DeferredPresent::Call& call, const uint8_t kind, const uint64_t target, const uint32_t flags,
        const uint32_t stage, const uint64_t domain) {
    return call.timingKind == kind && call.timingTarget == target && call.timingFlags == flags &&
        call.timingStage == stage && call.timingDomainId == domain;
}
#endif

// PT4: each output's Call holds the request it forwarded, which its output record prints: kind 1 for a real's request as written,
// kind 2 for a PT1 split real, kind 3 for a PT1 share, and kind 4 for a PT2 share. An output with no request holds zeros.
void outputCallsHoldTheForwardedRequest() {
#if defined(VK_EXT_present_timing)
    constexpr auto relativeFlag = static_cast<uint32_t>(VK_PRESENT_TIMING_INFO_PRESENT_AT_RELATIVE_TIME_BIT_EXT);
    constexpr auto dequeued = static_cast<uint32_t>(VK_PRESENT_STAGE_REQUEST_DEQUEUED_BIT_EXT);
    constexpr uint32_t domain = 9;
    constexpr uint64_t target = 16'666'666;
    VkSwapchainKHR swapchain = handle<VkSwapchainKHR>(11);
    VkSemaphore wait = handle<VkSemaphore>(12);
    uint32_t image = 0;
    const auto generated = presentOf(nullptr, &swapchain, &wait, &image);
    lowerResult = VK_SUCCESS;

    // PT1: a relative real splits its batch with the generated output in front of it. The first batch remembers nothing.
    {
        VkPresentTimingInfoEXT relative = relativeRequest(target);
        auto relativeNode = requestNode(&relative);
        const auto relativeReal = presentOf(&relativeNode, &swapchain, &wait, &image);
        const auto plainReal = presentOf(nullptr, &swapchain, &wait, &image);
        // The fake present accepts only the test queue, so the split worker presents on it too. It runs before the
        // absolute worker.
        auto splitQueue = std::make_shared<DeferredPresentQueue>();
        splitQueue->queue = handle<VkQueue>(7);
        DeferredPresent split(splitQueue, present);
        const auto first = completionOf(split, {{&generated, true}, {&relativeReal, false}});
        const auto second = completionOf(split, {{&generated, true}, {&relativeReal, false}});
        // The third batch's generated output still takes its share of the remembered target; the real after it has no request.
        const auto third = completionOf(split, {{&generated, true}, {&plainReal, false}});
        expect(holdsRequest(first.calls[0], 0, 0, 0, 0, 0), "a generated output with nothing remembered held a request");
        expect(holdsRequest(first.calls[1], 2, target / 2, relativeFlag, dequeued, domain),
            "the first relative real's split did not reach its output record");
        expect(holdsRequest(second.calls[0], 3, target / 2, relativeFlag, dequeued, domain),
            "the generated output's share did not reach its output record");
        expect(holdsRequest(second.calls[1], 2, target / 2, relativeFlag, dequeued, domain),
            "the second relative real's split did not reach its output record");
        expect(holdsRequest(third.calls[0], 3, target / 2, relativeFlag, dequeued, domain) &&
            holdsRequest(third.calls[1], 0, 0, 0, 0, 0),
            "a real without a request did not hold zeros");
    }

    // PT2: the first two absolute reals leave no interval for a share, so their batches' generated outputs carry no request.
    constexpr uint64_t base = 1'000'000'000'000;
    constexpr uint64_t interval = 16'666'666;
    VkPresentTimingInfoEXT first = absoluteTarget(base);
    VkPresentTimingInfoEXT second = absoluteTarget(base + interval);
    VkPresentTimingInfoEXT third = absoluteTarget(base + 2 * interval);
    auto firstNode = requestNode(&first);
    auto secondNode = requestNode(&second);
    auto thirdNode = requestNode(&third);
    const auto firstReal = presentOf(&firstNode, &swapchain, &wait, &image);
    const auto secondReal = presentOf(&secondNode, &swapchain, &wait, &image);
    const auto thirdReal = presentOf(&thirdNode, &swapchain, &wait, &image);
    auto absoluteQueue = std::make_shared<DeferredPresentQueue>();
    absoluteQueue->queue = handle<VkQueue>(7);
    DeferredPresent absolute(absoluteQueue, present);
    const auto one = completionOf(absolute, {{&generated, true}, {&firstReal, false}});
    const auto two = completionOf(absolute, {{&generated, true}, {&secondReal, false}});
    const auto three = completionOf(absolute, {{&generated, true}, {&thirdReal, false}});
    expect(holdsRequest(one.calls[0], 0, 0, 0, 0, 0) && holdsRequest(one.calls[1], 1, base, 0, dequeued, domain),
        "an absolute real did not hold its own request as written");
    expect(holdsRequest(two.calls[0], 0, 0, 0, 0, 0) && holdsRequest(two.calls[1], 1, base + interval, 0, dequeued, domain),
        "a second absolute real without a share did not hold its request");
    // The third batch's generated output takes A2 + D / 2, which its record shows as kind 4 with no relative flag.
    expect(holdsRequest(three.calls[0], 4, base + interval + interval / 2, 0, dequeued, domain) &&
        holdsRequest(three.calls[1], 1, base + 2 * interval, 0, dequeued, domain),
        "a PT2 share did not reach its output record");
#endif
}

static void commitTimingChecks() {
    using C = dma::CommitClock;
    const auto now = C::time_point{} + 1s;
    const auto target = now + 5ms;
    expect(dma::parseCommitLead("1000") == 1000 && dma::parseCommitLead("2000") == 2000 &&
        !dma::parseCommitLead("") && !dma::parseCommitLead("0") && !dma::parseCommitLead("2001") &&
        !dma::parseCommitLead("-120") && !dma::parseCommitLead("1ms"), "invalid DMA-BUF commit lead accepted");
    expect(dma::commitWake(target, now, 6ms, 0) == target &&
        dma::commitWake(target, now, 0ms, 1000) == target &&
        dma::commitWake(now - 1ms, now, 5ms, 1000) == now - 1ms &&
        dma::commitWake(C::time_point::max(), now, 5ms, 1000) == C::time_point::max(),
        "inactive, late or unbounded output moved");
    expect(dma::commitWake(target, now, 6ms, 1000) == target - 1ms &&
        dma::commitWake(target, now, 4ms, 2000) == target - 1ms &&
        dma::commitWake(now + 50us, now, 4ms, 2000) == now, "commit advance exceeded its budget");
    DeferredPresent::Call call{};
    call.scheduled = target;
    call.started = target - 1ms;
    expect(call.unmovedStart() == call.started, "ordinary output rewrote actual start");
    call.timedCommit = true;
    expect(call.unmovedStart() == target, "early commit pulled the next anchor forward");
    call.started = target + 1ms;
    expect(call.unmovedStart() == call.started, "late commit lost actual start");
    {
        dma::CommitTarget scope(target);
        expect(dma::CommitTarget::current == target, "missing scoped timestamp");
    }
    expect(dma::CommitTarget::current == C::time_point{}, "timestamp leaked to another commit");
}

int main(int argc, char** argv) {
    commitTimingChecks();
    for (int i = 1; i < argc; ++i) {
        if (std::strcmp(argv[i], "--repro-xh2") == 0) return internalRealStallHoldsNextBatch();
        if (std::strcmp(argv[i], "--cross-family-handoff") == 0) {
            crossFamilyHandoff();
            return 0;
        }
    }
    generatedPreparedOrderAndBudget(); generatedPreparationFallbackAndGates();
    generatedPreparedRetirement(); generatedPreparedStop(); generatedPreparationErrors();
    queueRequest();
    privateSubmitWithoutTailIsUnchanged(); privateSubmitAppendsTail();
    privateSubmitFailureLeavesTail(); privateSubmitForeignChainBypassesTail();
    privateSubmitRecordsHistory(); privateSubmitHistoryIgnoresFailure();
    privateSubmitWithoutHistoryRecordsNothing(); skipReasonNamesFollowEnumOrder();
    lifecycle(); boundedBatch(); completePresentationOrder(); readinessDoesNotBlockProducer();
    waitForRetainedId(); observeCopiesWithoutChangingDelivery(); observerLifetimeAndForwarding();
    releasedBatchKeepsSlotsOnJoin(); overlappingBatchRetainsOlder(); overlappingBatchAdmitsAfterWorkerRetires();
    nonOverlappableDoesNotRetain();
    trueFifoBehindFlag();
    trueFifoQueuedBatchHoldsUntilHeadPresents(); trueFifoQueuedMiddleBatchHoldsGame();
    trueFifoSingleBatchDoesNotHoldGame(); ordinaryQueuedBatchDoesNotHoldGame();
    overlapAcquireDoesNotDrainFutureOutputs();
    overlapRingOfThree(); overlapAcceptsPresentId(); lateApplicationIds(false); lateApplicationIds(true); crossBatchChaining();
    twoIdentifiedBatchesJoinTheirOwnRecords(); threeIdentifiedBatchesJoinInAnyOrder();
    timingRequestIsCopiedAndRebuilt(); sixKnownNodesAreAccepted();
    overlappedChainShiftsLaterOutputs();
    justInTimeBatchStartsAtItsReadiness(); justInTimeBatchKeepsQuarterIntervalAfterPreviousReal();
    deadlineAcquireUsesTheNormalPacingSchedule();
    holdOffSpreadsAnEarlyGapAcrossThreeGeneratedSlots();
    holdOffRecoversAfterSecondGeneratedAcquireStalls();
    justInTimeBatchHoldOffStartsAtReadiness();
    chainedBatchHoldStartsAfterReadiness(); chainedBatchHoldOffStartsAtReadiness(); chainedBatchHoldKeepsItsSchedule();
    meteringRespectsCaller();
#if defined(VK_NV_present_metering)
    generatedCopyPresentsAcquiredImage(true);
#endif
    generatedCopyPresentsAcquiredImage(); generatedCopySkipsWithoutImage(); generatedCopySkipsOutOfRangeImage();
    generatedCopyNeedsOpenBatch();
    generatedCopyChainWaitsPreceding(false);
    generatedCopyChainWaitsPreceding(true);
    generatedCopyChainSkipWaitsPreceding();
    generatedCopyAddsPrivateTail(); generatedSkipAddsPrivateTail();
    generatedCopyUnsafeSpacingModes(); generatedCopyTailSurvivesAJoin();
    lateGeneratedCopyPresentsBeforeLimit(); lateGeneratedCopyPastQuarterSkips();
    waitForImageWaitsForLowerImage();
    generatedCopyTailKeepsSpacingWithoutLimit(false);
    generatedCopyTailKeepsSpacingWithoutLimit(true);
    lateGeneratedUsesOneAttempt(); readinessExtensionIsBounded();
    nonOverlapKeepsSkipBehaviour(); compressedPairsAreCounted(); copyTailFloorKeepsAbsoluteSlots();
    copyPhaseKeepsThePresentSlot();
    replacementCarriesPresentMode();
    failedSkipNeverWaitsForMissingSignal();
    rejectedSkipDrainReportsMissingFence();
    lowerFailureDrainsOnce();
    generatedLowerFailureKeepsItsContinuation();
    mailboxReplacesPrivateBatches(true, false);
    mailboxReplacesPrivateBatches(true, true);
    mailboxReplacesPrivateBatches(false, false);
#if defined(VK_KHR_present_id2)
    mailboxReplacesPrivateBatches(true, false, true);
#endif
    mailboxDropFollowsTheRule(); mailboxReplacesBacklog(false); mailboxReplacesBacklog(true);
    unboundedDrainWaitsForLatchedPresent();
    internalRealRetriesThenPresents(); internalRealSurvivesJoinTimeout();
    internalRealErrorAbandonsOnce();
    internalRealAfterGenerated(DeferredPresent::GeneratedCopy::Metering::Off);
#if defined(VK_NV_present_metering)
    internalRealAfterGenerated(DeferredPresent::GeneratedCopy::Metering::CpuPaced);
    internalRealAfterGenerated(DeferredPresent::GeneratedCopy::Metering::DriverPaced);
#endif
    internalRealTeardownPresentsOrAbandons();
    internalRealPreparedBeforeDeadline(); internalRealNotPreparedPollsAtDeadline();
    standaloneRealAcquiresAtDeadlineAndReportsFeedback();
    internalRealPreparedPresentsWhenStopping(); internalRealPreparationErrorAbandonsOnce();
    internalRealPreparationSubmitErrorSkipsWithoutAbandon(); internalRealLockSplitIsProfileOnly();
    internalRealCallPreparedAtCall(); internalRealCallPreparedWhileStopping(); internalRealCallRefusedFallsBack();
    internalRealCallSubmitErrorSettles(); internalRealCallBudgetLimitsSecondReal();
    internalRealCallLockMissFallsBack(); workerRealPollsAreCounted();
    lowerRecordsFollowHistory(); inFlightCallFollowsHistory(); synchronousPresentIsNoted();
    presentsAreNotedWithHistory();
    // X3 last: presentedJobsKeepTheirFenceForTheLowerPresent uses the shared `present` fake, which
    // counts calls for the earlier lifecycle test.
    skippedInternalRealSignalsItsFenceOnce(); stoppedInternalRealSignalsItsFenceOnce();
    preparedInternalRealCompletesLocallyAfterSwapchainError(false);
    preparedInternalRealCompletesLocallyAfterSwapchainError(true);
    presentedJobsKeepTheirFenceForTheLowerPresent(); skippedGeneratedCopySignalsItsFenceOnce();
    reflexMarkersEncloseEachWorkerPresent();
    realPresentLeadMovesRealEarlier();
    // PT1 last: each test clears the timing log it reads; the copy fixtures they use are reset at their end.
    relativeTargetSplitsAcrossBatch(); skippedGeneratedGivesRealFullTarget();
    nonRelativeTimingIsForwardedUnchanged(); relativeTargetForgottenAfterAbsoluteReal();
    relativeTargetForgottenOnSwapchainChangeAndGap();
    // PT2 last: each test clears the timing log it reads; the absolute pairs are per worker, so each test starts from none.
    absoluteTargetSharesItsIntervalAcrossBatch(); absoluteShareSplitsFourOutputs();
    absoluteIntervalLimitsAreRespected(); absoluteZeroTargetForgetsThePair();
    absoluteDomainChangeForgetsThePair(); relativeRealSwitchesTheLiveState();
    absolutePairForgottenOnSwapchainChangeAndGap();
    // PT4 last: the output records read each worker's Calls, so it runs after the PT1 and PT2 rules it reads back.
    outputCallsHoldTheForwardedRequest();
}
