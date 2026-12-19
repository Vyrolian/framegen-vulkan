/* SPDX-License-Identifier: GPL-3.0-or-later */

#pragma once

#include "../helpers/pointers.hpp"
#include "device_features.hpp"

#include <bitset>
#include <cstdint>
#include <filesystem>
#include <functional>
#include <memory>
#include <optional>
#include <mutex>
#include <string>
#include <string_view>
#include <vector>

#include <vulkan/vulkan_core.h>
#include <vulkan/vk_layer.h>

namespace vk {

    /// vulkan instance function pointers
    struct VulkanInstanceFuncs {
        PFN_vkDestroyInstance DestroyInstance;
        PFN_vkEnumeratePhysicalDevices EnumeratePhysicalDevices;
        PFN_vkEnumerateDeviceExtensionProperties EnumerateDeviceExtensionProperties;
        PFN_vkGetPhysicalDeviceProperties GetPhysicalDeviceProperties;
        PFN_vkGetPhysicalDeviceProperties2 GetPhysicalDeviceProperties2;
        PFN_vkGetPhysicalDeviceQueueFamilyProperties GetPhysicalDeviceQueueFamilyProperties;
        PFN_vkGetPhysicalDeviceFeatures2 GetPhysicalDeviceFeatures2;
        PFN_vkGetPhysicalDeviceFormatProperties GetPhysicalDeviceFormatProperties;
        PFN_vkGetPhysicalDeviceImageFormatProperties2 GetPhysicalDeviceImageFormatProperties2;
        PFN_vkGetPhysicalDeviceMemoryProperties GetPhysicalDeviceMemoryProperties;
        PFN_vkGetPhysicalDeviceMemoryProperties2 GetPhysicalDeviceMemoryProperties2;
        PFN_vkCreateDevice CreateDevice;
        PFN_vkGetDeviceProcAddr GetDeviceProcAddr;

        // extension functions
        PFN_vkGetPhysicalDeviceSurfaceCapabilitiesKHR GetPhysicalDeviceSurfaceCapabilitiesKHR;
        PFN_vkGetPhysicalDeviceSurfaceFormatsKHR GetPhysicalDeviceSurfaceFormatsKHR;
        PFN_vkGetPhysicalDeviceSurfacePresentModesKHR GetPhysicalDeviceSurfacePresentModesKHR;
        PFN_vkGetPhysicalDeviceSurfaceSupportKHR GetPhysicalDeviceSurfaceSupportKHR;
        // Optional diagnostics and queue-priority queries; null when the loader lacks them.
        PFN_vkGetPhysicalDeviceQueueFamilyProperties2 GetPhysicalDeviceQueueFamilyProperties2;
        PFN_vkGetPhysicalDeviceCalibrateableTimeDomainsKHR GetPhysicalDeviceCalibrateableTimeDomainsKHR;
        // Optional surface format query (VK_KHR_get_surface_capabilities2); null when the instance lacks it.
        PFN_vkGetPhysicalDeviceSurfaceFormats2KHR GetPhysicalDeviceSurfaceFormats2KHR;
        // Optional per-present-mode surface query (FI4b, VK_KHR_get_surface_capabilities2 with a surface maintenance1
        // extension); null when the instance lacks it. Call it only when the instance enabled both.
        PFN_vkGetPhysicalDeviceSurfaceCapabilities2KHR GetPhysicalDeviceSurfaceCapabilities2KHR;
    };

    /// initialize vulkan instance function pointers
    /// @param instance vulkan instance handle
    /// @param mpa function to get instance proc addresses
    /// @param graphical whether the device is graphical (rather than compute)
    /// @return initialized function pointers
    VulkanInstanceFuncs initVulkanInstanceFuncs(VkInstance instance, PFN_vkGetInstanceProcAddr mpa,
        bool graphical);

    /// Global loader query for layers whose pre-instance entrypoint only
    /// enumerates their own extensions. This does not create an instance.
    VkResult VKAPI_CALL enumerateLoaderInstanceExtensionProperties(
        const char* layerName, uint32_t* count, VkExtensionProperties* properties);

    using PhysicalDeviceSelector = const std::function<
        VkPhysicalDevice(
            const VulkanInstanceFuncs&,
            const std::vector<VkPhysicalDevice>&
        )
    >&;

    /// vulkan device function pointers
    struct VulkanDeviceFuncs {
        PFN_vkGetDeviceQueue GetDeviceQueue;
        PFN_vkDeviceWaitIdle DeviceWaitIdle;
        PFN_vkCreateCommandPool CreateCommandPool;
        PFN_vkDestroyCommandPool DestroyCommandPool;
        PFN_vkCreateDescriptorPool CreateDescriptorPool;
        PFN_vkDestroyDescriptorPool DestroyDescriptorPool;
        PFN_vkCreateBuffer CreateBuffer;
        PFN_vkDestroyBuffer DestroyBuffer;
        PFN_vkGetBufferMemoryRequirements GetBufferMemoryRequirements;
        PFN_vkAllocateMemory AllocateMemory;
        PFN_vkFreeMemory FreeMemory;
        PFN_vkBindBufferMemory BindBufferMemory;
        PFN_vkMapMemory MapMemory;
        PFN_vkUnmapMemory UnmapMemory;
        PFN_vkAllocateCommandBuffers AllocateCommandBuffers;
        PFN_vkFreeCommandBuffers FreeCommandBuffers;
        PFN_vkBeginCommandBuffer BeginCommandBuffer;
        PFN_vkEndCommandBuffer EndCommandBuffer;
        PFN_vkCmdPipelineBarrier CmdPipelineBarrier;
        PFN_vkCmdBlitImage CmdBlitImage;
        PFN_vkCmdCopyImage CmdCopyImage;
        PFN_vkCmdClearColorImage CmdClearColorImage;
        PFN_vkCmdBindPipeline CmdBindPipeline;
        PFN_vkCmdBindDescriptorSets CmdBindDescriptorSets;
        PFN_vkCmdDispatch CmdDispatch;
        PFN_vkCmdCopyBufferToImage CmdCopyBufferToImage;
        PFN_vkCmdCopyImageToBuffer CmdCopyImageToBuffer;
        PFN_vkQueueSubmit QueueSubmit;
        PFN_vkAllocateDescriptorSets AllocateDescriptorSets;
        PFN_vkFreeDescriptorSets FreeDescriptorSets;
        PFN_vkUpdateDescriptorSets UpdateDescriptorSets;
        PFN_vkCreateFence CreateFence;
        PFN_vkDestroyFence DestroyFence;
        PFN_vkResetFences ResetFences;
        PFN_vkGetFenceStatus GetFenceStatus;
        PFN_vkWaitForFences WaitForFences;
        PFN_vkCreateImage CreateImage;
        PFN_vkDestroyImage DestroyImage;
        PFN_vkGetImageMemoryRequirements GetImageMemoryRequirements;
        PFN_vkBindImageMemory BindImageMemory;
        PFN_vkCreateImageView CreateImageView;
        PFN_vkDestroyImageView DestroyImageView;
        PFN_vkCreateSampler CreateSampler;
        PFN_vkDestroySampler DestroySampler;
        PFN_vkCreateSemaphore CreateSemaphore;
        PFN_vkDestroySemaphore DestroySemaphore;
        PFN_vkCreateShaderModule CreateShaderModule;
        PFN_vkDestroyShaderModule DestroyShaderModule;
        PFN_vkCreateDescriptorSetLayout CreateDescriptorSetLayout;
        PFN_vkDestroyDescriptorSetLayout DestroyDescriptorSetLayout;
        PFN_vkCreatePipelineLayout CreatePipelineLayout;
        PFN_vkDestroyPipelineLayout DestroyPipelineLayout;
        PFN_vkCreatePipelineCache CreatePipelineCache;
        PFN_vkDestroyPipelineCache DestroyPipelineCache;
        PFN_vkGetPipelineCacheData GetPipelineCacheData;
        PFN_vkCreateComputePipelines CreateComputePipelines;
        PFN_vkDestroyPipeline DestroyPipeline;

        // extension functions
        PFN_vkSignalSemaphoreKHR SignalSemaphoreKHR;
        PFN_vkWaitSemaphoresKHR WaitSemaphoresKHR;
        // Diagnostics only (D7). Null when the device does not expose it.
        PFN_vkGetSemaphoreCounterValueKHR GetSemaphoreCounterValueKHR;
        PFN_vkGetMemoryFdKHR GetMemoryFdKHR;
        PFN_vkImportSemaphoreFdKHR ImportSemaphoreFdKHR;
        PFN_vkGetSemaphoreFdKHR GetSemaphoreFdKHR;
        PFN_vkCreateSwapchainKHR CreateSwapchainKHR;
        PFN_vkGetSwapchainImagesKHR GetSwapchainImagesKHR;
        PFN_vkAcquireNextImageKHR AcquireNextImageKHR;
        PFN_vkAcquireNextImage2KHR AcquireNextImage2KHR;
        PFN_vkQueuePresentKHR QueuePresentKHR;
        PFN_vkDestroySwapchainKHR DestroySwapchainKHR;
    };

    /// initialize vulkan device function pointers
    /// @param fi instance function pointers
    /// @param device logical device handle
    /// @param graphical whether the device is graphical (rather than compute)
    /// @return initialized function pointers
    VulkanDeviceFuncs initVulkanDeviceFuncs(const VulkanInstanceFuncs& fi, VkDevice device,
        bool graphical, bool frameGenerationInteropEnabled = true);

    /// vulkan version wrapper
    class version {
    public:
        /// construct from version numbers
        version(uint8_t major, uint8_t minor, uint8_t patch)
            : major(major), minor(minor), patch(patch) {}

        /// convert to Vulkan version
        [[nodiscard]] uint32_t into() const {
            return VK_MAKE_VERSION(major, minor, patch);
        }
    private:
        uint8_t major{};
        uint8_t minor{};
        uint8_t patch{};
    };

    namespace detail {
        /// The application queue of the vkQueuePresentKHR call this thread is inside (PresentQueueScope).
        struct PresentQueue {
            VkDevice device{VK_NULL_HANDLE};
            uint32_t family{UINT32_MAX};
            VkQueue queue{VK_NULL_HANDLE};
            std::mutex* mutex{};
        };
        // NOLINTNEXTLINE(cppcoreguidelines-avoid-non-const-global-variables): per-thread call scope, set only by PresentQueueScope
        inline thread_local PresentQueue currentPresentQueue{};
    }

    /// During vkQueuePresentKHR, application-queue work uses the queue the application presents on.
    /// That queue is the only application queue the layer may
    /// use without the application's lock, and only during that call (vkQueueSubmit's queue is externally
    /// synchronized). Another application queue, such as index 0 of the family, may carry the application's own
    /// work, including waits on values the application signals only after this present returns (Longshot's present
    /// gate), so a CPU wait on layer work queued there can deadlock. Vulkan::queue() honours the scope only for its
    /// own device and queue family (command pools are per family); otherwise it keeps its default queue.
    /// A scope selecting the private queue supplies its mutex for host synchronization.
    class PresentQueueScope {
    public:
        PresentQueueScope(VkDevice device, uint32_t family, VkQueue queue,
                std::mutex* mutex = nullptr) noexcept
            : previous(detail::currentPresentQueue) {
            detail::currentPresentQueue = {.device = device, .family = family, .queue = queue, .mutex = mutex};
        }
        ~PresentQueueScope() { detail::currentPresentQueue = this->previous; }
        PresentQueueScope(const PresentQueueScope&) = delete;
        PresentQueueScope& operator=(const PresentQueueScope&) = delete;
        PresentQueueScope(PresentQueueScope&&) = delete;
        PresentQueueScope& operator=(PresentQueueScope&&) = delete;

        [[nodiscard]] static VkQueue queueFor(VkDevice device, uint32_t family, VkQueue fallback) noexcept {
            const auto& present = detail::currentPresentQueue;
            if (present.queue != VK_NULL_HANDLE && present.device == device && present.family == family)
                return present.queue;
            return fallback;
        }
    private:
        detail::PresentQueue previous;
    };

    /// vulkan instance
    class Vulkan {
    public:
        /// create a vulkan instance
        /// @param appName name of the application
        /// @param appVersion version of the application
        /// @param engineName name of the engine
        /// @param engineVersion version of the engine
        /// @param selectPhysicalDevice function to select the physical device
        /// @param isGraphical whether the device is graphical (rather than compute)
        /// @param setLoaderData optional function to set loader data
        /// @param cachefile optional path to pipeline cache file
        /// @throws ls::vulkan_error on failure
        Vulkan(const std::string& appName, version appVersion,
            const std::string& engineName, version engineVersion,
            PhysicalDeviceSelector selectPhysicalDevice,
            bool isGraphical = false,
            std::optional<PFN_vkSetDeviceLoaderData> setLoaderData = std::nullopt,
            const std::optional<std::filesystem::path>& cachefile = std::nullopt);

        /// create based on an existing externally managed vulkan instance.
        /// @param instance vulkan instance handle
        /// @param device logical device handle
        /// @param physdev physical device handle
        /// @param instanceFuncs instance function pointers
        /// @param deviceFuncs device function pointers
        /// @param isGraphical whether the device is graphical (rather than compute)
        /// @param setLoaderData optional function to set loader data
        /// @param cachefile optional path to pipeline cache file
        /// @param shaderFloat16Enabled whether the device enabled shaderFloat16
        /// @param calibratedTimestamps the enabled calibrated-timestamps extension name (FI1), or null
        /// @throws ls::vulkan_error on failure
        Vulkan(VkInstance instance, VkDevice device,
            VkPhysicalDevice physdev,
            VulkanInstanceFuncs instanceFuncs,
            VulkanDeviceFuncs deviceFuncs,
            uint32_t queueFamilyIndex,
            bool frameGenerationInteropEnabled,
            bool isGraphical = true,
            std::optional<PFN_vkSetDeviceLoaderData> setLoaderData = std::nullopt,
            const std::optional<std::filesystem::path>& cachefile = std::nullopt,
            bool shaderFloat16Enabled = false,
            const char* calibratedTimestamps = nullptr);

        /// find a memory type index
        /// @param validTypes bitset of valid memory types
        /// @param hostVisibility whether the memory should be host visible
        /// @return the memory type index
        [[nodiscard]] std::optional<uint32_t> findMemoryTypeIndex(
            std::bitset<32> validTypes, bool hostVisibility) const;

        /// Check whether an optimal-tiled image can be shared through an
        /// opaque file descriptor with the requested usage and direction.
        [[nodiscard]] bool supportsExternalImageFormat(
            VkFormat format,
            VkImageUsageFlags usage,
            VkExternalMemoryFeatureFlags requiredExternalFeatures
        ) const;

        /// Check the optimal-tiled feature bits used by transfer operations
        /// that are not represented by VkImageUsageFlags alone.
        [[nodiscard]] bool supportsOptimalTilingFormatFeatures(
            VkFormat format,
            VkFormatFeatureFlags requiredFeatures
        ) const;

        /// Check whether this physical device exposes the extended storage
        /// image formats required by packed RGB10A2 compute output.
        [[nodiscard]] bool supportsStorageImageExtendedFormats() const;

        /// persist the pipeline cache to file, silently failing on error
        void persistPipelineCache() const noexcept;

        /// get the vulkan instance
        /// @return the instance handle
        [[nodiscard]] const auto& inst() const { return this->instance.get(); }
        /// get the vulkan device
        /// @return the device handle
        [[nodiscard]] const auto& dev() const { return this->device.get(); }
        /// get the physical device
        /// @return the physical device handle
        [[nodiscard]] VkPhysicalDevice physdev() const { return this->phys_dev; }
        /// get the command pool
        /// @return the command pool handle
        [[nodiscard]] const auto& cmdpool() const { return this->cmdPool.get(); }
        /// get the pipeline cache
        /// @return the pipeline cache handle
        [[nodiscard]] const auto& cache() const { return this->pipelineCache.get(); }
        /// get the scoped work queue for this device and queue family, or the default queue outside that scope
        /// @return the queue handle
        [[nodiscard]] VkQueue queue() const {
            return PresentQueueScope::queueFor(*this->device, this->queueFamilyIdx, this->computeQueue);
        }
        /// the queue taken at device creation (index 0 of the family on an application device), whatever scope is open
        [[nodiscard]] VkQueue defaultQueue() const { return this->computeQueue; }
        /// Submit on queue(), synchronizing host access if the scope uses the layer's private queue.
        [[nodiscard]] VkResult submit(const VkSubmitInfo& info, VkFence fence) const {
            const auto& present = detail::currentPresentQueue;
            const VkQueue selected = this->queue();
            if (present.mutex && present.queue == selected &&
                    present.device == *this->device && present.family == this->queueFamilyIdx) {
                const std::lock_guard lock(*present.mutex);
                return this->device_funcs.QueueSubmit(selected, 1, &info, fence);
            }
            return this->device_funcs.QueueSubmit(selected, 1, &info, fence);
        }
        /// get the queue family used by layer-owned command buffers
        [[nodiscard]] uint32_t queueFamilyIndex() const {
            return this->queueFamilyIdx;
        }
        [[nodiscard]] bool queueFamilySupports(
                const VkQueueFlags flags) const {
            return (this->queueFamilyFlags & flags) == flags;
        }
        /// whether the application device negotiated framegen-vulkan's external
        /// memory/semaphore interop required by frame generation
        [[nodiscard]] bool frameGenerationInteropEnabled() const {
            return this->frameGenerationInterop;
        }

        void enableSleet() { this->sleet = true; }
        [[nodiscard]] bool sleetEnabled() const { return this->sleet; }

        /// check if fp16 is supported
        /// @return true if fp16 is supported
        [[nodiscard]] bool supportsFP16() const { return this->fp16; }

        /// check if robust out-of-bounds image access is enabled
        /// @return true if VK_EXT_robustness2 robustImageAccess2 is enabled
        [[nodiscard]] bool supportsRobustImageAccess2() const {
            return this->robustImageAccess2;
        }

        /// whether a device created by this object enabled VK_KHR_calibrated_timestamps or
        /// VK_EXT_calibrated_timestamps; always false for an externally created device
        [[nodiscard]] bool supportsCalibratedTimestamps() const {
            return this->optionalDeviceFeatures.calibratedTimestamps != nullptr;
        }

        /// the enabled calibrated-timestamps extension name, or null when none is enabled
        [[nodiscard]] const char* calibratedTimestampsExtension() const {
            return this->optionalDeviceFeatures.calibratedTimestamps;
        }

        /// get instance-level function pointers
        /// @return the instance function pointers
        [[nodiscard]] const auto& fi() const { return this->instance_funcs; }
        /// get device-level function pointers
        /// @return the device function pointers
        [[nodiscard]] const auto& df() const { return this->device_funcs; }
        /// get optional setLoaderData function
        /// @return the setLoaderData function
        [[nodiscard]] const auto& loaderdatafunc() const { return this->setLoaderData; }
    private:
        ls::owned_ptr<VkInstance> instance;
        VulkanInstanceFuncs instance_funcs;

        VkPhysicalDevice phys_dev;
        uint32_t queueFamilyIdx;
        VkQueueFlags queueFamilyFlags{0};
        bool frameGenerationInterop{true};
        bool fp16;
        bool sleet{false};
        OptionalDeviceFeatures optionalDeviceFeatures{};
        bool robustImageAccess2;

        ls::owned_ptr<VkDevice> device;
        std::optional<PFN_vkSetDeviceLoaderData> setLoaderData;
        VulkanDeviceFuncs device_funcs;

        VkQueue computeQueue;

        ls::owned_ptr<VkCommandPool> cmdPool;
        ls::owned_ptr<VkPipelineCache> pipelineCache;
        std::optional<std::filesystem::path> cachefile;
    };
}
