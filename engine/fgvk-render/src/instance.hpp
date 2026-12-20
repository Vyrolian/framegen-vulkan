/* SPDX-License-Identifier: GPL-3.0-or-later */

#pragma once

#include "fgvk-backend/fgvk.hpp"
#include "fgvk-common/configuration/config.hpp"
#include "fgvk-common/helpers/errors.hpp"
#include "fgvk-common/helpers/pointers.hpp"
#include "fgvk-common/vulkan/vulkan.hpp"
#include "runtime_transition.hpp"
#include "swapchain/swapchain.hpp"
#include "swapchain/live_registry.hpp"

#include <atomic>
#include <chrono>
#include <cmath>
#include <cstddef>
#include <cstdint>
#include <memory>
#include <mutex>
#include <optional>
#include <string>
#include <unordered_map>
#include <unordered_set>

#include <vulkan/vulkan_core.h>

namespace fgvk::layer {

    struct ConfigurationUpdateResult {
        bool reloaded{false};
        size_t liveContextsUpdated{0};
        size_t swapchainRecreationDeferredContexts{0};
        size_t processRestartDeferredContexts{0};
        size_t recreationRequestedContexts{0};
        bool processProfileChangeDeferred{false};
    };

    struct SwapchainCreateModification {
        bool privateOrderedTransport{false};
        bool swapchainImageCountCompatibility{false};
        // Surface minimum M: the plain minimum, or the per-mode maximum over the lower present-mode group (FI4b).
        uint32_t surfaceMinImageCount{};
        uint32_t applicationMaxImageCount{};
        VkExtent2D applicationExtent{};
        VkExtent2D presentationExtent{};
    };

    struct LiveSwapchain {
        LiveSwapchain(vk::Vulkan& wrapper, VkSurfaceKHR owner)
            : vk(wrapper), device(wrapper.dev()), surface(owner) {}

        vk::Vulkan& vk;
        const VkDevice device;
        const VkSurfaceKHR surface;
        std::shared_ptr<DeferredPresentQueue> alternateQueue;
        std::mutex imagesMutex; // Present wait errors can wake a blocked acquire.
        std::shared_ptr<InternalSwapchainImages> images;
        // Set before publication. A native entry has no context.
        bool managed{};
        std::mutex mutex;
        bool lowerRetired{};
        std::optional<Swapchain> context;
    };

    /// Root context of the framegen-vulkan layer.
    class Root {
    public:
        /// create the fgvk root context
        /// @throws ls::error on failure
        Root();

        /// check if the layer is active
        /// @return true if active
        [[nodiscard]] bool active() const { return profileActive.load(std::memory_order_relaxed); }

        /// Whether this matched framegen-vulkan process provisioned frame-generation
        /// interop at device creation. Provisioning is independent from the
        /// live 0x execution state so 0x can become active in place.
        [[nodiscard]] bool frameGenerationInteropProvisioned() const {
            return this->frameGenerationInteropProvisionedAtStartup;
        }

        [[nodiscard]] bool opticalAtStartup() const { return this->backendAtStartup.optical_flow; }

        [[nodiscard]] bool fp16RequestedAtStartup() const {
            return this->backendAtStartup.allow_fp16;
        }

        /// Whether the process was started inside a Gamescope session, detected once at layer init.
        [[nodiscard]] bool gamescopeSession() const {
            return this->gamescopeSessionAtStartup;
        }

        /// Whether the process runs under Wine: the identification found a mapped Windows
        /// executable, detected once at layer init and independent of profile matching.
        [[nodiscard]] bool wineProcess() const {
            return this->wineProcessAtStartup;
        }

        [[nodiscard]] bool dmaOutputRequested() const {
            const auto profile = currentProfile();
            return profile && profile->frame_generation_enabled && profile->multiplier == 2 && !gamescopeSession();
        }

        /// ensure the layer is up-to-date
        /// @param forceConfigurationPoll bypass the present-path polling
        /// interval at an application-owned swapchain creation boundary
        /// @return classification of any configuration update
        ConfigurationUpdateResult update(bool forceConfigurationPoll = false);

        /// modify instance create info
        /// @param createInfo original create info
        /// @param finish function to call after modification
        void modifyInstanceCreateInfo(VkInstanceCreateInfo& createInfo,
            const std::function<void(void)>& finish) const;
        /// modify device create info
        /// @param createInfo original create info
        /// @param swapchainMaintenance1Extension optional supported spelling
        /// @param finish function to call after modification
        void modifyDeviceCreateInfo(VkDeviceCreateInfo& createInfo,
            const char* swapchainMaintenance1Extension,
            const std::function<void(void)>& finish) const;

        /// modify swapchain create info
        /// @param vk vulkan instance
        /// @param createInfo original create info
        /// @param winePassThroughHdr native Wayland surface in a Wine process (H3)
        /// @param presentModeSurfaceQueries every instance enabled VK_KHR_get_surface_capabilities2 and a surface
        /// maintenance1 extension, so the per-mode surface minimum may be queried (FI4b)
        /// @param finish function to call after modification
        [[nodiscard]] SwapchainCreateModification modifySwapchainCreateInfo(
            const vk::Vulkan& vk, VkSwapchainCreateInfoKHR& createInfo,
            bool winePassThroughHdr, bool presentModeSurfaceQueries,
            const std::function<void(void)>& finish) const;
        // FI1: the attached backend of an application device; nullptr when it cannot be created (reported once).
        backend::Instance* attachedBackendFor(const vk::Vulkan& vk);
        [[nodiscard]] bool hasAttachedBackend(VkDevice device) const {
            const std::lock_guard lock(backendMutex);
            return attachedBackends.contains(device);
        }
        // Destroys the attached backend. Its contexts must already be closed and the device idle.
        void destroyAttachedBackend(VkDevice device);
        void createSwapchainContext(LiveSwapchain& live, const SwapchainInfo& info,
            bool swapchainMaintenance1Enabled);
    private:
        mutable std::mutex profileMutex;
        mutable std::mutex backendMutex;
        std::atomic_bool profileActive{};
        [[nodiscard]] std::optional<ls::GameConf> currentProfile() const {
            const std::lock_guard lock(profileMutex);
            return active_profile;
        }
        ls::WatchedConfig config;
        std::optional<ls::GameConf> active_profile;
        bool frameGenerationInteropProvisionedAtStartup{false};
        ls::ProfileBackend backendAtStartup;
        bool gamescopeSessionAtStartup{false};
        bool wineProcessAtStartup{false};
        bool threeImageCompatibility{false};
        bool swapchainImageCountCompatibilityConfiguredAtStartup{false};

        ls::lazy<backend::Instance> backend;
        // FI1: one attached backend per application device, created at its first frame-generation swapchain.
        std::unordered_map<VkDevice, std::unique_ptr<backend::Instance>> attachedBackends;
        std::unordered_set<VkDevice> attachedUnavailable;
        std::optional<ls::GameConf> backendProfile;
        std::optional<std::chrono::steady_clock::time_point> lastConfigurationPoll;
        uint64_t runtimeStateRevision{1};
    public:
        // Destroy remaining contexts before the backends they borrow.
        LiveSwapchains<LiveSwapchain> swapchains;
    };

}
