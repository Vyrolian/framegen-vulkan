/* SPDX-License-Identifier: GPL-3.0-or-later */
#include "entry/state.hpp"
#include "color_pipeline.hpp"
#include "dma_output.hpp"
#include "fgvk-common/helpers/errors.hpp"
#include "layer_role.hpp"
#include "pnext_chain.hpp"
#include "present_diagnostics.hpp"
#include "swapchain/create_policy.hpp"
#include "swapchain/low_latency.hpp"
#include "swapchain/present_layout.hpp"
#include "swapchain/present_marker.hpp"
#include "swapchain/release_gate.hpp"
#include "swapchain/retirement.hpp"

#include <algorithm>
#include <array>
#include <iostream>
#include <span>
#include <sstream>

namespace fgvk::layer::entry {
    // Image eligibility and creation for one context-backed swapchain. A swapchain
    // without internal images presents real frames only. The decision is
    // logged once for each swapchain created with a Frame Generation context.
    void installInternalSwapchainImages(LiveSwapchain& live, uint32_t maximum,
            const VkSwapchainCreateInfoKHR& application,
            const VkSwapchainKHR swapchain, const SwapchainInfo& swapchainInfo) {
        auto& vk = live.vk;
        const char* reason = nullptr;
        uint32_t imageCount = 0;
        std::shared_ptr<InternalSwapchainImages> images;
        try {
            auto& context = *live.context;
            const auto& profile = context.appliedProfile();
            const auto viewFormats = imageFormatListOf(application.pNext);
            const auto support = queryInternalImageSupport(
                vk, application.imageFormat, application.imageUsage,
                internalImageCreateFlags(application.flags), viewFormats);
            const InternalImageGateInput gate{
                .frameGenerationEnabled = profile.frame_generation_enabled,
                .deferredPresentQueue = static_cast<bool>(swapchainInfo.deferredPresentQueue),
                .applicationExtent = swapchainInfo.applicationExtent,
                .lowerExtent = swapchainInfo.extent,
                .applicationFormat = application.imageFormat,
                .lowerFormat = swapchainInfo.format,
                .imageArrayLayers = application.imageArrayLayers,
                .applicationFlags = application.flags,
                .applicationViewFormatCount = static_cast<uint32_t>(viewFormats.size()),
                .applicationMinImageCount = application.minImageCount,
                .lowerImageCount = static_cast<uint32_t>(swapchainInfo.images.size()),
                .formatBlitCapable = support.formatBlitCapable,
                .imageFormatSupported = support.imageFormatSupported,
            };
            reason = internalImagesIneligibleReason(gate);
            if (!reason) {
                imageCount = internalImageCount(gate.applicationMinImageCount,
                    gate.lowerImageCount, maximum);
                if (!imageCount) reason = "surface-image-limit";
            }
            if (!reason) {
                images = InternalSwapchainImages::create(vk, swapchain, application,
                    swapchainInfo.applicationExtent, swapchainInfo.images,
                    imageCount, swapchainInfo.deferredPresentQueue, usesComputeCopies(swapchainInfo.outputRoute));
                if (!images) {
                    reason = "allocation-failed";
                }
            }
            if (!images)
                context.setFrameGenerationUnavailable(reason);
        } catch (const std::exception&) {
            images.reset();
            reason = "context-not-created";
        }
        if (images) {
            if (present_layout::registerImages(vk.dev(), images->images())) {
                live.images = images;
            } else {
                images.reset();
                reason = "layout-registration-failed";
                live.context->setFrameGenerationUnavailable(reason);
            }
        }
        std::cerr << "framegen-vulkan: internal swapchain images: active="
                  << (images ? 1 : 0)
                  << " reason=" << (reason ? reason : "eligible")
                  << " images=" << (images ? imageCount : 0)
                  << " lower_images=" << swapchainInfo.images.size()
                  << '\n';
    }

    std::optional<bool> surfaceSupportsPresent(const vk::Vulkan& vk, VkSurfaceKHR surface, uint32_t family) {
        VkBool32 supported = VK_FALSE;
        const auto query = vk.fi().GetPhysicalDeviceSurfaceSupportKHR;
        if (!query || query(vk.physdev(), family, surface, &supported) != VK_SUCCESS)
            return std::nullopt;
        return supported != VK_FALSE;
    }

    struct OutputCapabilities {
        SurfaceOrigin origin;
        bool gamescope;
        bool winePassThroughHdr;
        bool requested;
        std::optional<bool> computeSupport;
        dma::Binding binding;
        bool nvOverride;
        bool computeAllowed;
    };

    OutputCapabilities queryOutputCapabilities(const vk::Vulkan& vk, VkSurfaceKHR surface,
            const DeferredPresentQueue* worker, bool allowNvCompute) {
        const auto origin = surfaceOrigin(surface);
        const bool gamescope = layer_info->root.gamescopeSession();
        const bool wayland = origin == SurfaceOrigin::Wayland;
        const bool requested = worker && layer_info->root.workerOutputRequested() &&
            (!gamescope || computePresentEnabled()) &&
            (wayland || origin == SurfaceOrigin::Xcb || origin == SurfaceOrigin::Xlib);
        const auto support = requested && worker->realCopyQueue
            ? surfaceSupportsPresent(vk, surface, worker->realCopyFamily) : std::nullopt;
        const bool supported = support.value_or(false) && computePresentEnabled();
        const auto binding = !gamescope && wayland && requested ? dma::binding(surface) : dma::Binding::Native;

        // Only an explicit negative answer permits the override. A failed query must stay unknown.
        const bool nvOverride = allowNvCompute && support == false && binding != dma::Binding::Dmabuf &&
            (gamescope ? gamescopeNvComputeEnabled() : wayland) &&
            nvidiaWaylandCompute(vk.physdev(), vk.queueFamilyIndex(), worker->realCopyFamily);

        return {
            .origin = origin,
            .gamescope = gamescope,
            // Wine maps HDR10/PQ and scRGB to PASS_THROUGH on native Wayland.
            .winePassThroughHdr = layer_info->root.wineProcess() && wayland,
            .requested = requested,
            .computeSupport = support,
            .binding = binding,
            .nvOverride = nvOverride,
            .computeAllowed = binding != dma::Binding::Dmabuf && (supported || nvOverride),
        };
    }

    PresentFamilyRoute choosePresentFamily(const vk::Vulkan& vk, const VkSwapchainCreateInfoKHR& app,
            const OutputCapabilities& caps, const DeferredPresentQueue* worker, OutputSharing& sharing) {
        const auto workFamily = vk.queueFamilyIndex();
        const auto queues = instance_info->incompatiblePresentQueues.find(vk.dev());
        const auto appFamilies = app.imageSharingMode == VK_SHARING_MODE_CONCURRENT
            ? std::span{app.pQueueFamilyIndices, app.queueFamilyIndexCount}
            : std::span<const uint32_t>{};

        // A private worker can present for another family if both share the lower and internal images.
        if (caps.requested && appFamilies.empty() && !(app.flags & ~internalImageAllowedCreateFlags())) {
            sharing.add(workFamily);
            if (queues != instance_info->incompatiblePresentQueues.end())
                for (const auto& queue : queues->second)
                    sharing.add(queue.family);
        }
        if (queues == instance_info->incompatiblePresentQueues.end())
            return PresentFamilyRoute::Caller;

        const auto families = sharing.families.size() > 1
            ? std::span<const uint32_t>{sharing.families} : appFamilies;
        return selectPresentFamilyRoute(queues->second, families, workFamily, worker != nullptr,
            [&](uint32_t family) { return surfaceSupportsPresent(vk, app.surface, family); });
    }

    enum class OutputFallback { None, TryDmabuf, TryNative };

    struct SwapchainOutput {
        OutputFallback& fallback;
        OutputSharing sharing;
        PresentFamilyRoute family{PresentFamilyRoute::Caller};
        OutputRoute route{OutputRoute::Graphics};
        dma::Surface transport;
        bool canFallback{};

        // Run after format negotiation. The sharing indices must outlive the lower create attempts.
        void configure(const vk::Vulkan& vk, const VkSwapchainCreateInfoKHR& app,
                VkSwapchainCreateInfoKHR& driver, const OutputCapabilities& caps,
                const DeferredPresentQueue* worker, bool deferPredecessor) {
            const bool wayland = !caps.gamescope && dma::enabled() && caps.origin == SurfaceOrigin::Wayland;
            const bool dmaCompatible = wayland && caps.requested && worker->dmaCapable &&
                family == PresentFamilyRoute::Caller &&
                dmabufEligible(app, driver, !imageFormatListOf(app.pNext).empty());
            const bool compatible = computeEligible(app, driver, caps.winePassThroughHdr);
            const auto workFamily = vk.queueFamilyIndex();
            if (caps.gamescope) {
                const bool graphicsPresent = caps.computeSupport == false && !caps.nvOverride &&
                    !worker->computeOnly() && surfaceSupportsPresent(vk, app.surface, workFamily) == true;
                route = gamescopeOutputRoute(caps.computeSupport, compatible, graphicsPresent, caps.nvOverride);
            } else {
                route = chooseOutputRoute(caps.computeAllowed, compatible, dmaCompatible);
            }

            // Leave an unused surface unclaimed until the driver accepts the concurrent swapchain.
            canFallback = route == OutputRoute::Compute && caps.nvOverride && dmaCompatible &&
                caps.binding == dma::Binding::Unbound && !app.oldSwapchain && !deferPredecessor;
            if (wayland && !canFallback) {
                const bool triedDma = route == OutputRoute::Dmabuf;
                if (triedDma) fallback = OutputFallback::TryNative;
                transport = dma::select(app.surface, triedDma, vk, driver);
                if (transport) driver.surface = dma::shadow(transport);
                else fallback = OutputFallback::None;
            }
            route = resolveOutputRoute(route, bool(transport));
            if (usesComputeCopies(route)) {
                sharing.add(workFamily);
                sharing.add(worker->realCopyFamily);
            }
            if (!transport && (usesComputeCopies(route) || family == PresentFamilyRoute::Private))
                sharing.apply(driver);
        }
    };

    struct SwapchainTiming {
        bool enabled{};
        uint32_t targetStage{};
        VkSwapchainCreateFlagsKHR addedFlags{};
        bool addedTiming{};
    };

    SwapchainTiming negotiatePresentTiming(const vk::Vulkan& vk, VkSwapchainCreateInfoKHR& driver) {
#if defined(VK_EXT_present_timing) && defined(VK_KHR_present_id2)
        if (!instance_info->presentTimingDevices.contains(vk.dev()) || driver.presentMode != VK_PRESENT_MODE_FIFO_KHR)
            return {};

        const auto query = reinterpret_cast<PFN_vkGetPhysicalDeviceSurfaceCapabilities2KHR>(
            layer_info->GetInstanceProcAddr(vk.inst(),
                "vkGetPhysicalDeviceSurfaceCapabilities2KHR"));
        VkSurfaceCapabilitiesPresentId2KHR ids{
            .sType = VK_STRUCTURE_TYPE_SURFACE_CAPABILITIES_PRESENT_ID_2_KHR,
        };
        VkPresentTimingSurfaceCapabilitiesEXT timing{
            .sType = VK_STRUCTURE_TYPE_PRESENT_TIMING_SURFACE_CAPABILITIES_EXT,
            .pNext = &ids,
        };
        VkSurfaceCapabilities2KHR caps{
            .sType = VK_STRUCTURE_TYPE_SURFACE_CAPABILITIES_2_KHR,
            .pNext = &timing,
        };
        const VkPhysicalDeviceSurfaceInfo2KHR surface{
            .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_SURFACE_INFO_2_KHR,
            .surface = driver.surface,
        };
        if (!query || query(vk.physdev(), &surface, &caps) != VK_SUCCESS ||
                !OwnedPresentTiming::surfaceSupported(timing, ids))
            return {};

        // Retries may remove only the flags we added, never application flags.
        constexpr VkSwapchainCreateFlagsKHR required =
            VK_SWAPCHAIN_CREATE_PRESENT_TIMING_BIT_EXT | VK_SWAPCHAIN_CREATE_PRESENT_ID_2_BIT_KHR;
        const auto added = required & ~driver.flags;
        driver.flags |= required;
        return {
            .enabled = true,
            .targetStage = OwnedPresentTiming::preferredTargetStage(timing.presentStageQueries),
            .addedFlags = added,
            .addedTiming = (added & VK_SWAPCHAIN_CREATE_PRESENT_TIMING_BIT_EXT) != 0,
        };
#else
        return {};
#endif
    }

    // Try the negotiated request, then the application's image count, then drop layer-owned timing.
    // The creation callback handles predecessor retirement and may modify oldSwapchain.
    void createLowerWithRetries(VkDevice device, const VkSwapchainCreateInfoKHR& app,
            VkSwapchainCreateInfoKHR& negotiated, const VkSwapchainCreateInfoKHR& driverInfo,
            VkSwapchainKHR* swapchain, SwapchainOutput& output, SwapchainTiming& timing,
            const auto& createLowerSwapchain) {
        const uint32_t provisionedMinImages = negotiated.minImageCount;
        LowerCreateAttempt attempt = LowerCreateAttempt::AsBuilt;
        VkSwapchainCreateInfoKHR attemptInfo = driverInfo;
        VkResult firstResult = VK_SUCCESS;
        VkResult res = VK_SUCCESS;
        for (;;) {
            const bool attemptOwnedTiming = timing.enabled &&
                attempt != LowerCreateAttempt::ApplicationCountWithoutOwnedTiming;
            res = createLowerSwapchain(attemptInfo, attempt == LowerCreateAttempt::AsBuilt);
            present_diagnostics::traceVulkanSetup(layerRoleName, app, attemptInfo,
                res, res == VK_SUCCESS ? *swapchain : VK_NULL_HANDLE, device);
            if (attempt == LowerCreateAttempt::AsBuilt)
                firstResult = res;
            // The final flags of this attempt. The request line above prints before the owned timing decision.
            std::cerr << "framegen-vulkan: lower swapchain create: step=" << lowerCreateAttemptName(attempt)
                      << " owned_present_timing=" << (attemptOwnedTiming ? 1 : 0)
                      << " flags=0x" << std::hex << attemptInfo.flags << std::dec
                      << " min_images=" << attemptInfo.minImageCount
                      << " result=" << static_cast<int>(res) << '\n';
            if (attempt != LowerCreateAttempt::AsBuilt)
                std::cerr << "framegen-vulkan: swapchain creation retry: requested="
                          << provisionedMinImages << " retried=" << app.minImageCount
                          << " first_result=" << static_cast<int>(firstResult)
                          << " result=" << static_cast<int>(res)
                          << " step=" << lowerCreateAttemptName(attempt) << '\n';
            const auto next = nextLowerCreateAttempt(attempt, res, app.minImageCount,
                provisionedMinImages, timing.addedTiming, attemptInfo.oldSwapchain);
            if (!next)
                break;
            attempt = *next;
            attemptInfo = driverInfo;
            attemptInfo.minImageCount = app.minImageCount;
            if (attempt == LowerCreateAttempt::ApplicationCountWithoutOwnedTiming)
                attemptInfo.flags &= ~timing.addedFlags;
            *swapchain = VK_NULL_HANDLE;
        }
        if (res != VK_SUCCESS) {
            if (output.canFallback && retryWithDmabuf(res, attemptInfo.oldSwapchain))
                output.fallback = OutputFallback::TryDmabuf;
            throw ls::vulkan_error(
                res, "vkCreateSwapchainKHR() failed"
            );
        }
        if (attempt != LowerCreateAttempt::AsBuilt) {
            negotiated.minImageCount = attemptInfo.minImageCount;
        }
        if (attempt == LowerCreateAttempt::ApplicationCountWithoutOwnedTiming) {
            // From here on this swapchain behaves as one that never had owned present timing.
            timing = {};
        }
    }

    std::vector<VkImage> lowerSwapchainImages(const vk::Vulkan& vk, VkSwapchainKHR swapchain) {
        const auto getImages = vk.df().GetSwapchainImagesKHR;
        uint32_t count{};
        auto result = getImages(vk.dev(), swapchain, &count, nullptr);
        if (result != VK_SUCCESS)
            throw ls::vulkan_error(result, "vkGetSwapchainImagesKHR() failed");
        if (!count)
            throw ls::vulkan_error(VK_ERROR_INITIALIZATION_FAILED, "vkGetSwapchainImagesKHR() returned no images");

        std::vector<VkImage> images(count);
        result = getImages(vk.dev(), swapchain, &count, images.data());
        if (result != VK_SUCCESS)
            throw ls::vulkan_error(result, "vkGetSwapchainImagesKHR() failed");
        return images;
    }

    VkResult createSwapchainWithFallback(
            VkDevice device,
            const VkSwapchainCreateInfoKHR* info,
            const VkAllocationCallbacks* alloc,
            VkSwapchainKHR* swapchain, bool allowNvCompute) {
        const auto& it = instance_info->devices.find(device);
        if (it == instance_info->devices.end())
            return VK_ERROR_INITIALIZATION_FAILED;

        OutputFallback fallback = OutputFallback::None;
        VkSwapchainKHR createdSwapchain{VK_NULL_HANDLE};
        bool lowerSwapchainCreated{false};
        std::shared_ptr<LiveSwapchain> live;
        const auto rollbackCreatedSwapchain = [&]() noexcept {
            if (!lowerSwapchainCreated || createdSwapchain == VK_NULL_HANDLE)
                return;

            static_cast<void>(takePresentWaitObserver(createdSwapchain));
            ReflexPresentAttributionRegistry::erase(createdSwapchain);
            if (live && live->images)
                present_layout::unregisterImages(device, live->images->images());
            if (live && live->context) live->context->stopOnScreenProfile();
            live.reset();
            it->second.df().DestroySwapchainKHR(
                device, createdSwapchain, alloc
            );
            *swapchain = VK_NULL_HANDLE;
            lowerSwapchainCreated = false;
        };

        const auto handleFailure = [&](const std::exception& e, VkResult result) {
            rollbackCreatedSwapchain();
            if (fallback == OutputFallback::TryDmabuf) {
                std::cerr << "framegen-vulkan: NVIDIA compute swapchain rejected, trying DMA-BUF: " << e.what() << '\n';
                return createSwapchainWithFallback(device, info, alloc, swapchain, false);
            }
            if (fallback == OutputFallback::TryNative && !info->oldSwapchain && dma::fallback(info->surface)) {
                std::cerr << "framegen-vulkan: DMA-BUF unavailable, retrying Vulkan WSI: " << e.what() << '\n';
                return createSwapchainWithFallback(device, info, alloc, swapchain, false);
            }
            std::cerr << "framegen-vulkan: swapchain creation failed:\n";
            std::cerr << "- " << e.what() << '\n';
            return result;
        };

        try {
            // `oldSwapchain` is retired for new acquisition by the lower WSI,
            // but images acquired before retirement may still be presented.
            // Keep framegen-vulkan's old context resources alive until the
            // application explicitly destroys that handle.

            // A live factor change can make the upper role request recreation
            // immediately after it observes a new profile. Force the lower
            // role past the present-path polling interval here so both split
            // layers build the replacement from the same saved revision.
            layer_info->root.update(true);
            live = std::make_shared<LiveSwapchain>(it->second, info->surface);

            // create swapchain
            VkSwapchainCreateInfoKHR newInfo = *info;
            SwapchainTiming timing;
            // The application already destroyed this null-old predecessor. A
            // compositor WSI needs it finalized first. Native Wayland can hand
            // off the still-associated lower swapchain if its fence is stuck.
            const uint64_t replacementWaitNs = retainedSwapchainReplacementWaitNs(
                surfaceOrigin(info->surface), layer_info->root.gamescopeSession());
            const auto retainedOldSwapchain =
                retainedSwapchainBeforeNullOldReplacement(
                    device,
                    info->surface,
                    info->oldSwapchain
                );
            const bool deferPredecessor = retainedOldSwapchain &&
                !finalizeRetiredSwapchain(*retainedOldSwapchain, replacementWaitNs);
            if (deferPredecessor && replacementWaitNs != 0)
                throw ls::vulkan_error(VK_ERROR_INITIALIZATION_FAILED,
                    "retained swapchain retirement failed before null-old replacement");

            const auto createLowerSwapchain = [&](VkSwapchainCreateInfoKHR& attemptInfo, const bool firstAttempt) {
                // Prevent collection while the lower driver takes the retained
                // handle. Passing oldSwapchain retires it even if create fails.
                std::unique_lock retirementLock(instance_info->retiredSwapchainsMutex,
                    std::defer_lock);
                if (deferPredecessor && firstAttempt) {
                    retirementLock.lock();
                    if (const auto retained = instance_info->retiredSwapchains.find(*retainedOldSwapchain);
                            retained != instance_info->retiredSwapchains.end() && !retained->second.lowerRetired) {
                        auto& old = retained->second;
                        if (!prepareLowerRetirement(old.context, old.internalImages, old.lowerRetired))
                            throw ls::vulkan_error(VK_ERROR_NATIVE_WINDOW_IN_USE_KHR,
                                "deferred presents still using the retained swapchain");
                        attemptInfo.oldSwapchain = retained->first;
                        std::cerr << "framegen-vulkan: passing retained Wayland swapchain to replacement create\n";
                    }
                }
                if (info->oldSwapchain != VK_NULL_HANDLE) {
                    if (const auto old = layer_info->root.swapchains.find(info->oldSwapchain)) {
                        const std::lock_guard lock(old->mutex);
                        if (!prepareLowerRetirement(old->context, old->images, old->lowerRetired))
                            throw ls::vulkan_error(VK_ERROR_NATIVE_WINDOW_IN_USE_KHR,
                                "deferred presents still using oldSwapchain");
                    }
                }
                return it->second.df().CreateSwapchainKHR(device, &attemptInfo, alloc, swapchain);
            };

            const auto& vk = it->second;
            const auto ownedQueue = instance_info->deferredPresentQueues.find(device);
            const auto worker = ownedQueue == instance_info->deferredPresentQueues.end()
                ? nullptr : ownedQueue->second;
            const auto caps = queryOutputCapabilities(vk, info->surface, worker.get(), allowNvCompute);
            SwapchainOutput output{.fallback = fallback};
            output.family = choosePresentFamily(vk, *info, caps, worker.get(), output.sharing);
            const bool needsGraphics = output.family == PresentFamilyRoute::Private && worker->computeOnly() &&
                !(caps.computeAllowed && computeEligible(*info, newInfo, caps.winePassThroughHdr));
            if (output.family == PresentFamilyRoute::Native || needsGraphics) {
                if (dma::enabled()) dma::select(info->surface, false, it->second, newInfo);
                const auto result = createLowerSwapchain(newInfo, true);
                if (result == VK_SUCCESS) {
                    createdSwapchain = *swapchain;
                    lowerSwapchainCreated = true;
                    layer_info->root.swapchains.publish(createdSwapchain, live);
                    lowerSwapchainCreated = false;
                    std::clog << "framegen-vulkan: native swapchain retained for incompatible present queue\n";
                }
                return result;
            }
            // The per-mode surface minimum needs VK_KHR_get_surface_capabilities2 and a surface maintenance1
            // extension on the instance. Both flags are ANDed over every shared instance (see InstanceInfo).
            const bool presentModeSurfaceQueries = instance_info->surfaceCapabilities2 &&
                (instance_info->surfaceMaintenance1.khr || instance_info->surfaceMaintenance1.ext);
            auto modification = layer_info->root.modifySwapchainCreateInfo(
                vk, newInfo, caps.winePassThroughHdr, presentModeSurfaceQueries, [&]() {
                    auto driverInfo = newInfo;
                    output.configure(vk, *info, driverInfo, caps, worker.get(), deferPredecessor);
                    if (!output.transport)
                        timing = negotiatePresentTiming(vk, driverInfo);

                    createLowerWithRetries(device, *info, newInfo, driverInfo, swapchain, output, timing,
                        createLowerSwapchain);
                    createdSwapchain = *swapchain;
                    lowerSwapchainCreated = true;
                    if (output.canFallback)
                        dma::select(info->surface, false, vk, driverInfo);
                });

            const auto& transport = output.transport;
            const auto route = output.route;
            auto swapchainImages = lowerSwapchainImages(vk, *swapchain);
            std::shared_ptr<WaylandPresentationFeedback> waylandPresentation;
            {
                const std::lock_guard lock(instance_info->surfaceStateMutex);
                const auto observer = instance_info->waylandPresentation.find(info->surface);
                if (observer != instance_info->waylandPresentation.end()) waylandPresentation = observer->second;
            }
            // Keeps the socket read after our last present; NVIDIA's present wait needs a reader.
            const bool waylandReaderStarted = waylandPresentation && waylandPresentation->startReader();
            // A started reader completes this swapchain's present waits from the compositor's feedback.
            // Inserted before the move below; the failure path erases it.
            if (waylandReaderStarted) {
                const std::lock_guard lock(instance_info->presentWaitObserversMutex);
                instance_info->presentWaitObservers.insert_or_assign(*swapchain, waylandPresentation);
            }
            if (transport) {
                if (!waylandReaderStarted) throw ls::error("DMA-BUF requires presentation feedback");
                dma::create(transport, it->second, *swapchain, newInfo.imageFormat,
                    newInfo.imageExtent, swapchainImages, worker->realCopyQueue);
            }
            // A compute-only worker cannot service ordinary graphics WSI.
            // Keep the original synchronous route if graphics has no spare queue.
            const auto selected = worker && worker->computeOnly() && !usesComputePresent(route)
                ? nullptr : worker;
            std::cerr << "framegen-vulkan: output route=" << outputRouteName(route)
                << " generation_family=" << live->vk.queueFamilyIndex() << '\n';
            if (route == OutputRoute::Compute && caps.nvOverride)
                std::cerr << "framegen-vulkan: NVIDIA " << (caps.gamescope ? "Gamescope" : "Wayland")
                          << " compute presentation without advertised support "
                             "(VUID-vkQueuePresentKHR-pSwapchains-01292), set "
                          << (caps.gamescope ? "FGVK_GAMESCOPE_NV_COMPUTE" : "FGVK_COMPUTE_PRESENT") << "=0 to disable\n";
            const SwapchainInfo swapchainInfo{
                .images = std::move(swapchainImages),
                .surface = info->surface,
                .surfaceOrigin = caps.origin,
                .x11Window = surfaceX11Window(info->surface),
                .winePassThroughHdr = caps.winePassThroughHdr,
                .waylandPresentation = std::move(waylandPresentation),
                .deferredPresentQueue = selected,
                .outputRoute = route,
                .gamescope = caps.gamescope,
                .commitLeadUs = dma::commitLeadUs(transport),
                .alternatePresentFamily = output.family == PresentFamilyRoute::Private,
                .ownedPresentTiming = timing.enabled,
                .presentMetering = !transport && instance_info->presentMeteringDevices.contains(device),
                .applicationPresentTiming = instance_info->applicationTimingDevices.contains(device),
#if defined(VK_EXT_present_timing) && defined(VK_KHR_present_id2)
                // The lower swapchain can use either layer-owned timing or the application's flag.
                .applicationSwapchainTiming = instance_info->applicationTimingDevices.contains(device) &&
                    (timing.enabled || (newInfo.flags & VK_SWAPCHAIN_CREATE_PRESENT_TIMING_BIT_EXT) != 0),
#if defined(VK_KHR_present_wait2)
                // This refresh probe polls the lower driver. DMA-BUF IDs exist only
                // on the real surface, where Wayland already supplies the refresh
                // and completes application waits via waitWithCompositorFeedback.
                .applicationPresentFeedback = !transport && instance_info->presentFeedbackDevices.contains(device) &&
                    (newInfo.flags & VK_SWAPCHAIN_CREATE_PRESENT_ID_2_BIT_KHR) != 0 &&
                    (newInfo.flags & VK_SWAPCHAIN_CREATE_PRESENT_WAIT_2_BIT_KHR) != 0,
#endif
#endif
                .copyTimestampCalibration = instance_info->copyCalibrationDevices.contains(device),
                .ownedPresentTimingTargetStage = timing.targetStage,
                .format = newInfo.imageFormat,
                .colorSpace = newInfo.imageColorSpace,
                .requestedMinImageCount = info->minImageCount,
                .provisionedMinImageCount = newInfo.minImageCount,
                .applicationOldSwapchainProvided =
                    info->oldSwapchain != VK_NULL_HANDLE,
                .applicationExtent = modification.applicationExtent,
                .extent = newInfo.imageExtent,
                .incomingPresentMode = info->presentMode,
                .presentMode = newInfo.presentMode,
                .privateOrderedTransport =
                    modification.privateOrderedTransport,
                .replacement = swapchainCreateIsReplacement(
                    newInfo.oldSwapchain, retainedOldSwapchain.has_value()
                ),
            };

            // An enabled implicit layer can run in a process that does not
            // match a configured game profile (launchers and helper processes
            // are common examples). Keep that process on its original Vulkan
            // presentation path without attempting to construct framegen-vulkan's
            // optional backend.
            if (!layer_info->root.active()) {
                if (transport) throw ls::error("DMA-BUF requires a managed swapchain");
                layer_info->root.swapchains.publish(*swapchain, live);
                lowerSwapchainCreated = false;
                return VK_SUCCESS;
            }

            // Creating interpolation resources is optional. If the game's
            // lower swapchain is valid but framegen-vulkan's private backend cannot start
            // (for example an unavailable DLL or unsupported private-device
            // capability), retain the real-frame presentation path instead of
            // turning an engine failure into a game startup failure.
            try {
                layer_info->root.createSwapchainContext(
                    *live, swapchainInfo,
                    instance_info->presentRetirementDevices.contains(device)
                );
            } catch (const std::exception& e) {
                if (transport) throw;
                layer_info->root.swapchains.publish(*swapchain, live);
                lowerSwapchainCreated = false;
                std::cerr << "framegen-vulkan: frame-generation context initialization "
                             "failed; native presentation retained:\n"
                          << "- " << e.what() << '\n';
                return VK_SUCCESS;
            }

#if defined(VK_KHR_present_wait2) && defined(VK_KHR_present_id2)
            // The gamescope on-screen gate, decided once per lower swapchain from the application's own
            // create flags. Owned present timing already adds a VkPresentId2KHR node of its own, so that
            // case stays unavailable until its ID is owned too.
            {
                const auto nextWaitForPresent2 = reinterpret_cast<PFN_vkWaitForPresent2KHR>(
                    instance_info->funcs.GetDeviceProcAddr(device, "vkWaitForPresent2KHR"));
                const bool profiling = present_diagnostics::pacingProfileEnabled();
                // The session kind: a gamescope session first, else an X11 surface (Xwayland or plain X11).
                // Native Wayland surfaces outside gamescope have no kind and never take the watcher.
                const OnScreenKind kind = caps.gamescope ? OnScreenKind::Gamescope
                    : caps.origin == SurfaceOrigin::Xlib || caps.origin == SurfaceOrigin::Xcb ? OnScreenKind::X11
                    : OnScreenKind::None;
                auto gate = onScreenGate(profiling, kind,
                    (newInfo.flags & VK_SWAPCHAIN_CREATE_PRESENT_ID_2_BIT_KHR) != 0,
                    (newInfo.flags & VK_SWAPCHAIN_CREATE_PRESENT_WAIT_2_BIT_KHR) != 0,
                    nextWaitForPresent2 != nullptr);
                if (gate.active && timing.enabled) gate = {false, "owned-present-timing", kind};
                if (gate.active) {
                    try {
                        live->context->startOnScreenProfile(device, *swapchain, nextWaitForPresent2);
                    } catch (const std::exception& e) {
                        gate = {false, "watcher-thread", kind};
                        std::cerr << "framegen-vulkan: gamescope on-screen watcher could not start: "
                                  << e.what() << '\n';
                    }
                }
                if (profiling) {
                    std::clog << "framegen-vulkan: gamescope on-screen profile: state=";
                    if (gate.active)
                        std::clog << "active";
                    else
                        std::clog << "unavailable reason=" << gate.reason;
                    if (kind != OnScreenKind::None)
                        std::clog << " kind=" << onScreenKindName(kind);
                    std::clog << '\n';
                }
            }
#endif
            if (swapchainInfo.alternatePresentFamily && selected && !selected->computeOnly())
                live->alternateQueue = selected;
            auto application = *info;
            if (usesComputeCopies(swapchainInfo.outputRoute) || swapchainInfo.alternatePresentFamily)
                output.sharing.apply(application);
            installInternalSwapchainImages(*live, modification.applicationMaxImageCount, application, *swapchain,
                swapchainInfo);

            if (transport && !live->images) throw ls::error("DMA-BUF requires internal game images");
            if (present_diagnostics::pacingProfileEnabled() && caps.origin == SurfaceOrigin::Wayland) {
                std::ostringstream line;
                line << "framegen-vulkan: present diagnostics: operation=dmabuf-output swapchain=" << *swapchain
                     << " active=" << bool(transport) << " compute=" << swapchainInfo.computePresentQueue()
                     << " format=" << info->imageFormat << " colorspace=" << info->imageColorSpace
                     << " width=" << info->imageExtent.width << " height=" << info->imageExtent.height
                     << " images=" << swapchainInfo.images.size() << '\n';
                present_diagnostics::writePacingProfileRecords(line.str());
            }
            // The Reflex attribution entry of this managed swapchain (native paths have none).
            static_cast<void>(ReflexPresentAttributionRegistry::get(*swapchain));
            layer_info->root.swapchains.publish(*swapchain, live);

            lowerSwapchainCreated = false;
            return VK_SUCCESS;
        } catch (const ls::vulkan_error& e) {
            return handleFailure(e, e.error());
        } catch (const std::exception& e) {
            return handleFailure(e, VK_ERROR_INITIALIZATION_FAILED);
        }
    }

    VkResult myvkCreateSwapchainKHR(VkDevice device, const VkSwapchainCreateInfoKHR* info,
            const VkAllocationCallbacks* alloc, VkSwapchainKHR* swapchain) {
        return createSwapchainWithFallback(device, info, alloc, swapchain, true);
    }

    // Lower result-count semantics for the private image set: a null array
    // reports the count; a short array receives a prefix and VK_INCOMPLETE.
    VkResult reportInternalSwapchainImages(std::span<const VkImage> source,
            uint32_t* count, VkImage* images) {
        if (!count) return VK_ERROR_INITIALIZATION_FAILED;
        if (!images) {
            *count = static_cast<uint32_t>(source.size());
            return VK_SUCCESS;
        }
        const size_t copied = std::min<size_t>(*count, source.size());
        std::copy_n(source.begin(), copied, images);
        *count = static_cast<uint32_t>(copied);
        return copied < source.size() ? VK_INCOMPLETE : VK_SUCCESS;
    }

    VkResult myvkGetSwapchainImagesKHRBody(VkDevice device, VkSwapchainKHR swapchain,
            uint32_t* count, VkImage* images);
    VkResult myvkGetSwapchainImagesKHR(VkDevice device, VkSwapchainKHR swapchain,
            uint32_t* count, VkImage* images) {
        present_diagnostics::LayerCallSpan span(present_diagnostics::LayerCall::GetSwapchainImages);
        return span.returned(myvkGetSwapchainImagesKHRBody(device, swapchain, count, images));
    }
    VkResult myvkGetSwapchainImagesKHRBody(VkDevice device, VkSwapchainKHR swapchain,
            uint32_t* count, VkImage* images) {
        if (!instance_info) return VK_ERROR_INITIALIZATION_FAILED;
        if (const auto internal = internalImagesFor(swapchain))
            return reportInternalSwapchainImages(internal->images(), count, images);
        const auto lower = reinterpret_cast<PFN_vkGetSwapchainImagesKHR>(
            instance_info->funcs.GetDeviceProcAddr(device, "vkGetSwapchainImagesKHR"));
        if (!lower) return VK_ERROR_EXTENSION_NOT_PRESENT;
        return lower(device, swapchain, count, images);
    }

#if defined(VK_KHR_swapchain_maintenance1) || defined(VK_EXT_swapchain_maintenance1)
    // Shared by both spellings, which use the same info struct layout.
    VkResult releaseSwapchainImagesCommon(VkDevice device,
            const VkReleaseSwapchainImagesInfoKHR* info, const char* name) {
        if (!instance_info || !info) return VK_ERROR_INITIALIZATION_FAILED;
        if (auto internal = internalImagesFor(info->swapchain)) {
            return internal->releaseApplicationImages(std::span<const uint32_t>(
                info->pImageIndices, info->imageIndexCount));
        }
        const auto lower = reinterpret_cast<PFN_vkReleaseSwapchainImagesKHR>(
            instance_info->funcs.GetDeviceProcAddr(device, name));
        if (!lower) return VK_ERROR_EXTENSION_NOT_PRESENT;
        return lower(device, info);
    }
#endif

#if defined(VK_KHR_swapchain_maintenance1)
    VkResult myvkReleaseSwapchainImagesKHRBody(VkDevice device,
            const VkReleaseSwapchainImagesInfoKHR* info);
    VkResult myvkReleaseSwapchainImagesKHR(VkDevice device,
            const VkReleaseSwapchainImagesInfoKHR* info) {
        present_diagnostics::LayerCallSpan span(present_diagnostics::LayerCall::ReleaseSwapchainImages);
        return span.returned(myvkReleaseSwapchainImagesKHRBody(device, info));
    }
    VkResult myvkReleaseSwapchainImagesKHRBody(VkDevice device,
            const VkReleaseSwapchainImagesInfoKHR* info) {
        return releaseSwapchainImagesCommon(device, info, "vkReleaseSwapchainImagesKHR");
    }
#endif

#if defined(VK_EXT_swapchain_maintenance1)
    VkResult myvkReleaseSwapchainImagesEXTBody(VkDevice device,
            const VkReleaseSwapchainImagesInfoEXT* info);
    VkResult myvkReleaseSwapchainImagesEXT(VkDevice device,
            const VkReleaseSwapchainImagesInfoEXT* info) {
        present_diagnostics::LayerCallSpan span(present_diagnostics::LayerCall::ReleaseSwapchainImages);
        return span.returned(myvkReleaseSwapchainImagesEXTBody(device, info));
    }
    VkResult myvkReleaseSwapchainImagesEXTBody(VkDevice device,
            const VkReleaseSwapchainImagesInfoEXT* info) {
        return releaseSwapchainImagesCommon(device, info, "vkReleaseSwapchainImagesEXT");
    }
#endif
}
