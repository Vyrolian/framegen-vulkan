/* SPDX-License-Identifier: GPL-3.0-or-later */
#include "swapchain/internal_images.hpp"
#include "swapchain/create_retries.hpp"
#include "swapchain/dmabuf_policy.hpp"
#include "swapchain/live_registry.hpp"
#include "swapchain/retirement.hpp"

#include <array>
#include <atomic>
#include <chrono>
#include <cstddef>
#include <cstdint>
#include <cstdlib>
#include <deque>
#include <functional>
#include <iostream>
#include <mutex>
#include <optional>
#include <stdexcept>
#include <string_view>
#include <thread>
#include <type_traits>
#include <vector>

using namespace fgvk::layer;

namespace {
    void expect(const bool condition, const std::string_view message) {
        if (condition)
            return;
        std::cerr << "FAIL: " << message << '\n';
        std::exit(1);
    }

    template<class T> T handleOf(uintptr_t value) {
        if constexpr (std::is_pointer_v<T>) return reinterpret_cast<T>(value);
        else return static_cast<T>(value);
    }

    void testGeneratedTransfer() {
        constexpr auto rgba = VK_FORMAT_R8G8B8A8_UNORM;
        constexpr auto bgra = VK_FORMAT_B8G8R8A8_UNORM;
        constexpr auto linear = VK_FORMAT_R16G16B16A16_SFLOAT;
        static_assert(outputTexelBytes(linear) == 8 && outputTexelBytes(rgba) == 4 &&
            outputTexelBytes(bgra) == 4 && outputTexelBytes(VK_FORMAT_UNDEFINED) == 0);
        static_assert(generatedTransfer(linear, linear, false, true) == GeneratedTransfer::Direct);
        static_assert(generatedTransfer(linear, linear, true, true) == GeneratedTransfer::Direct);
        static_assert(generatedTransfer(linear, linear, true, false) == GeneratedTransfer::Graphics);
        static_assert(generatedTransfer(linear, rgba, false, true) == GeneratedTransfer::Graphics);
        static_assert(generatedTransfer(rgba, bgra, true, true) == GeneratedTransfer::Convert);
        static_assert(generatedTransfer(rgba, rgba, false, true) == GeneratedTransfer::Direct);
        static_assert(generatedTransfer(rgba, rgba, true, true) == GeneratedTransfer::Direct);
        static_assert(generatedTransfer(rgba, bgra, false, true) == GeneratedTransfer::Graphics);
        static_assert(generatedTransfer(rgba, bgra, true, false) == GeneratedTransfer::Graphics);
        static_assert(generatedTransfer(rgba, VK_FORMAT_B8G8R8A8_SRGB, true, true) == GeneratedTransfer::Graphics);
    }

    void testOutputRoutes() {
        // Three support-query results and eight independent choices, including
        // a transport retained or refused during surface binding.
        constexpr std::array<std::optional<bool>, 3> supportResults{std::nullopt, false, true};
        for (auto support : supportResults) {
            for (unsigned flags = 0; flags < 256; ++flags) {
                const bool gamescope = flags & 1;
                const bool compatible = flags & 2;
                const bool privateGraphics = flags & 4;
                const bool nvOverride = flags & 8;
                const bool computeAllowed = flags & 16;
                const bool dmaCompatible = flags & 32;
                const bool bound = flags & 64;
                const bool computeOnly = flags & 128;

                const auto requested = gamescope
                    ? gamescopeOutputRoute(support, compatible, privateGraphics, nvOverride)
                    : chooseOutputRoute(computeAllowed, compatible, dmaCompatible);
                const auto route = resolveOutputRoute(requested, bound);

                // Check the expected queue responsibilities independently of the route enum.
                const bool direct = compatible && (gamescope
                    ? support == true || (support == false && nvOverride)
                    : computeAllowed);
                const bool split = gamescope && compatible && support == false && privateGraphics && !nvOverride;
                const bool requestDma = !gamescope && !direct && dmaCompatible;
                expect((requested == OutputRoute::Dmabuf) == requestDma, "DMA-BUF request priority");
                expect((route == OutputRoute::Dmabuf) == bound, "actual surface binding wins");
                expect(usesComputeCopies(route) == (bound || direct || split), "copy queue");
                expect(usesComputePresent(route) == (bound || direct), "presentation queue");
                expect(workerSupportsRoute(route, computeOnly) == (!computeOnly || bound || direct),
                    "compute-only worker cannot present on graphics");
            }
        }
    }

    void testLowerCreateRetries() {
        // Stand-in bits keep the retry test independent of the installed Vulkan header version.
        constexpr VkSwapchainCreateFlagsKHR id = 1u << 10;
        constexpr VkSwapchainCreateFlagsKHR timingBit = 1u << 11;
        for (unsigned flags = 0; flags < 16; ++flags) {
            const bool raised = flags & 1;
            const bool owned = flags & 2;
            const bool hasPredecessor = flags & 4;
            const bool suppliedId = flags & 8;
            const unsigned limit = hasPredecessor ? 1u : 1u + raised + owned;
            const auto appFlags = (suppliedId ? id : 0u) | (owned ? 0u : timingBit);
            const auto predecessor = hasPredecessor ? handleOf<VkSwapchainKHR>(1) : VK_NULL_HANDLE;

            // Zero means the driver rejects every attempt.
            for (unsigned succeedAt = 0; succeedAt <= 3; ++succeedAt) {
                VkSwapchainCreateInfoKHR negotiated{
                    .sType = VK_STRUCTURE_TYPE_SWAPCHAIN_CREATE_INFO_KHR,
                    .flags = appFlags,
                    .minImageCount = raised ? 4u : 2u,
                };
                auto driver = negotiated;
                driver.flags |= id | timingBit;
                SwapchainTiming timing{true, 123, driver.flags & ~appFlags, owned};
                unsigned calls = 0;
                const auto result = runLowerCreateAttempts(2, negotiated, driver, timing,
                    [&](LowerCreateAttempt step, VkSwapchainCreateInfoKHR& attempt) {
                        ++calls;
                        const bool dropTiming = owned && calls == 2u + raised;
                        expect((step == LowerCreateAttempt::AsBuilt) == (calls == 1), "first create attempt");
                        expect(attempt.minImageCount == (calls == 1 && raised ? 4u : 2u), "retry image count");
                        expect(attempt.flags == (dropTiming ? appFlags : driver.flags), "preserve application flags");
                        attempt.oldSwapchain = predecessor;
                        return calls == succeedAt ? VK_SUCCESS : VK_ERROR_INITIALIZATION_FAILED;
                    });
                const bool success = succeedAt && succeedAt <= limit;
                expect(calls == (success ? succeedAt : limit), "retry count including predecessor retirement");
                expect(result.status == (success ? VK_SUCCESS : VK_ERROR_INITIALIZATION_FAILED), "driver result");
                expect(result.predecessor == predecessor, "retained predecessor reaches fallback policy");
                expect(retryWithDmabuf(result.status, result.predecessor) == (!success && !hasPredecessor),
                    "DMA-BUF fallback requires an unretired surface");
                expect(negotiated.minImageCount == (success && calls > 1 ? 2u : driver.minImageCount),
                    "publish image count only after successful creation");
                const bool dropped = success && owned && calls == 2u + raised;
                expect(timing.enabled == !dropped && timing.targetStage == (dropped ? 0u : 123u),
                    "publish timing ownership only after successful creation");
            }
        }
    }

    void testDmabufEligibility() {
        static_assert(nvidiaWaylandDriver(0x10de, VK_DRIVER_ID_NVIDIA_PROPRIETARY, 0, 2) ==
            (sizeof(void*) == 8));
        static_assert(!nvidiaWaylandDriver(0x10de, VK_DRIVER_ID_MESA_NVK, 0, 2));
        static_assert(!nvidiaWaylandDriver(0x1002, VK_DRIVER_ID_MESA_RADV, 0, 2));
        static_assert(!nvidiaWaylandDriver(0x10de, VK_DRIVER_ID_NVIDIA_PROPRIETARY, 0, 1));
        static_assert(!nvidiaWaylandDriver(0x10de, VK_DRIVER_ID_NVIDIA_PROPRIETARY, 1, 2));
        static_assert(retryWithDmabuf(VK_ERROR_INITIALIZATION_FAILED, VK_NULL_HANDLE));
        static_assert(!retryWithDmabuf(VK_SUCCESS, VK_NULL_HANDLE));
        static_assert(!retryWithDmabuf(VK_ERROR_DEVICE_LOST, VK_NULL_HANDLE));
        static_assert(!retryWithDmabuf(VK_ERROR_SURFACE_LOST_KHR, VK_NULL_HANDLE));
        static_assert(!retryWithDmabuf(VK_ERROR_OUT_OF_DEVICE_MEMORY, VK_NULL_HANDLE));
        expect(!retryWithDmabuf(VK_ERROR_INITIALIZATION_FAILED, handleOf<VkSwapchainKHR>(1)),
            "cannot retry a retired predecessor");
        static_assert(!usesComputeCopies(OutputRoute::Graphics) && !usesComputePresent(OutputRoute::Graphics));
        static_assert(usesComputeCopies(OutputRoute::Compute) && usesComputePresent(OutputRoute::Compute));
        static_assert(usesComputeCopies(OutputRoute::ComputeCopy) && !usesComputePresent(OutputRoute::ComputeCopy));
        static_assert(usesComputeCopies(OutputRoute::Dmabuf) && usesComputePresent(OutputRoute::Dmabuf));
        static_assert(resolveOutputRoute(OutputRoute::Dmabuf, false) == OutputRoute::Graphics);
        static_assert(resolveOutputRoute(OutputRoute::Graphics, true) == OutputRoute::Dmabuf);
        static_assert(resolveOutputRoute(OutputRoute::Dmabuf, true) == OutputRoute::Dmabuf);
        static_assert(resolveOutputRoute(OutputRoute::Compute, false) == OutputRoute::Compute);
        static_assert(resolveOutputRoute(OutputRoute::ComputeCopy, false) == OutputRoute::ComputeCopy);
        static_assert(gamescopeOutputRoute(false, true, true, true) == OutputRoute::Compute);
        static_assert(gamescopeOutputRoute(false, false, true, true) == OutputRoute::Graphics);
        static_assert(gamescopeOutputRoute(std::nullopt, true, true, true) == OutputRoute::Graphics);
        static_assert(gamescopeOutputRoute(true, true, false, false) == OutputRoute::Compute);
        static_assert(gamescopeOutputRoute(true, true, true, false) == OutputRoute::Compute);
        static_assert(gamescopeOutputRoute(false, true, true, false) == OutputRoute::ComputeCopy);
        static_assert(gamescopeOutputRoute(false, true, false, false) == OutputRoute::Graphics);
        static_assert(gamescopeOutputRoute(std::nullopt, true, true, false) == OutputRoute::Graphics);
        static_assert(gamescopeOutputRoute(true, false, true, false) == OutputRoute::Graphics);
        static_assert(gamescopeOutputRoute(false, false, true, false) == OutputRoute::Graphics);
        using enum ls::OutputPreference;
        static_assert(computePresentAllowed(Auto, nullptr) && dmabufAllowed(Auto, nullptr));
        static_assert(!computePresentAllowed(Dmabuf, nullptr) && dmabufAllowed(Dmabuf, nullptr));
        static_assert(!computePresentAllowed(Graphics, nullptr) && !dmabufAllowed(Graphics, nullptr));
        static_assert(computePresentAllowed(Graphics, "1") && !computePresentAllowed(Auto, "0"));
        static_assert(dmabufAllowed(Graphics, "1") && !dmabufAllowed(Dmabuf, "0"));
        static_assert(chooseOutputRoute(true, true, true) == OutputRoute::Compute);
        static_assert(chooseOutputRoute(true, true, false) == OutputRoute::Compute);
        static_assert(chooseOutputRoute(false, true, true) == OutputRoute::Dmabuf);
        static_assert(chooseOutputRoute(true, false, true) == OutputRoute::Dmabuf);
        static_assert(chooseOutputRoute(false, true, false) == OutputRoute::Graphics);
        static_assert(chooseOutputRoute(true, false, false) == OutputRoute::Graphics);
        VkSwapchainCreateInfoKHR app{
            .sType = VK_STRUCTURE_TYPE_SWAPCHAIN_CREATE_INFO_KHR,
            .minImageCount = 3,
            .imageFormat = VK_FORMAT_R8G8B8A8_UNORM,
            .imageColorSpace = VK_COLOR_SPACE_SRGB_NONLINEAR_KHR,
            .imageExtent = {1920, 1080},
            .imageArrayLayers = 1,
            .imageUsage = VK_IMAGE_USAGE_TRANSFER_DST_BIT,
            .imageSharingMode = VK_SHARING_MODE_EXCLUSIVE,
            .preTransform = VK_SURFACE_TRANSFORM_IDENTITY_BIT_KHR,
            .compositeAlpha = VK_COMPOSITE_ALPHA_OPAQUE_BIT_KHR,
            .presentMode = VK_PRESENT_MODE_IMMEDIATE_KHR,
        };
        expect(dmabufEligible(app, app, false), "ordinary SDR output should be eligible");
        for (auto format : {VK_FORMAT_A2B10G10R10_UNORM_PACK32, VK_FORMAT_A2R10G10B10_UNORM_PACK32,
                            VK_FORMAT_R16G16B16A16_SFLOAT}) {
            auto hdr = app;
            hdr.imageFormat = format;
            const bool linear = format == VK_FORMAT_R16G16B16A16_SFLOAT;
            expect(!computeEligible(hdr, hdr), "high precision SDR selected HDR compute");
            hdr.imageColorSpace = linear ? VK_COLOR_SPACE_EXTENDED_SRGB_LINEAR_EXT : VK_COLOR_SPACE_HDR10_ST2084_EXT;
            expect(computeEligible(hdr, hdr) && !dmabufEligible(hdr, hdr, false), "HDR compute route unavailable");
            expect(outputTexelBytes(format) == (linear ? 8u : 4u), "wrong HDR scratch stride");
            for (const bool x11 : {false, true}) {
                const auto exchange = VK_FORMAT_R16G16B16A16_SFLOAT;
                expect(generatedTransfer(exchange, format, x11, true) ==
                    (linear ? GeneratedTransfer::Direct : GeneratedTransfer::Convert), "wrong HDR copy path");
                expect(generatedTransfer(exchange, format, x11, false) == GeneratedTransfer::Graphics,
                    "external HDR used compute");
            }
            auto other = hdr;
            other.imageColorSpace = linear ? VK_COLOR_SPACE_HDR10_ST2084_EXT : VK_COLOR_SPACE_EXTENDED_SRGB_LINEAR_EXT;
            expect(!computeEligible(other, other) && !computeEligible(hdr, other), "mismatched HDR pair accepted");
            hdr.imageColorSpace = VK_COLOR_SPACE_PASS_THROUGH_EXT;
            expect(!computeEligible(hdr, hdr) && computeEligible(hdr, hdr, true), "Wine HDR gate ignored");
        }
        auto lower = app;
        lower.presentMode = VK_PRESENT_MODE_FIFO_KHR;
        expect(computeEligible(app, lower) && !dmabufEligible(app, lower, false),
            "native compute presentation must keep FIFO available");
        lower.imageExtent.width /= 2;
        expect(!computeEligible(app, lower), "scaled output selected compute");
        lower = app;
        lower.imageUsage = VK_IMAGE_USAGE_COLOR_ATTACHMENT_BIT;
        expect(!computeEligible(app, lower), "compute selected a non-transfer destination");
        lower = app;
        lower.imageSharingMode = VK_SHARING_MODE_CONCURRENT;
        expect(!computeEligible(app, lower), "compute replaced the lower sharing contract");
#if defined(VK_EXT_present_timing) && defined(VK_KHR_present_wait2)
        // DXVK asks about timing, present waits and IDs in one query.
        VkSurfaceCapabilitiesPresentId2KHR ids{
            .sType = VK_STRUCTURE_TYPE_SURFACE_CAPABILITIES_PRESENT_ID_2_KHR, .presentId2Supported = VK_TRUE};
        VkPresentTimingSurfaceCapabilitiesEXT timing{
            .sType = VK_STRUCTURE_TYPE_PRESENT_TIMING_SURFACE_CAPABILITIES_EXT, .pNext = &ids,
            .presentTimingSupported = VK_TRUE, .presentAtAbsoluteTimeSupported = VK_TRUE,
            .presentAtRelativeTimeSupported = VK_TRUE,
            .presentStageQueries = VK_PRESENT_STAGE_QUEUE_OPERATIONS_END_BIT_EXT |
                VK_PRESENT_STAGE_IMAGE_FIRST_PIXEL_OUT_BIT_EXT};
        VkSurfaceCapabilitiesPresentWait2KHR waits{
            .sType = VK_STRUCTURE_TYPE_SURFACE_CAPABILITIES_PRESENT_WAIT_2_KHR,
            .pNext = &timing, .presentWait2Supported = VK_TRUE};
        VkSurfaceCapabilities2KHR caps{.sType = VK_STRUCTURE_TYPE_SURFACE_CAPABILITIES_2_KHR,
            .pNext = &waits, .surfaceCapabilities = {.minImageCount = 2}};
        VkPhysicalDeviceSurfaceInfo2KHR query{.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_SURFACE_INFO_2_KHR};
#if defined(VK_EXT_surface_maintenance1)
        VkSurfacePresentModeEXT mode{.sType = VK_STRUCTURE_TYPE_SURFACE_PRESENT_MODE_EXT,
            .presentMode = VK_PRESENT_MODE_FIFO_KHR};
        query.pNext = &mode;
        expect(!negotiateDmabufTiming(query, caps) && timing.presentTimingSupported &&
            timing.presentStageQueries, "explicit FIFO query lost its driver timing");
        query.pNext = nullptr;
#endif
        expect(negotiateDmabufTiming(query, caps) && !timing.presentTimingSupported &&
            !timing.presentAtAbsoluteTimeSupported && !timing.presentAtRelativeTimeSupported &&
            !timing.presentStageQueries, "optional DXVK timing survived DMA-BUF negotiation");
        expect(caps.surfaceCapabilities.minImageCount == 2 && caps.pNext == &waits &&
            waits.pNext == &timing && timing.pNext == &ids && ids.presentId2Supported &&
            waits.presentWait2Supported, "negotiating timing changed unrelated surface capabilities");
        waits.pNext = &ids;
        expect(!negotiateDmabufTiming(query, caps), "query without timing was changed");
#if defined(VK_EXT_surface_maintenance1)
        mode.presentMode = VK_PRESENT_MODE_IMMEDIATE_KHR;
        query.pNext = &mode;
        waits.pNext = &timing;
        timing.presentTimingSupported = VK_TRUE;
        expect(negotiateDmabufTiming(query, caps) && !timing.presentTimingSupported &&
            waits.pNext == &timing && timing.pNext == &ids && ids.presentId2Supported,
            "immediate query missed timing after relinking the capability chain");
#endif
        app.flags = VK_SWAPCHAIN_CREATE_MUTABLE_FORMAT_BIT_KHR | VK_SWAPCHAIN_CREATE_PRESENT_ID_2_BIT_KHR |
            VK_SWAPCHAIN_CREATE_PRESENT_WAIT_2_BIT_KHR;
        expect(dmabufEligible(app, app, true), "DXVK present IDs and waits blocked DMA-BUF");
        app.flags |= VK_SWAPCHAIN_CREATE_PRESENT_TIMING_BIT_EXT;
        expect(!dmabufEligible(app, app, true), "explicit timing must stay on driver presentation");
        app.flags = 0;
#endif
        lower = app;
        lower.imageExtent.width /= 2;
        expect(!dmabufEligible(app, lower, false), "scaled output bypassed WSI");
        lower = app;
        lower.presentMode = VK_PRESENT_MODE_FIFO_KHR;
        expect(!dmabufEligible(app, lower, false), "FIFO output bypassed WSI");
        lower = app;
        lower.imageUsage = VK_IMAGE_USAGE_COLOR_ATTACHMENT_BIT;
        expect(!dmabufEligible(app, lower, false), "missing transfer usage accepted");
        app.imageFormat = VK_FORMAT_B8G8R8A8_UNORM;
        expect(dmabufEligible(app, app, false), "BGRA output should be eligible");
        app.flags = VK_SWAPCHAIN_CREATE_MUTABLE_FORMAT_BIT_KHR;
        expect(!dmabufEligible(app, app, false) && dmabufEligible(app, app, true),
            "mutable output must include view formats");
        app.flags = 0;
        app.imageColorSpace = VK_COLOR_SPACE_HDR10_ST2084_EXT;
        expect(!dmabufEligible(app, app, false), "HDR output bypassed WSI");
        app.imageColorSpace = VK_COLOR_SPACE_SRGB_NONLINEAR_KHR;
        app.compositeAlpha = VK_COMPOSITE_ALPHA_PRE_MULTIPLIED_BIT_KHR;
        expect(!dmabufEligible(app, app, false), "alpha output bypassed WSI");
        app.compositeAlpha = VK_COMPOSITE_ALPHA_OPAQUE_BIT_KHR;
        app.imageSharingMode = VK_SHARING_MODE_CONCURRENT;
        expect(!dmabufEligible(app, app, false), "concurrent output bypassed WSI");
    }

    void testRingFifoOrder() {
        InternalImageRing ring(3);
        expect(ring.acquire() == 0u && ring.acquire() == 1u && ring.acquire() == 2u,
            "a fresh ring did not hand out indices in order 0, 1, 2");
        expect(ring.acquiredCount() == 3, "three acquisitions did not count as acquired");
        expect(!ring.acquire().has_value(), "acquire succeeded with every image held");

        // A presented image stays unavailable until its copy completes.
        expect(ring.present(1) && ring.present(0),
            "presenting acquired images failed");
        expect(!ring.acquire().has_value(), "a presented image was reused before its copy completed");
        expect(ring.pendingCount() == 2 && ring.acquiredCount() == 1,
            "presented images were not counted as pending");
        // Completion joins the tail in call order. Acquires return the oldest first.
        expect(ring.complete(1, 0, ReleaseTimeline::Private) && ring.complete(0, 0, ReleaseTimeline::Private),
            "completing presented images failed");
        expect(ring.acquire() == 1u && ring.acquire() == 0u,
            "the FIFO did not return completed images in completion order");
        expect(!ring.acquire().has_value(), "a completed image was acquired twice");

        expect(ring.present(2) && ring.complete(2, 0, ReleaseTimeline::Private),
            "presenting and completing the last held image failed");
        expect(ring.acquire() == 2u, "the last completed image was not reused");
        expect(ring.acquiredCount() == 3, "steady-state acquired count drifted");
    }

    void testReleaseJoinsTailWithComplete() {
        InternalImageRing ring(3);
        expect(ring.acquire() == 0u && ring.acquire() == 1u && ring.acquire() == 2u,
            "setup acquisitions failed");
        expect(ring.present(2) && ring.complete(2, 0, ReleaseTimeline::Private) &&
                ring.present(1) && ring.complete(1, 0, ReleaseTimeline::Private) &&
                ring.present(0) && ring.complete(0, 0, ReleaseTimeline::Private),
            "setup presents failed");
        // Release shares the tail with completion; it is never an unordered list.
        expect(ring.acquire() == 2u, "the first released index was not first");
        expect(ring.release(2), "releasing an acquired image without a copy failed");
        expect(ring.acquire() == 1u && ring.acquire() == 0u && ring.acquire() == 2u,
            "release did not join the FIFO tail behind the earlier releases");
    }

    void testInvalidOperationsChangeNothing() {
        InternalImageRing ring(3);
        expect(!ring.present(0), "presenting a free image succeeded");
        expect(!ring.release(0), "releasing a free image succeeded");
        expect(!ring.complete(0, 1, ReleaseTimeline::Private), "completing a free image succeeded");
        expect(!ring.present(3) && !ring.release(3) && !ring.present(UINT32_MAX) &&
                !ring.complete(3, 1, ReleaseTimeline::Private),
            "an out-of-range index was accepted");
        expect(ring.acquiredCount() == 0 && ring.pendingCount() == 0,
            "invalid operations changed the counts");
        expect(ring.acquire() == 0u, "invalid operations changed the free order");

        expect(ring.present(0), "presenting the acquired image failed");
        expect(!ring.present(0) && !ring.release(0),
            "a second present or release of the same image succeeded");
        expect(ring.acquiredCount() == 0 && ring.pendingCount() == 1,
            "a rejected second present changed the count");
        // A pending image is neither free nor acquired: the others are handed out first.
        expect(ring.acquire() == 1u && ring.acquire() == 2u,
            "a pending image was handed out before its copy completed");
        expect(!ring.acquire().has_value(), "a pending image was acquired");

        // releaseAll is atomic: one bad index means no image is released.
        const std::vector<uint32_t> withPending{1, 0};
        expect(!ring.releaseAll(withPending), "releaseAll accepted a pending image");
        expect(ring.acquiredCount() == 2 && ring.isAcquired(1) && ring.isAcquired(2),
            "a rejected releaseAll changed an image");
        const std::vector<uint32_t> duplicate{1, 1};
        expect(!ring.releaseAll(duplicate), "releaseAll accepted a duplicate index");
        expect(ring.acquiredCount() == 2, "a duplicate releaseAll changed the count");
        const std::vector<uint32_t> valid{2, 1};
        expect(ring.releaseAll(valid) && ring.acquiredCount() == 0,
            "a valid releaseAll did not release every listed image");
        expect(ring.complete(0, 0, ReleaseTimeline::Private), "completing the pending image failed");
        expect(ring.acquire() == 2u && ring.acquire() == 1u && ring.acquire() == 0u,
            "releaseAll and complete did not append in order");
    }

    void testAcquiredCountAndAcquiredState() {
        InternalImageRing ring(2);
        expect(ring.acquiredCount() == 0 && !ring.isAcquired(0), "a fresh ring reported images held");
        expect(ring.acquire().has_value() && ring.acquiredCount() == 1 && ring.isAcquired(0),
            "one acquire did not count as one held image");
        expect(ring.acquire().has_value() && ring.acquiredCount() == 2,
            "two acquires did not count as two held images");
        expect(ring.present(0) && ring.acquiredCount() == 1 && !ring.isAcquired(0) &&
                ring.pendingCount() == 1,
            "presenting did not move the image from held to pending");
    }

    void testReleaseValuesPerIndex() {
        InternalImageRing ring(4);
        for (uint32_t index = 0; index < 4; ++index)
            expect(ring.releaseValue(index).value == 0, "a fresh index was already used");
        ring.releaseValue(2).value = 7;
        expect(ring.releaseValue(2).value == 7, "a stored release value was not kept");
        expect(ring.releaseValue(1).value == 0 && ring.releaseValue(3).value == 0,
            "a release value leaked into another index");
        bool outOfRange = false;
        try {
            static_cast<void>(ring.releaseValue(4).value);
        } catch (const std::out_of_range&) {
            outOfRange = true;
        }
        expect(outOfRange, "an out-of-range release value was not rejected");
    }

    void testCompleteStoresReleaseValue() {
        InternalImageRing ring(2);
        expect(ring.acquire() == 0u && ring.present(0), "setup failed");
        expect(ring.releaseValue(0).value == 0, "a pending image already had a release value");
        expect(ring.complete(0, 42, ReleaseTimeline::Private) && ring.releaseValue(0).value == 42,
            "complete did not record the release value");
    }

    void testReleaseValueOfReadsCompletedValue() {
        InternalImageRing ring(2);
        expect(ring.acquire() == 0u && ring.present(0), "setup failed");
        expect(ring.releaseValueOf(0).value == 0, "a pending image already had a release value");
        expect(ring.complete(0, 42, ReleaseTimeline::Private) && ring.releaseValueOf(0).value == 42,
            "releaseValueOf did not return the value stored by complete");
        bool outOfRange = false;
        try {
            static_cast<void>(ring.releaseValueOf(2).value);
        } catch (const std::out_of_range&) {
            outOfRange = true;
        }
        expect(outOfRange, "releaseValueOf accepted an index outside the ring");
    }

    // FI2b: complete stores the timeline with the value, and the stamp is what the next reuse waits on.
    void testCompleteStoresTimeline() {
        InternalImageRing ring(3);
        expect(ring.acquire() == 0u && ring.acquire() == 1u && ring.acquire() == 2u, "setup acquisitions failed");
        expect(ring.present(0) && ring.complete(0, 42, ReleaseTimeline::Call),
            "completing on the call timeline failed");
        const ReleaseStamp onCall = ring.releaseValueOf(0);
        expect(onCall.value == 42 && onCall.timeline == ReleaseTimeline::Call,
            "a call-timeline completion did not store its value and timeline");
        expect(ring.present(1) && ring.complete(1, 7, ReleaseTimeline::Private),
            "completing on the private timeline failed");
        const ReleaseStamp onPrivate = ring.releaseValueOf(1);
        expect(onPrivate.value == 7 && onPrivate.timeline == ReleaseTimeline::Private,
            "a private-timeline completion did not store its value and timeline");
        expect(ring.releaseValue(0).timeline == ReleaseTimeline::Call && ring.releaseValue(1).value == 7,
            "the releaseValue accessor did not return the stamp");
        // A later completion on the other timeline replaces the stamp, and a never-used index stays Private with zero.
        expect(ring.acquire() == 0u && ring.present(0) && ring.complete(0, 3, ReleaseTimeline::Private) &&
                ring.releaseValueOf(0).timeline == ReleaseTimeline::Private,
            "a reused index kept its old timeline");
        expect(ring.releaseValueOf(2) == ReleaseStamp{}, "a never-used index did not read as the zero stamp");
    }

    void testRingDescribeReportsStatesAndValues() {
        InternalImageRing ring(3);
        expect(ring.acquire() == 0u && ring.present(0) && ring.complete(0, 7, ReleaseTimeline::Private) &&
                ring.acquire() == 1u,
            "setup acquisitions and completion failed");
        const auto described = ring.tryDescribe();
        expect(described && described->size() == 3 &&
                (*described)[0] == std::pair{'F', uint64_t{7}} &&
                (*described)[1] == std::pair{'A', uint64_t{0}} &&
                (*described)[2] == std::pair{'F', uint64_t{0}},
            "the ring description did not report each index's state and release value");
        expect(ring.present(1), "presenting the acquired image failed");
        const auto pending = ring.tryDescribe();
        expect(pending && (*pending)[1] == std::pair{'P', uint64_t{0}},
            "a presented index was not described as pending");
    }

    void testRingSizeBounds() {
        for (const uint32_t count : {2u, 8u}) {
            InternalImageRing ring(count);
            expect(ring.acquiredCount() == 0, "a valid ring started with held images");
        }
        for (const uint32_t count : {0u, 1u, 9u}) {
            bool rejected = false;
            try {
                InternalImageRing ring(count);
            } catch (const std::invalid_argument&) {
                rejected = true;
            }
            expect(rejected, "a ring size outside [2, 8] was accepted");
        }
    }

    void testAcquireWaitsForComplete() {
        // The acquire blocks until a presented image completes on another thread.
        InternalImageRing ring(2);
        expect(ring.acquire() == 0u && ring.acquire() == 1u, "setup acquisitions failed");
        expect(ring.present(0), "presenting the held image failed");
        std::atomic<bool> returned{false};
        std::optional<uint32_t> got;
        std::thread waiter([&] {
            got = ring.acquireWait(UINT64_MAX);
            returned = true;
        });
        std::this_thread::sleep_for(std::chrono::milliseconds(20));
        expect(!returned.load(), "an unlimited acquire returned before any image was completed");
        expect(ring.complete(0, 5, ReleaseTimeline::Private), "completing the pending image failed");
        waiter.join();
        expect(got && *got == 0u && ring.releaseValue(0).value == 5,
            "the blocked acquire did not receive the completed image");
    }

    void testAbortWakesBlockedAcquire() {
        // Every index is Pending, so no image can be freed: only abort() can end the wait.
        InternalImageRing ring(2);
        expect(ring.acquire() == 0u && ring.acquire() == 1u && ring.present(0) && ring.present(1),
            "setup of an all-pending ring failed");
        std::atomic<bool> returned{false};
        std::optional<uint32_t> got{99};
        std::thread waiter([&] {
            got = ring.acquireWait(UINT64_MAX);
            returned = true;
        });
        std::this_thread::sleep_for(std::chrono::milliseconds(20));
        expect(!returned.load(), "an unlimited acquire returned before abort on a ring with no free image");
        const auto abortedAt = std::chrono::steady_clock::now();
        ring.abort();
        while (!returned.load() && std::chrono::steady_clock::now() - abortedAt < std::chrono::seconds(1))
            std::this_thread::sleep_for(std::chrono::milliseconds(1));
        expect(returned.load(), "abort did not wake a blocked unlimited acquire within 1 s");
        waiter.join();
        expect(!got.has_value(), "a blocked acquire woken by abort returned an index with none free");

        // A ring that was never aborted keeps the finite wait: it times out.
        InternalImageRing steady(2);
        expect(steady.acquire().has_value() && steady.acquire().has_value() && steady.present(0),
            "setup of the never-aborted ring failed");
        expect(!steady.acquireWait(20'000'000).has_value(),
            "a never-aborted ring returned an image while none was free");
    }

    void testAbortKeepsFreeImages() {
        InternalImageRing ring(2);
        expect(ring.acquire() == 0u && ring.acquire() == 1u && ring.present(0),
            "setup of the aborted ring failed");
        ring.abort();
        // Nothing is free after abort, so a finite wait returns at once with no index.
        const auto started = std::chrono::steady_clock::now();
        expect(!ring.acquireWait(1'000'000'000).has_value(),
            "an aborted ring with no free image returned an index");
        expect(std::chrono::steady_clock::now() - started < std::chrono::seconds(1),
            "an aborted ring with no free image waited");
        // A completed image is still handed out after abort.
        expect(ring.complete(0, 9, ReleaseTimeline::Private), "completing the pending image failed");
        const auto got = ring.acquireWait(1'000'000'000);
        expect(got && *got == 0u && ring.releaseValue(0).value == 9,
            "a free image was not handed out after abort");
    }

    void testAcquireWaitZeroNeverWaits() {
        InternalImageRing ring(2);
        expect(ring.acquire().has_value() && ring.acquire().has_value(), "setup acquisitions failed");
        const auto started = std::chrono::steady_clock::now();
        expect(!ring.acquireWait(0).has_value(), "a zero-timeout acquire returned an image");
        expect(std::chrono::steady_clock::now() - started < std::chrono::seconds(1),
            "a zero-timeout acquire waited");
        expect(ring.acquiredCount() == 2, "a rejected zero-timeout acquire changed the ring");
    }

    void testAcquireWaitTimesOut() {
        InternalImageRing ring(2);
        expect(ring.acquire().has_value() && ring.acquire().has_value(), "setup acquisitions failed");
        const auto started = std::chrono::steady_clock::now();
        expect(!ring.acquireWait(20'000'000).has_value(),
            "a finite acquire returned an image while none was free");
        const auto waited = std::chrono::steady_clock::now() - started;
        expect(waited >= std::chrono::milliseconds(10) && waited < std::chrono::seconds(5),
            "a finite acquire did not wait for its timeout");
        expect(ring.acquiredCount() == 2, "a timed-out acquire changed the ring");
    }

    void testCrossThreadExchange() {
        // The application can acquire on one thread and present on another.
        // Only index hand-off is shared here; the ring itself owns the counts.
        constexpr int rounds = 5000;
        InternalImageRing ring(3);
        std::mutex handoffMutex;
        std::deque<uint32_t> handoff;
        int presented = 0;
        std::thread presenter([&] {
            while (presented < rounds) {
                std::optional<uint32_t> index;
                {
                    const std::lock_guard lock(handoffMutex);
                    if (!handoff.empty()) {
                        index = handoff.front();
                        handoff.pop_front();
                    }
                }
                if (!index) {
                    std::this_thread::yield();
                    continue;
                }
                expect(ring.present(*index) && ring.complete(*index, 0, ReleaseTimeline::Private),
                    "a handed-off image was not held");
                ++presented;
            }
        });
        int acquired = 0;
        while (acquired < rounds) {
            const auto index = ring.acquire();
            if (!index) {
                std::this_thread::yield();
                continue;
            }
            ++acquired;
            const std::lock_guard lock(handoffMutex);
            handoff.push_back(*index);
        }
        presenter.join();
        expect(ring.acquiredCount() == 0 && ring.pendingCount() == 0,
            "the cross-thread exchange left images held");
    }

    InternalImageGateInput eligibleInput() {
        return InternalImageGateInput{
            .frameGenerationEnabled = true,
            .deferredPresentQueue = true,
            .applicationExtent = {.width = 1920, .height = 1080},
            .lowerExtent = {.width = 1920, .height = 1080},
            .applicationFormat = VK_FORMAT_B8G8R8A8_UNORM,
            .lowerFormat = VK_FORMAT_B8G8R8A8_UNORM,
            .imageArrayLayers = 1,
            .applicationFlags = 0,
            .lowerImageCount = 3,
            .formatBlitCapable = true,
            .imageFormatSupported = true,
        };
    }

    void testEligibleBaseline() {
        const auto input = eligibleInput();
        expect(internalImagesIneligibleReason(input) == nullptr,
            "a fully eligible swapchain reported a reason");
        expect(internalImagesEligible(input), "a fully eligible swapchain was refused");
    }

    void testEachFailingConditionAlone() {
        struct Case {
            const char* reason;
            std::function<void(InternalImageGateInput&)> mutate;
        };
        const std::vector<Case> cases{
            {"frame-generation-disabled", [](auto& in) { in.frameGenerationEnabled = false; }},
            {"no-deferred-present-queue", [](auto& in) { in.deferredPresentQueue = false; }},
            {"extent-mismatch", [](auto& in) { in.applicationExtent.width = 1280; }},
            {"extent-mismatch", [](auto& in) { in.applicationExtent.height = 720; }},
            {"format-mismatch", [](auto& in) { in.applicationFormat = VK_FORMAT_R8G8B8A8_UNORM; }},
            {"array-layers", [](auto& in) { in.imageArrayLayers = 2; }},
            {"application-min-image-count", [](auto& in) { in.applicationMinImageCount = 9; }},
            {"lower-image-count", [](auto& in) { in.lowerImageCount = 1; }},
            {"create-flags", [](auto& in) { in.applicationFlags = VK_SWAPCHAIN_CREATE_PROTECTED_BIT_KHR; }},
            {"create-flags", [](auto& in) { in.applicationFlags = VK_SWAPCHAIN_CREATE_MUTABLE_FORMAT_BIT_KHR; }},
            {"format-blit", [](auto& in) { in.formatBlitCapable = false; }},
            {"image-format", [](auto& in) { in.imageFormatSupported = false; }},
        };
        for (const auto& testCase : cases) {
            auto input = eligibleInput();
            testCase.mutate(input);
            const char* reason = internalImagesIneligibleReason(input);
            expect(reason != nullptr && std::string_view(reason) == testCase.reason,
                "a single failing condition reported the wrong reason");
            expect(!internalImagesEligible(input),
                "a single failing condition still reported eligible");
        }
    }

    void testFirstFailingReasonWins() {
        auto input = eligibleInput();
        input.frameGenerationEnabled = false;
        input.deferredPresentQueue = false;
        input.imageFormatSupported = false;
        expect(std::string_view(internalImagesIneligibleReason(input)) == "frame-generation-disabled",
            "the gate did not report the first failing condition");
    }

    void testAllowedCreateFlags() {
        auto input = eligibleInput();
#if defined(VK_KHR_present_id2)
        input.applicationFlags |= VK_SWAPCHAIN_CREATE_PRESENT_ID_2_BIT_KHR;
#endif
#if defined(VK_KHR_present_wait2)
        input.applicationFlags |= VK_SWAPCHAIN_CREATE_PRESENT_WAIT_2_BIT_KHR;
#endif
#if defined(VK_EXT_present_timing)
        input.applicationFlags |= VK_SWAPCHAIN_CREATE_PRESENT_TIMING_BIT_EXT;
#endif
        expect(internalImagesEligible(input),
            "the supported present-timing and present-ID create flags refused eligibility");
    }

    // Zink's mutable swapchain: allowed only with the application's view format list, and an
    // unknown flag next to it is still refused. Private images take both WSI image flags.
    void testMutableFormatNeedsFormatList() {
        auto withList = eligibleInput();
        withList.applicationFlags = VK_SWAPCHAIN_CREATE_MUTABLE_FORMAT_BIT_KHR;
        withList.applicationViewFormatCount = 2;
        expect(internalImagesEligible(withList),
            "a mutable swapchain with its view format list was refused");

        auto withoutList = withList;
        withoutList.applicationViewFormatCount = 0;
        expect(std::string_view(internalImagesIneligibleReason(withoutList)) == "create-flags",
            "a mutable swapchain without a view format list was not refused as create-flags");

        auto withUnknown = withList;
        withUnknown.applicationFlags |= VK_SWAPCHAIN_CREATE_PROTECTED_BIT_KHR;
        expect(std::string_view(internalImagesIneligibleReason(withUnknown)) == "create-flags",
            "an unknown flag next to the mutable bit was not refused as create-flags");

        expect(internalImageCreateFlags(VK_SWAPCHAIN_CREATE_MUTABLE_FORMAT_BIT_KHR) ==
                (VK_IMAGE_CREATE_MUTABLE_FORMAT_BIT | VK_IMAGE_CREATE_EXTENDED_USAGE_BIT),
            "a mutable swapchain requires mutable-format and extended-usage image flags");
        expect(internalImageCreateFlags(VK_SWAPCHAIN_CREATE_PROTECTED_BIT_KHR) == 0 &&
                internalImageCreateFlags(0) == 0,
            "a swapchain flag without an image counterpart leaked into the image flags");
    }

    // F10: the host acquire decision. Every condition is checked alone, and counters only refuse
    // when a nonzero value has not been reached.
    void testHostAcquireEligibility() {
        const auto semaphore = handleOf<VkSemaphore>(0x10);
        const auto fence = handleOf<VkFence>(0x20);
        const VkFence none = VK_NULL_HANDLE;
        const VkSemaphore noSemaphore = VK_NULL_HANDLE;

        // Baseline: the release value is reached and the tail counter has passed its value.
        expect(hostAcquireEligible(none, semaphore, false, true, true, 5, 5, 7, 9),
            "a host acquire with both values reached was refused");
        // A counter equal to its value is reached.
        expect(hostAcquireEligible(none, semaphore, false, true, true, 5, 5, 7, 7),
            "a counter equal to its waited value was refused");

        // Each condition alone refuses the host path.
        expect(!hostAcquireEligible(fence, semaphore, false, true, true, 5, 5, 7, 9),
            "a fence did not refuse the host path");
        expect(!hostAcquireEligible(none, noSemaphore, false, true, true, 5, 5, 7, 9),
            "a missing semaphore did not refuse the host path");
        expect(!hostAcquireEligible(none, semaphore, true, true, true, 5, 5, 7, 9),
            "a disabled host path was still used");
        expect(!hostAcquireEligible(none, semaphore, false, false, true, 5, 5, 7, 9),
            "a missing tail timeline did not refuse the host path");
        expect(!hostAcquireEligible(none, semaphore, false, true, false, 5, 5, 7, 9),
            "missing counter functions did not refuse the host path");

        // A zero value needs no counter, so a zero counter is accepted.
        expect(hostAcquireEligible(none, semaphore, false, true, true, 0, 0, 7, 9),
            "a zero release value was refused for lack of a release counter");
        expect(hostAcquireEligible(none, semaphore, false, true, true, 5, 5, 0, 0),
            "a zero tail value was refused for lack of a tail counter");
        expect(hostAcquireEligible(none, semaphore, false, true, true, 0, 0, 0, 0),
            "an acquire with no outstanding work was refused");
        expect(hostAcquireEligible(none, semaphore, false, true, true, 0, 3, 0, 4),
            "nonzero counters with zero values refused the host path");

        // A counter below its nonzero value refuses, whichever wait it belongs to.
        expect(!hostAcquireEligible(none, semaphore, false, true, true, 5, 4, 7, 9),
            "a release counter below its value did not refuse the host path");
        expect(!hostAcquireEligible(none, semaphore, false, true, true, 5, 5, 7, 6),
            "a tail counter below its value did not refuse the host path");
        // A failed counter read is passed as zero, which refuses a nonzero value.
        expect(!hostAcquireEligible(none, semaphore, false, true, true, 5, 0, 0, 0),
            "a failed release read was treated as reached");
        expect(!hostAcquireEligible(none, semaphore, false, true, true, 0, 0, 7, 0),
            "a failed tail read was treated as reached");
    }

    // FI2b: each queue signals its own timeline and counts only that timeline's values. A pending
    // value on the other timeline neither moves the value nor adds a wait (the plan has no wait field).
    void testReleaseSignalPlan() {
        const ReleaseSignal firstPrivate = planReleaseSignal(true, 0, 0);
        expect(firstPrivate.timeline == ReleaseTimeline::Private && firstPrivate.value == 1,
            "the first private release did not plan value 1 on the private timeline");
        // A private release is pending at 5 and the game queue has signalled nothing yet.
        const ReleaseSignal call = planReleaseSignal(false, 5, 0);
        expect(call.timeline == ReleaseTimeline::Call && call.value == 1,
            "a call release after a pending private release was not planned on its own timeline at 1");
        const ReleaseSignal secondCall = planReleaseSignal(false, 5, 3);
        expect(secondCall.timeline == ReleaseTimeline::Call && secondCall.value == 4,
            "the call value did not count only the call timeline");
        const ReleaseSignal secondPrivate = planReleaseSignal(true, 5, 3);
        expect(secondPrivate.timeline == ReleaseTimeline::Private && secondPrivate.value == 6,
            "the private value did not count only the private timeline");
    }

    // FI2b: the acquire waits and the release signals use the semaphore of the timeline a stamp names.
    // Mutation check: returning the private semaphore for every stamp must fail this test.
    void testTimelineHandleSelection() {
        const auto privateHandle = handleOf<VkSemaphore>(0x30);
        const auto callHandle = handleOf<VkSemaphore>(0x40);
        const auto computeHandle = handleOf<VkSemaphore>(0x50);
        const std::array timelines{privateHandle, callHandle, computeHandle};
        expect(timelineHandleOf(timelines, ReleaseTimeline::Private) == privateHandle,
            "a private-timeline value was not waited or signalled on the private semaphore");
        expect(timelineHandleOf(timelines, ReleaseTimeline::Call) == callHandle,
            "a call-timeline value was waited on the private semaphore");
        expect(timelineHandleOf(timelines, ReleaseTimeline::Compute) == computeHandle,
            "a compute-timeline value was waited on another semaphore");
    }

    void testReplacementBoundary() {
        struct Context {
            bool pending{true};
            bool stopped{};
            uint32_t joins{};
            VkResult completeDeferredPresent(uint64_t timeout) {
                expect(timeout == surfaceRetirementTimeoutNs, "unbounded replacement join");
                ++joins;
                return pending ? VK_TIMEOUT : VK_SUCCESS;
            }
            bool deferredPresentPending() const { return pending; }
            void stopOnScreenProfile() { stopped = true; }
        };
        struct Images {
            VkResult sticky{VK_SUCCESS};
            void noteLowerError(VkResult error) { sticky = error; }
        };
        auto context = std::make_unique<Context>();
        auto images = std::make_unique<Images>();
        bool retired = false;
        expect(!prepareLowerRetirement(context, images, retired) && !retired &&
            !context->stopped && images->sticky == VK_SUCCESS, "retired under an active worker");
        context->pending = false;
        expect(prepareLowerRetirement(context, images, retired) && retired && context->stopped &&
            context->joins == 2 && images->sticky == VK_ERROR_OUT_OF_DATE_KHR,
            "an acquired private image could still request a lower image after replacement");
        expect(!prepareLowerRetirement(context, images, retired), "reused a retired predecessor");
        context.reset();
        images.reset();
        retired = false;
        expect(prepareLowerRetirement(context, images, retired), "native swapchain required a worker");
    }

    void testRecoveryWaitOwnership() {
        const std::array waits{handleOf<VkSemaphore>(11), handleOf<VkSemaphore>(12)};
        InternalPresentImage image{};
        const auto pending = image.outstandingWaits(waits);
        expect(pending.data() == waits.data() && pending.size() == waits.size(),
            "a rejected direct present dropped application waits");
        image.applicationWaitsSubmitted = true;
        expect(image.outstandingWaits(waits).empty(), "a failed lower acquire repeated source copy waits");
    }

    void testLiveRegistry() {
        LiveSwapchains<int> registry;
        const auto key = handleOf<VkSwapchainKHR>(21);
        const auto other = handleOf<VkSwapchainKHR>(22);
        registry.publish(key, std::make_shared<int>(17));
        registry.visit([&](int& pinned) {
            // A visitor must neither exclude removal nor see a recycled handle.
            std::thread replace([&] {
                expect(*registry.remove(key) == 17, "removal missed the live record");
                registry.publish(key, std::make_shared<int>(31));
                registry.publish(other, std::make_shared<int>(42));
            });
            replace.join();
            expect(pinned == 17 && *registry.find(key) == 31, "handle reuse changed a pinned snapshot");
        });
        int total = 0;
        registry.visit([&](int& value) {
            total += value;
            static_cast<void>(registry.remove(other));
        });
        expect(total == 73 && !registry.find(other), "removal invalidated multi-swapchain iteration");
    }

    void testImageCountRule() {
        for (uint32_t requested = 2; requested <= 8; ++requested) {
            for (uint32_t lower = 2; lower <= 8; ++lower) {
                const auto count = internalImageCount(requested, lower);
                expect(count == requested && internalImageCount(requested, lower, requested) == requested,
                    "lower allocation changed the game-visible count");
                InternalImageRing ring(count);
                for (uint32_t frame = 0; frame < 3 * requested; ++frame) {
                    const auto index = ring.acquire();
                    expect(index == frame % requested, "acquire escaped the enumerated images");
                    expect(ring.present(*index) && ring.complete(*index, frame + 1, ReleaseTimeline::Private),
                        "private image failed to recycle");
                }
            }
        }
        expect(internalImageCount(1, 3) == InternalImageRing::minCount &&
                internalImageCount(1, 2, 1) == 0 && internalImageCount(4, 4, 3) == 0,
            "private ring violated its minimum or the surface maximum");
        expect(internalImageCount(3, 1) == 0 && internalImageCount(9, 12) == 0 &&
                internalImageCount(UINT32_MAX, 12) == 0,
            "an unsupported count did not fall back to native images");
    }
}

int main() {
    testGeneratedTransfer();
    testOutputRoutes();
    testLowerCreateRetries();
    testDmabufEligibility();
    testRingFifoOrder();
    testReleaseJoinsTailWithComplete();
    testInvalidOperationsChangeNothing();
    testAcquiredCountAndAcquiredState();
    testReleaseValuesPerIndex();
    testCompleteStoresReleaseValue();
    testReleaseValueOfReadsCompletedValue();
    testCompleteStoresTimeline();
    testRingDescribeReportsStatesAndValues();
    testRingSizeBounds();
    testAcquireWaitsForComplete();
    testAbortWakesBlockedAcquire();
    testAbortKeepsFreeImages();
    testAcquireWaitZeroNeverWaits();
    testAcquireWaitTimesOut();
    testCrossThreadExchange();
    testEligibleBaseline();
    testEachFailingConditionAlone();
    testFirstFailingReasonWins();
    testAllowedCreateFlags();
    testMutableFormatNeedsFormatList();
    testImageCountRule();
    testReplacementBoundary();
    testRecoveryWaitOwnership();
    testLiveRegistry();
    testHostAcquireEligibility();
    testReleaseSignalPlan();
    testTimelineHandleSelection();
    std::cout << "internal images tests passed\n";
    return 0;
}
