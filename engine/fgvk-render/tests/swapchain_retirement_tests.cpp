/* SPDX-License-Identifier: GPL-3.0-or-later */

#include "swapchain/retirement.hpp"

#include <array>
#include <bit>
#include <cstdint>
#include <cstdlib>
#include <future>
#include <iostream>
#include <string>
#include <string_view>
#include <utility>
#include <vector>

using namespace fgvk::layer;

namespace {
    VkResult extensionQueryResult = VK_SUCCESS;
    VkResult extensionListResult = VK_SUCCESS;
    uint32_t loaderEnumerationCalls{};
    VkResult VKAPI_CALL enumerateLayerExtensions(const char*, uint32_t* count,
            VkExtensionProperties* properties) {
        if (extensionQueryResult != VK_SUCCESS)
            return extensionQueryResult;
        *count = 1;
        if (properties) {
            std::strcpy(properties[0].extensionName, "VK_KHR_surface");
            return extensionListResult;
        }
        return VK_SUCCESS;
    }
    VkResult VKAPI_CALL enumerateLoaderExtensions(const char*, uint32_t* count,
            VkExtensionProperties* properties) {
        ++loaderEnumerationCalls;
        *count = 1;
        if (properties)
            std::strcpy(properties[0].extensionName, "VK_KHR_surface");
        return VK_SUCCESS;
    }
    void expect(const bool condition, const std::string& message) {
        if (!condition) {
            std::cerr << "FAIL: " << message << '\n';
            std::exit(1);
        }
    }
    uint32_t submitCalls{};
    uint32_t consumedWaits{};
    uint32_t failSubmit{};
    VkResult submitFailure{VK_ERROR_DEVICE_LOST};
    std::vector<VkFence> signaledFences;
    VkResult VKAPI_CALL rejectSubmit(VkQueue, uint32_t count,
            const VkSubmitInfo* info, VkFence fence) {
        ++submitCalls;
        expect(count == 1 && info->sType == VK_STRUCTURE_TYPE_SUBMIT_INFO &&
            info->commandBufferCount == 0 && info->signalSemaphoreCount == 0,
            "rejected present must only consume waits and signal retirement fences");
        if (submitCalls == failSubmit)
            return submitFailure;
        for (uint32_t i = 0; i < info->waitSemaphoreCount; ++i) {
            expect(info->pWaitSemaphores[i] != VK_NULL_HANDLE &&
                info->pWaitDstStageMask[i] == VK_PIPELINE_STAGE_ALL_COMMANDS_BIT,
                "rejected present lost a binary wait or used the wrong stage");
        }
        consumedWaits += info->waitSemaphoreCount;
        if (fence != VK_NULL_HANDLE)
            signaledFences.push_back(fence);
        return VK_SUCCESS;
    }

    void rejectedPresentTests() {
        const std::array waits{std::bit_cast<VkSemaphore>(uint64_t{11}),
            std::bit_cast<VkSemaphore>(uint64_t{12})};
        const std::array fences{std::bit_cast<VkFence>(uint64_t{21}),
            VkFence{VK_NULL_HANDLE}, std::bit_cast<VkFence>(uint64_t{23})};
        VkSwapchainPresentFenceInfoEXT fenceInfo{
            .sType = VK_STRUCTURE_TYPE_SWAPCHAIN_PRESENT_FENCE_INFO_EXT,
            .swapchainCount = 3, .pFences = fences.data(),
        };
        std::array<VkResult, 3> results{};
        VkPresentInfoKHR present{
            .sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR,
            .pNext = &fenceInfo,
            .waitSemaphoreCount = 2, .pWaitSemaphores = waits.data(),
            .swapchainCount = 3, .pResults = results.data(),
        };
        const auto reset = [&] {
            submitCalls = consumedWaits = failSubmit = 0;
            submitFailure = VK_ERROR_DEVICE_LOST;
            signaledFences.clear();
            results.fill(VK_SUCCESS);
        };
        for (auto rejection : {VK_ERROR_OUT_OF_DATE_KHR, VK_ERROR_SURFACE_LOST_KHR}) {
            reset();
            expect(completeRejectedPresent(rejectSubmit, VK_NULL_HANDLE, present, rejection) == rejection &&
                submitCalls == 2 && consumedWaits == 2 &&
                signaledFences == std::vector<VkFence>{fences[0], fences[2]} &&
                std::all_of(results.begin(), results.end(), [&](auto r) { return r == rejection; }),
                "rejected batch must consume shared waits once, signal every non-null fence, and fill results");
        }
        for (uint32_t failAt : {1u, 2u}) {
            reset();
            failSubmit = failAt;
            expect(completeRejectedPresent(rejectSubmit, VK_NULL_HANDLE, present,
                VK_ERROR_OUT_OF_DATE_KHR) == VK_ERROR_DEVICE_LOST &&
                submitCalls == failAt && signaledFences.size() == failAt - 1 &&
                std::all_of(results.begin(), results.end(), [](auto r) { return r == VK_ERROR_DEVICE_LOST; }),
                "queue failure must override recreation and stop later fence submissions");
        }
        for (auto failure : {VK_ERROR_OUT_OF_HOST_MEMORY, VK_ERROR_OUT_OF_DEVICE_MEMORY}) {
            for (uint32_t failAt : {1u, 2u}) {
                reset();
                failSubmit = failAt;
                submitFailure = failure;
                const auto expected = failAt == 1 ? failure : VK_ERROR_DEVICE_LOST;
                expect(completeRejectedPresent(rejectSubmit, VK_NULL_HANDLE, present,
                    VK_ERROR_OUT_OF_DATE_KHR) == expected && submitCalls == failAt &&
                    signaledFences.size() == failAt - 1,
                    "partial queue progress cannot report a side-effect-free allocation failure");
            }
        }
        reset();
        present.pNext = nullptr;
        expect(completeRejectedPresent(rejectSubmit, VK_NULL_HANDLE, present,
            VK_ERROR_OUT_OF_DATE_KHR) == VK_ERROR_OUT_OF_DATE_KHR &&
            submitCalls == 1 && consumedWaits == 2 && signaledFences.empty(),
            "fenceless rejected present must still consume waits");
        reset();
        present.waitSemaphoreCount = 0;
        present.pWaitSemaphores = nullptr;
        present.pNext = &fenceInfo;
        expect(completeRejectedPresent(rejectSubmit, VK_NULL_HANDLE, present,
            VK_ERROR_OUT_OF_DATE_KHR) == VK_ERROR_OUT_OF_DATE_KHR &&
            submitCalls == 2 && consumedWaits == 0 && signaledFences.size() == 2,
            "waitless rejected present must still signal fences");
        reset();
        present.pNext = nullptr;
        present.pResults = nullptr;
        expect(completeRejectedPresent(rejectSubmit, VK_NULL_HANDLE, present,
            VK_ERROR_OUT_OF_DATE_KHR) == VK_ERROR_OUT_OF_DATE_KHR && submitCalls == 0,
            "empty rejected present must not enqueue unnecessary work");
    {
        // VKD3D-Proton passes uninitialised stack storage; a stale OUT_OF_DATE
        // from an earlier present must be overwritten by a later success.
        std::array<VkResult, 2> results{VK_ERROR_OUT_OF_DATE_KHR, VK_ERROR_OUT_OF_DATE_KHR};
        const VkPresentInfoKHR batch{
            .sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR,
            .swapchainCount = 2, .pResults = results.data(),
        };
        recordPresentResult(batch, 0, VK_SUCCESS);
        recordPresentResult(batch, 1, VK_SUBOPTIMAL_KHR);
        expect(results[0] == VK_SUCCESS && results[1] == VK_SUBOPTIMAL_KHR,
            "every per-swapchain present result, success included, must be written");
        recordPresentResult(batch, 2, VK_ERROR_DEVICE_LOST);
        expect(results[0] == VK_SUCCESS && results[1] == VK_SUBOPTIMAL_KHR,
            "an index past swapchainCount must not write");
        const VkPresentInfoKHR noResults{.sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR, .swapchainCount = 1};
        recordPresentResult(noResults, 0, VK_SUCCESS);
    }
    }

    // X3: records each empty submit that signals an application present fence.
    std::vector<std::pair<VkQueue, VkFence>> emptySubmits;
    VkResult emptySubmitResult{VK_SUCCESS};
    VkResult VKAPI_CALL recordEmptySubmit(VkQueue queue, uint32_t count,
            const VkSubmitInfo* info, VkFence fence) {
        expect(count == 0 && info == nullptr,
            "an application present fence must be signalled by an empty submit");
        emptySubmits.emplace_back(queue, fence);
        return emptySubmitResult;
    }

    void applicationPresentFenceTests() {
        const auto queue = std::bit_cast<VkQueue>(uint64_t{0x51});
        const std::array fences{std::bit_cast<VkFence>(uint64_t{41}), VkFence{VK_NULL_HANDLE}};
        VkSwapchainPresentFenceInfoEXT fenceInfo{
            .sType = VK_STRUCTURE_TYPE_SWAPCHAIN_PRESENT_FENCE_INFO_EXT,
            .swapchainCount = 2, .pFences = fences.data(),
        };
        VkPresentInfoKHR present{
            .sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR,
            .pNext = &fenceInfo, .swapchainCount = 2,
        };
        // Index selects pFences[index]. A null entry or an index past swapchainCount has no fence.
        expect(applicationPresentFence(present, 0) == fences[0] &&
            applicationPresentFence(present, 1) == VK_NULL_HANDLE &&
            applicationPresentFence(present, 2) == VK_NULL_HANDLE,
            "application present fence lookup did not select pFences[index]");
        fenceInfo.pFences = nullptr;
        expect(applicationPresentFence(present, 0) == VK_NULL_HANDLE,
            "a fence chain without an array reported a fence");
        fenceInfo.pFences = fences.data();
        present.pNext = nullptr;
        expect(applicationPresentFence(present, 0) == VK_NULL_HANDLE,
            "a present without a fence chain reported a fence");

        // Null is a no-op. A fence gets exactly one empty submit on its queue, and its result is returned.
        emptySubmits.clear();
        expect(signalUnforwardedPresentFence(recordEmptySubmit, queue, VK_NULL_HANDLE) == VK_SUCCESS &&
            emptySubmits.empty(),
            "a null application present fence was submitted");
        expect(signalUnforwardedPresentFence(recordEmptySubmit, queue, fences[0]) == VK_SUCCESS &&
            emptySubmits == std::vector{std::pair{queue, fences[0]}},
            "an application present fence was not signalled exactly once on its queue");
        emptySubmitResult = VK_ERROR_DEVICE_LOST;
        expect(signalUnforwardedPresentFence(recordEmptySubmit, queue, fences[0]) == VK_ERROR_DEVICE_LOST &&
            emptySubmits.size() == 2,
            "a failed fence signal lost its result");
        emptySubmitResult = VK_SUCCESS;
    }

    void fencedReleaseSubmitTests() {
        const auto fence = std::bit_cast<VkFence>(uint64_t{1});
        for (const auto error : {VK_ERROR_OUT_OF_HOST_MEMORY, VK_ERROR_OUT_OF_DEVICE_MEMORY}) {
            unsigned calls{};
            expect(submitPresentRelease(fence, [&] {
                return ++calls == 1 ? error : VK_SUCCESS;
            }) == VK_SUCCESS && calls == 2, "a fenced release did not recover from an allocation failure");
        }
        unsigned calls{};
        expect(submitPresentRelease(fence, [&] {
            ++calls;
            return VK_ERROR_OUT_OF_DEVICE_MEMORY;
        }) == VK_ERROR_OUT_OF_DEVICE_MEMORY && calls == 2, "a fenced release must bound its retry");
        calls = 0;
        expect(submitPresentRelease(fence, [&] {
            ++calls;
            return VK_ERROR_DEVICE_LOST;
        }) == VK_ERROR_DEVICE_LOST && calls == 1, "a fenced release retried after device loss");
        calls = 0;
        expect(submitPresentRelease(VK_NULL_HANDLE, [&] {
            ++calls;
            return VK_ERROR_OUT_OF_HOST_MEMORY;
        }) == VK_ERROR_OUT_OF_HOST_MEMORY && calls == 1, "an unfenced release retried");
    }
}

int main() {
    {
        auto query = queryPresentationInstanceExtensions(
            enumerateLayerExtensions, enumerateLoaderExtensions);
        expect(query.result == VK_SUCCESS && query.properties.size() == 1 &&
                loaderEnumerationCalls == 0,
            "A complete next-layer query needs no loader fallback");
        extensionQueryResult = VK_ERROR_LAYER_NOT_PRESENT;
        query = queryPresentationInstanceExtensions(enumerateLayerExtensions, enumerateLoaderExtensions);
        expect(query.result == VK_SUCCESS && query.properties.size() == 1 &&
                loaderEnumerationCalls == 2,
            "A layer-specific query uses real loader count and property results");
        extensionQueryResult = VK_ERROR_INITIALIZATION_FAILED;
        query = queryPresentationInstanceExtensions(enumerateLayerExtensions, enumerateLoaderExtensions);
        expect(query.result == VK_ERROR_INITIALIZATION_FAILED && query.properties.empty() &&
                loaderEnumerationCalls == 2,
            "Other driver errors cannot trigger speculative extension support");
        extensionQueryResult = VK_SUCCESS;
        extensionListResult = VK_INCOMPLETE;
        query = queryPresentationInstanceExtensions(enumerateLayerExtensions, enumerateLoaderExtensions);
        expect(query.result == VK_INCOMPLETE && query.properties.empty(),
            "Incomplete extension lists cannot authorize optional device features");
        query = queryPresentationInstanceExtensions(nullptr, enumerateLoaderExtensions);
        expect(query.result == VK_SUCCESS && query.properties.size() == 1 &&
                loaderEnumerationCalls == 4,
            "A layer without global enumeration uses verified loader capabilities");
        expect(queryPresentationInstanceExtensions(nullptr, nullptr).properties.empty(),
            "Missing both enumeration entrypoints preserves the unsupported fallback");
    }
    {
        const auto extensions = [](std::initializer_list<const char*> names) {
            std::vector<VkExtensionProperties> result;
            for (const auto* name : names) {
                VkExtensionProperties extension{};
                std::strncpy(extension.extensionName, name, VK_MAX_EXTENSION_NAME_SIZE - 1);
                result.push_back(extension);
            }
            return result;
        };
        auto support = surfaceMaintenance1Support(extensions({"VK_KHR_surface",
            "VK_KHR_get_surface_capabilities2", "VK_KHR_surface_maintenance1",
            "VK_EXT_surface_maintenance1"}));
        expect(support.khr && support.ext, "Both surface maintenance spellings have complete dependencies");
        support = surfaceMaintenance1Support(extensions({"VK_KHR_surface",
            "VK_KHR_get_surface_capabilities2", "VK_EXT_surface_maintenance1"}));
        expect(!support.khr && support.ext, "Older EXT-only drivers retain retirement support");
        for (const auto* dependency : {"VK_KHR_surface", "VK_KHR_get_surface_capabilities2"}) {
            support = surfaceMaintenance1Support(extensions({dependency,
                "VK_KHR_surface_maintenance1", "VK_EXT_surface_maintenance1"}));
            expect(!support.khr && !support.ext, "A missing instance dependency disables optional fences");
        }
        support = surfaceMaintenance1Support({});
        expect(!support.khr && !support.ext, "Failed enumeration keeps natural retirement");
    }
    expect(presentationRetirementRequired(true),
        "FG-only contexts need presentation retirement");
    expect(!presentationRetirementRequired(false),
        "An inactive Renderer must not provision presentation fences");
    rejectedPresentTests();
    applicationPresentFenceTests();
    fencedReleaseSubmitTests();
    expect(std::string_view(
            selectSwapchainMaintenance1Extension(true, true, true)
        ) == khrSwapchainMaintenance1ExtensionName,
        "the promoted maintenance1 extension was not preferred");
    expect(std::string_view(
            selectSwapchainMaintenance1Extension(false, true, true)
        ) == VK_EXT_SWAPCHAIN_MAINTENANCE_1_EXTENSION_NAME,
        "the EXT maintenance1 fallback was not selected");
    expect(!selectSwapchainMaintenance1Extension(true, true, false) &&
            !selectSwapchainMaintenance1Extension(false, false, true),
        "maintenance1 was selected without both extension and feature support");

    const std::array<const char*, 1> swapchainExtensions{
        VK_KHR_SWAPCHAIN_EXTENSION_NAME,
    };
    const VkDeviceCreateInfo presentationDevice{
        .sType = VK_STRUCTURE_TYPE_DEVICE_CREATE_INFO,
        .enabledExtensionCount =
            static_cast<uint32_t>(swapchainExtensions.size()),
        .ppEnabledExtensionNames = swapchainExtensions.data(),
    };
    expect(swapchainPresentationEnabled(presentationDevice),
        "a swapchain presentation device was not recognized");

    const VkDeviceCreateInfo computeOnlyDevice{
        .sType = VK_STRUCTURE_TYPE_DEVICE_CREATE_INFO,
    };
    expect(!swapchainPresentationEnabled(computeOnlyDevice),
        "a compute-only device was treated as a presentation device");

    const VkDeviceCreateInfo malformedPresentationDevice{
        .sType = VK_STRUCTURE_TYPE_DEVICE_CREATE_INFO,
        .enabledExtensionCount = 1,
    };
    expect(!swapchainPresentationEnabled(malformedPresentationDevice),
        "a malformed presentation extension list was accepted");

    VkPhysicalDeviceSwapchainMaintenance1FeaturesEXT maintenance{
        .sType =
            VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_SWAPCHAIN_MAINTENANCE_1_FEATURES_EXT,
        .swapchainMaintenance1 = VK_TRUE,
    };
    const std::array<const char*, 1> extensions{
        VK_EXT_SWAPCHAIN_MAINTENANCE_1_EXTENSION_NAME,
    };
    const VkDeviceCreateInfo enabled{
        .sType = VK_STRUCTURE_TYPE_DEVICE_CREATE_INFO,
        .pNext = &maintenance,
        .enabledExtensionCount = static_cast<uint32_t>(extensions.size()),
        .ppEnabledExtensionNames = extensions.data(),
    };
    expect(swapchainMaintenance1Enabled(enabled),
        "enabled maintenance1 extension and feature were not recognized");

    maintenance.swapchainMaintenance1 = VK_FALSE;
    expect(!swapchainMaintenance1Enabled(enabled),
        "a disabled maintenance1 feature was accepted");
    maintenance.swapchainMaintenance1 = VK_TRUE;

    const VkDeviceCreateInfo missingExtension{
        .sType = VK_STRUCTURE_TYPE_DEVICE_CREATE_INFO,
        .pNext = &maintenance,
    };
    expect(!swapchainMaintenance1Enabled(missingExtension),
        "a maintenance1 feature without its extension was accepted");

    const VkDeviceCreateInfo malformedExtensionList{
        .sType = VK_STRUCTURE_TYPE_DEVICE_CREATE_INFO,
        .pNext = &maintenance,
        .enabledExtensionCount = 1,
    };
    expect(!swapchainMaintenance1Enabled(malformedExtensionList),
        "a malformed extension list was dereferenced or accepted");

    const std::array<const char*, 1> khrExtensions{
        khrSwapchainMaintenance1ExtensionName,
    };
    const VkDeviceCreateInfo khrEnabled{
        .sType = VK_STRUCTURE_TYPE_DEVICE_CREATE_INFO,
        .pNext = &maintenance,
        .enabledExtensionCount = static_cast<uint32_t>(khrExtensions.size()),
        .ppEnabledExtensionNames = khrExtensions.data(),
    };
    expect(swapchainMaintenance1Enabled(khrEnabled),
        "the promoted KHR maintenance1 extension was not recognized");

    VkFence fence = VK_NULL_HANDLE;
    const VkSwapchainPresentFenceInfoEXT presentFence{
        .sType = VK_STRUCTURE_TYPE_SWAPCHAIN_PRESENT_FENCE_INFO_EXT,
        .swapchainCount = 1,
        .pFences = &fence,
    };
    expect(findSwapchainPresentFenceInfo(&presentFence) == &presentFence,
        "present-fence pNext lookup failed");
    expect(!upstreamPresentFenceProtectsSwapchain(&presentFence),
        "a null upstream present fence was accepted as lifetime proof");
    fence = std::bit_cast<VkFence>(uint64_t{1});
    expect(upstreamPresentFenceProtectsSwapchain(&presentFence),
        "a valid upstream present fence was not accepted as lifetime proof");
    expect(!upstreamPresentFenceProtectsSwapchain(&presentFence, 1),
        "an out-of-range upstream present fence was accepted");

    const uint64_t presentId = 1;
    const VkPresentIdKHR precedingNode{
        .sType = VK_STRUCTURE_TYPE_PRESENT_ID_KHR,
        .pNext = &presentFence,
        .swapchainCount = 1,
        .pPresentIds = &presentId,
    };
    // Use two real Vulkan structures so the fixture exercises the same mixed
    // ABI chain that production receives from the loader.
    const auto* const chainedPresentFence =
        findSwapchainPresentFenceInfo(&precedingNode);
    expect(chainedPresentFence,
        "present-fence lookup failed behind a preceding pNext node");
    expect(chainedPresentFence->swapchainCount == 1,
        "chained present-fence count changed");
    expect(upstreamPresentFenceProtectsSwapchain(chainedPresentFence),
        "chained present fence was not accepted as lifetime proof");

    expect(swapchainRetirementGracePeriod == std::chrono::milliseconds(50),
        "the compositor retirement grace contract changed unexpectedly");
    expect(retainedSwapchainReplacementWaitNs(SurfaceOrigin::Wayland, false) == 0,
        "native Wayland replacement must poll a retained fence without blocking");
    expect(retainedSwapchainReplacementWaitNs(SurfaceOrigin::Wayland, true) == UINT64_MAX &&
            retainedSwapchainReplacementWaitNs(SurfaceOrigin::Xcb, false) == UINT64_MAX,
        "compositor WSI replacement must collect the retained swapchain before its lower create");
    expect(surfaceRetirementTimeoutNs != UINT64_MAX,
        "surface destruction must not wait unboundedly for a retiring worker");
    expect(surfaceRetirementTimeoutNs >= static_cast<uint64_t>(
            std::chrono::duration_cast<std::chrono::nanoseconds>(
                swapchainRetirementGracePeriod).count()) &&
            surfaceRetirementTimeoutNs <= 2'000'000'000,
        "surface retirement timeout must cover the grace period and stay within 2 s");

    std::mutex retirementMutex;
    {
        const auto owner = lockSwapchainRetirement(retirementMutex, UINT64_MAX);
        expect(owner.owns_lock(),
            "terminal retirement did not acquire mutex ownership");
        auto presentationPoll = std::async(std::launch::async, [&]() {
            return lockSwapchainRetirement(retirementMutex, 0).owns_lock();
        });
        expect(presentationPoll.wait_for(std::chrono::seconds(5)) ==
                std::future_status::ready,
            "presentation retirement waited behind a busy destruction boundary");
        expect(!presentationPoll.get(),
            "presentation retirement acquired an already-owned mutex");
    }
    expect(lockSwapchainRetirement(retirementMutex, 0).owns_lock(),
        "presentation retirement could not resume after terminal ownership ended");

    const auto surfaceA = std::bit_cast<VkSurfaceKHR>(uint64_t{1});
    const auto surfaceB = std::bit_cast<VkSurfaceKHR>(uint64_t{2});
    expect(retiredSwapchainBelongsToSurface(surfaceA, surfaceA),
        "the creating surface did not own terminal retirement");
    expect(!retiredSwapchainBelongsToSurface(surfaceA, surfaceB) &&
            !retiredSwapchainBelongsToSurface(VK_NULL_HANDLE, surfaceA),
        "surface-terminal retirement crossed its exact non-null owner");

    const auto deviceA = reinterpret_cast<VkDevice>(1);
    const auto deviceB = reinterpret_cast<VkDevice>(2);
    const auto swapchainA = std::bit_cast<VkSwapchainKHR>(uint64_t{1});
    expect(shouldRetireRetainedSwapchainBeforeNullOldReplacement(
            VK_NULL_HANDLE, deviceA, surfaceA, deviceA, surfaceA),
        "a retained lower swapchain was not selected for pre-create retirement");
    expect(!shouldRetireRetainedSwapchainBeforeNullOldReplacement(
            swapchainA, deviceA, surfaceA, deviceA, surfaceA) &&
            !shouldRetireRetainedSwapchainBeforeNullOldReplacement(
                VK_NULL_HANDLE, deviceA, surfaceA, deviceB, surfaceA) &&
            !shouldRetireRetainedSwapchainBeforeNullOldReplacement(
                VK_NULL_HANDLE, deviceA, surfaceA, deviceA, surfaceB),
        "pre-create retirement ignored old-swapchain, device, or surface ownership");

    expect(swapchainCreateIsReplacement(swapchainA, false) &&
            swapchainCreateIsReplacement(VK_NULL_HANDLE, true) &&
            !swapchainCreateIsReplacement(VK_NULL_HANDLE, false),
        "replacement classification depended on forwarding a retained old handle");

    expect(presentFenceWillSignal(VK_SUCCESS) &&
            presentFenceWillSignal(VK_SUBOPTIMAL_KHR) &&
            presentFenceWillSignal(VK_ERROR_OUT_OF_DATE_KHR) &&
            presentFenceWillSignal(VK_ERROR_SURFACE_LOST_KHR) &&
#if defined(VK_EXT_present_timing)
            presentFenceWillSignal(VK_ERROR_PRESENT_TIMING_QUEUE_FULL_EXT) &&
#endif
            presentFenceWillSignal(
                VK_ERROR_FULL_SCREEN_EXCLUSIVE_MODE_LOST_EXT
            ),
        "a queued presentation result lost its retirement fence");
    expect(!presentFenceWillSignal(VK_ERROR_OUT_OF_HOST_MEMORY) &&
            !presentFenceWillSignal(VK_ERROR_OUT_OF_DEVICE_MEMORY) &&
            !presentFenceWillSignal(VK_ERROR_DEVICE_LOST),
        "an unqueueable failure retained an unsignalable fence");

#if defined(VK_EXT_present_timing)
    {
        bool associated = presentFenceWillSignal(VK_ERROR_PRESENT_TIMING_QUEUE_FULL_EXT);
        unsigned polls{};
        const auto busy = [&] { ++polls; return false; };
        expect(!retirePresentFence(associated, busy) && associated,
            "image reuse would reset a pending timing-queue-full fence");
        expect(!retirePresentFence(associated, busy) && associated && polls == 2,
            "destruction bypassed a pending timing-queue-full fence");
        expect(retirePresentFence(associated, [] { return true; }) && !associated &&
            retirePresentFence(associated, busy) && polls == 2,
            "the signalled timing-queue-full fence stayed associated");
    }
#endif

    // C1: only native Wayland outside gamescope releases its lower swapchain
    // with the application's destroy. Gamescope and X11 or unknown origins keep
    // the deferred retirement.
    expect(!retainLowerSwapchainAfterDestroy(SurfaceOrigin::Wayland, false),
        "native Wayland retained its lower swapchain past the application destroy");
    expect(retainLowerSwapchainAfterDestroy(SurfaceOrigin::Wayland, true),
        "gamescope Wayland released its lower swapchain without deferred retirement");
    expect(retainLowerSwapchainAfterDestroy(SurfaceOrigin::Xcb, false) &&
            retainLowerSwapchainAfterDestroy(SurfaceOrigin::Xcb, true),
        "Xcb surface released its lower swapchain synchronously");
    expect(retainLowerSwapchainAfterDestroy(SurfaceOrigin::Xlib, false) &&
            retainLowerSwapchainAfterDestroy(SurfaceOrigin::Xlib, true),
        "Xlib surface released its lower swapchain synchronously");
    expect(retainLowerSwapchainAfterDestroy(SurfaceOrigin::Unknown, false) &&
            retainLowerSwapchainAfterDestroy(SurfaceOrigin::Unknown, true),
        "unknown surface origin released its lower swapchain synchronously");

    std::cout << "swapchain retirement tests passed\n";
    return 0;
}
