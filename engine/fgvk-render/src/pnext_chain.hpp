/* SPDX-License-Identifier: GPL-3.0-or-later */

#pragma once

#include <array>
#include <cstddef>
#include <cstring>
#include <span>
#include <string_view>

#include <vulkan/vulkan_core.h>

namespace fgvk::layer {

    struct VulkanPNextHeader {
        VkStructureType sType{};
        const void* pNext{nullptr};
    };

    static_assert(
        sizeof(VulkanPNextHeader) == sizeof(VkBaseInStructure) &&
        offsetof(VulkanPNextHeader, sType) ==
            offsetof(VkBaseInStructure, sType) &&
        offsetof(VulkanPNextHeader, pNext) ==
            offsetof(VkBaseInStructure, pNext)
    );

    // Vulkan guarantees that every extensible structure starts with sType and
    // pNext, but C++ strict-aliasing rules do not make an arbitrary Vulkan
    // structure a VkBaseInStructure object. Copy the common ABI header into a
    // neutral representation so optimized builds can traverse caller-owned
    // chains without teaching the compiler that every node has one C++ type.
    [[nodiscard]] inline VulkanPNextHeader pNextHeader(
            const void* node) noexcept {
        VulkanPNextHeader header{};
        if (node) {
            const auto* bytes = static_cast<const std::byte*>(node);
            std::memcpy(
                &header.sType,
                bytes + offsetof(VulkanPNextHeader, sType),
                sizeof(header.sType)
            );
            std::memcpy(
                &header.pNext,
                bytes + offsetof(VulkanPNextHeader, pNext),
                sizeof(header.pNext)
            );
        }
        return header;
    }

    namespace detail {
        // Manual builds may use Vulkan headers older than EXT_present_timing
        // while the game's driver exposes it. Only this outer node is copied;
        // its per-swapchain timing array remains opaque and caller-owned.
        // ABI: https://docs.vulkan.org/refpages/latest/refpages/source/VkPresentTimingsInfoEXT.html
        inline constexpr auto presentTimingsInfoExtType =
            static_cast<VkStructureType>(1000208003);
        struct PresentTimingsInfoExtLayout {
            VkStructureType sType;
            const void* pNext;
            uint32_t swapchainCount;
            const void* pTimingInfos;
        };
#if defined(VK_EXT_present_timing)
        static_assert(presentTimingsInfoExtType ==
            VK_STRUCTURE_TYPE_PRESENT_TIMINGS_INFO_EXT);
        static_assert(sizeof(PresentTimingsInfoExtLayout) ==
            sizeof(VkPresentTimingsInfoEXT));
        static_assert(alignof(PresentTimingsInfoExtLayout) ==
            alignof(VkPresentTimingsInfoEXT));
        static_assert(offsetof(PresentTimingsInfoExtLayout, sType) ==
            offsetof(VkPresentTimingsInfoEXT, sType));
        static_assert(offsetof(PresentTimingsInfoExtLayout, pNext) ==
            offsetof(VkPresentTimingsInfoEXT, pNext));
        static_assert(offsetof(PresentTimingsInfoExtLayout, swapchainCount) ==
            offsetof(VkPresentTimingsInfoEXT, swapchainCount));
        static_assert(offsetof(PresentTimingsInfoExtLayout, pTimingInfos) ==
            offsetof(VkPresentTimingsInfoEXT, pTimingInfos));
#endif
    }

    /// Read application completion pacing without changing its feature chain.
    /// Both private-bridge feature negotiation and optional WSI timing use this
    /// contract before creating the device; extension names alone do not enable it.
    [[nodiscard]] inline bool requestsApplicationPresentWait(
            const void* chain) noexcept {
        while (chain) {
            VkBaseInStructure node{};
            std::memcpy(&node, chain, sizeof(node));
            if (node.sType == VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PRESENT_WAIT_FEATURES_KHR &&
                    static_cast<const VkPhysicalDevicePresentWaitFeaturesKHR*>(chain)
                        ->presentWait)
                return true;
#if defined(VK_KHR_present_wait2)
            if (node.sType == VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PRESENT_WAIT_2_FEATURES_KHR &&
                    static_cast<const VkPhysicalDevicePresentWait2FeaturesKHR*>(chain)
                        ->presentWait2)
                return true;
#endif
            chain = node.pNext;
        }
        return false;
    }

    /// True only when the device chain enables both present-ID and wait2
    /// features. Those features let framegen-vulkan tag real output and poll presentation
    /// feedback with timeout 0; either one alone is not enough.
    [[nodiscard]] inline bool enablesApplicationPresentId2Wait2(const void* chain) noexcept {
#if defined(VK_KHR_present_id2) && defined(VK_KHR_present_wait2)
        bool presentId2{};
        bool presentWait2{};
        while (chain) {
            VkBaseInStructure node{};
            std::memcpy(&node, chain, sizeof(node));
            if (node.sType == VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PRESENT_ID_2_FEATURES_KHR &&
                    static_cast<const VkPhysicalDevicePresentId2FeaturesKHR*>(chain)->presentId2)
                presentId2 = true;
            if (node.sType == VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PRESENT_WAIT_2_FEATURES_KHR &&
                    static_cast<const VkPhysicalDevicePresentWait2FeaturesKHR*>(chain)->presentWait2)
                presentWait2 = true;
            chain = node.pNext;
        }
        return presentId2 && presentWait2;
#else
        (void)chain;
        return false;
#endif
    }

    [[nodiscard]] inline bool hasPresentTiming(const void* chain) {
        while (chain) {
            VkBaseInStructure node{};
            std::memcpy(&node, chain, sizeof(node));
            if (node.sType == VK_STRUCTURE_TYPE_PRESENT_TIMES_INFO_GOOGLE ||
                    node.sType == detail::presentTimingsInfoExtType)
                return true;
            chain = node.pNext;
        }
        return false;
    }

    /// A generated output inherits only a persistent swapchain mode override.
    /// IDs, fences, timing targets and other caller frame metadata belong to
    /// the final real image. Borrow only its immutable mode array; detach the
    /// copied node from the rest of the caller's chain.
    class GeneratedPresentPNextChain {
    public:
        explicit GeneratedPresentPNextChain(const void* original) {
            while (original) {
                // Vulkan structs share an ABI prefix, not a C++ base class.
                // Inspect the ABI bytes and keep the next pointer untyped,
                // avoiding aliases between unrelated Vulkan structure types.
                VkStructureType type{};
                std::memcpy(&type, original, sizeof(type));
                if (type != VK_STRUCTURE_TYPE_SWAPCHAIN_PRESENT_MODE_INFO_EXT) {
                    const void* next{};
                    std::memcpy(&next, static_cast<const std::byte*>(original) +
                        offsetof(VkBaseInStructure, pNext), sizeof(next));
                    original = next;
                    continue;
                }
                VkSwapchainPresentModeInfoEXT modes{};
                std::memcpy(&modes, original, sizeof(modes));
                if (modes.swapchainCount == 1 && modes.pPresentModes) {
                    this->mode = modes;
                    this->mode.pNext = nullptr;
                    this->hasMode = true;
                }
                break;
            }
        }
        [[nodiscard]] const void* head() const { return this->hasMode ? &this->mode : nullptr; }
    private:
        VkSwapchainPresentModeInfoEXT mode{};
        bool hasMode{};
    };

    /// The view formats of the first VkImageFormatListCreateInfo in a chain, with
    /// other structure types before it skipped. The span points into caller-owned
    /// memory. It is empty when the chain has no list or the list has no formats.
    [[nodiscard]] inline std::span<const VkFormat> imageFormatListOf(
            const void* chain) noexcept {
        for (const auto* node = static_cast<const VkBaseInStructure*>(chain); node;
                node = node->pNext) {
            if (node->sType != VK_STRUCTURE_TYPE_IMAGE_FORMAT_LIST_CREATE_INFO)
                continue;
            const auto* list = reinterpret_cast<const VkImageFormatListCreateInfo*>(node);
            if (!list->pViewFormats || list->viewFormatCount == 0)
                return {};
            return {list->pViewFormats, list->viewFormatCount};
        }
        return {};
    }

    /// Optional Renderer timing must never share a consuming feedback queue
    /// or present-ID namespace with the application.
    [[nodiscard]] inline bool applicationOwnsPresentationTiming(
            const VkDeviceCreateInfo& info, const bool includePresentIds = false) {
        if (requestsApplicationPresentWait(info.pNext))
            return true;
        for (uint32_t i = 0; i < info.enabledExtensionCount; ++i) {
            const std::string_view name(info.ppEnabledExtensionNames[i]);
            if (name == "VK_GOOGLE_display_timing" || name == "VK_EXT_present_timing" ||
                    (includePresentIds && (name == "VK_KHR_present_id2" ||
                        name == "VK_KHR_present_id")))
                return true;
        }
        return false;
    }

    /// Build a lower-facing VkSwapchainCreateInfoKHR pNext chain without
    /// modifying any caller-owned input node. Lower WSI layers commonly put the
    /// maintenance1 present-mode node at the head, but a legal caller may put
    /// known swapchain-create structures before it in immutable storage. Copy
    /// that prefix and share the untouched suffix. An unknown prefix fails
    /// closed because copying only VkBaseInStructure would truncate it.
    class FilteredSwapchainCreatePNextChain {
    public:
        FilteredSwapchainCreatePNextChain(const void* original,
                const VkStructureType target, const bool enabled = true) :
                filteredHead(original) {
            if (!enabled)
                return;

            const VkBaseInStructure* removed = nullptr;
            for (auto* node = reinterpret_cast<const VkBaseInStructure*>(
                    original); node; node = node->pNext) {
                if (node->sType == target) {
                    removed = node;
                    break;
                }
            }
            if (!removed)
                return;

            for (auto* node = reinterpret_cast<const VkBaseInStructure*>(
                    original); node != removed; node = node->pNext) {
                const size_t byteSize = swapchainCreateStructureSize(
                    node->sType
                );
                if (byteSize == 0 ||
                        this->ownedNodeCount == maximumOwnedNodes) {
                    this->validChain = false;
                    this->unsupportedType = node->sType;
                    this->filteredHead = original;
                    this->ownedNodeCount = 0;
                    return;
                }
                std::memcpy(
                    this->ownedNodes.at(this->ownedNodeCount).data(),
                    node, byteSize
                );
                this->ownedNodeCount++;
            }

            const void* next = removed->pNext;
            for (size_t index = this->ownedNodeCount; index > 0; --index) {
                auto* base = reinterpret_cast<VkBaseOutStructure*>(
                    this->ownedNodes.at(index - 1).data()
                );
                base->pNext = const_cast<VkBaseOutStructure*>(
                    reinterpret_cast<const VkBaseOutStructure*>(next)
                );
                next = base;
            }
            this->filteredHead = next;
        }

        [[nodiscard]] bool valid() const {
            return this->validChain;
        }
        [[nodiscard]] const void* head() const {
            return this->filteredHead;
        }
        [[nodiscard]] VkStructureType unsupportedStructureType() const {
            return this->unsupportedType;
        }

    private:
        static constexpr size_t maximumOwnedNodes = 16;
        static constexpr size_t maximumNodeBytes = 128;

        struct alignas(std::max_align_t) NodeStorage {
            [[nodiscard]] void* data() { return this->bytes.data(); }
            std::array<std::byte, maximumNodeBytes> bytes;
        };

        static_assert(sizeof(VkDeviceGroupSwapchainCreateInfoKHR) <=
            maximumNodeBytes);
        static_assert(sizeof(VkImageFormatListCreateInfo) <= maximumNodeBytes);
        static_assert(sizeof(VkImageSwapchainCreateInfoKHR) <= maximumNodeBytes);
        static_assert(sizeof(VkSwapchainCounterCreateInfoEXT) <=
            maximumNodeBytes);
        static_assert(sizeof(VkSwapchainDisplayNativeHdrCreateInfoAMD) <=
            maximumNodeBytes);
        static_assert(sizeof(VkImageCompressionControlEXT) <= maximumNodeBytes);
#if defined(VK_KHR_swapchain_maintenance1)
        static_assert(sizeof(VkSwapchainPresentScalingCreateInfoKHR) <=
            maximumNodeBytes);
#elif defined(VK_EXT_swapchain_maintenance1)
        static_assert(sizeof(VkSwapchainPresentScalingCreateInfoEXT) <=
            maximumNodeBytes);
#endif
#if defined(VK_NV_present_barrier)
        static_assert(sizeof(VkSwapchainPresentBarrierCreateInfoNV) <=
            maximumNodeBytes);
#endif
#if defined(VK_NV_low_latency2)
        static_assert(sizeof(VkSwapchainLatencyCreateInfoNV) <=
            maximumNodeBytes);
#endif

        [[nodiscard]] static size_t swapchainCreateStructureSize(
                const VkStructureType type) noexcept {
            switch (type) {
                case VK_STRUCTURE_TYPE_DEVICE_GROUP_SWAPCHAIN_CREATE_INFO_KHR:
                    return sizeof(VkDeviceGroupSwapchainCreateInfoKHR);
                case VK_STRUCTURE_TYPE_IMAGE_FORMAT_LIST_CREATE_INFO:
                    return sizeof(VkImageFormatListCreateInfo);
                case VK_STRUCTURE_TYPE_IMAGE_SWAPCHAIN_CREATE_INFO_KHR:
                    return sizeof(VkImageSwapchainCreateInfoKHR);
                case VK_STRUCTURE_TYPE_SWAPCHAIN_COUNTER_CREATE_INFO_EXT:
                    return sizeof(VkSwapchainCounterCreateInfoEXT);
                case VK_STRUCTURE_TYPE_SWAPCHAIN_DISPLAY_NATIVE_HDR_CREATE_INFO_AMD:
                    return sizeof(VkSwapchainDisplayNativeHdrCreateInfoAMD);
                case VK_STRUCTURE_TYPE_IMAGE_COMPRESSION_CONTROL_EXT:
                    return sizeof(VkImageCompressionControlEXT);
#if defined(VK_KHR_swapchain_maintenance1)
                case VK_STRUCTURE_TYPE_SWAPCHAIN_PRESENT_SCALING_CREATE_INFO_KHR:
                    return sizeof(VkSwapchainPresentScalingCreateInfoKHR);
#elif defined(VK_EXT_swapchain_maintenance1)
                case VK_STRUCTURE_TYPE_SWAPCHAIN_PRESENT_SCALING_CREATE_INFO_EXT:
                    return sizeof(VkSwapchainPresentScalingCreateInfoEXT);
#endif
#if defined(VK_NV_present_barrier)
                case VK_STRUCTURE_TYPE_SWAPCHAIN_PRESENT_BARRIER_CREATE_INFO_NV:
                    return sizeof(VkSwapchainPresentBarrierCreateInfoNV);
#endif
#if defined(VK_NV_low_latency2)
                case VK_STRUCTURE_TYPE_SWAPCHAIN_LATENCY_CREATE_INFO_NV:
                    return sizeof(VkSwapchainLatencyCreateInfoNV);
#endif
                default:
                    return 0;
            }
        }

        const void* filteredHead{nullptr};
        bool validChain{true};
        VkStructureType unsupportedType{VK_STRUCTURE_TYPE_MAX_ENUM};
        size_t ownedNodeCount{0};
        std::array<NodeStorage, maximumOwnedNodes> ownedNodes;
    };

    /// Build a lower-facing VkPresentInfoKHR pNext chain without modifying
    /// any caller-owned input node. Only the prefix through the final removed
    /// node needs to be copied; the untouched suffix remains shared and
    /// immutable. An unknown prefix node fails closed because its full size is
    /// unknowable and copying only VkBaseInStructure would truncate it.
    class FilteredPresentPNextChain {
    public:
        // GP1: removePresentIds also drops every VkPresentIdKHR and VkPresentId2KHR node, so the
        // on-screen gate can put its own lower ID node in their place.
        FilteredPresentPNextChain(const void* original,
                const bool removePresentMode, const bool removePresentIds = false) :
                filteredHead(original) {
            if (!removePresentMode && !removePresentIds)
                return;

            const auto selectedForRemoval = [=](
                    const VkStructureType type) {
                if (removePresentMode && type == VK_STRUCTURE_TYPE_SWAPCHAIN_PRESENT_MODE_INFO_EXT)
                    return true;
                if (!removePresentIds)
                    return false;
                if (type == VK_STRUCTURE_TYPE_PRESENT_ID_KHR)
                    return true;
#if defined(VK_KHR_present_id2)
                if (type == VK_STRUCTURE_TYPE_PRESENT_ID_2_KHR)
                    return true;
#endif
                return false;
            };

            const VkBaseInStructure* finalRemoved = nullptr;
            for (auto* node = reinterpret_cast<const VkBaseInStructure*>(
                    original); node; node = node->pNext) {
                if (selectedForRemoval(node->sType))
                    finalRemoved = node;
            }
            if (!finalRemoved)
                return;

            for (auto* node = reinterpret_cast<const VkBaseInStructure*>(
                    original); node; node = node->pNext) {
                if (!selectedForRemoval(node->sType)) {
                    const size_t byteSize = presentStructureSize(node->sType);
                    if (byteSize == 0 ||
                            this->ownedNodeCount == maximumOwnedNodes) {
                        this->validChain = false;
                        this->unsupportedType = node->sType;
                        this->filteredHead = original;
                        this->ownedNodeCount = 0;
                        return;
                    }
                    std::memcpy(
                        this->ownedNodes.at(this->ownedNodeCount).data(),
                        node, byteSize
                    );
                    this->ownedNodeCount++;
                }
                if (node == finalRemoved) {
                    this->filteredHead = node->pNext;
                    break;
                }
            }

            const void* next = this->filteredHead;
            for (size_t index = this->ownedNodeCount; index > 0; --index) {
                auto* base = reinterpret_cast<VkBaseOutStructure*>(
                    this->ownedNodes.at(index - 1).data()
                );
                base->pNext = const_cast<VkBaseOutStructure*>(
                    reinterpret_cast<const VkBaseOutStructure*>(next)
                );
                next = base;
            }
            this->filteredHead = next;
        }

        [[nodiscard]] bool valid() const {
            return this->validChain;
        }
        [[nodiscard]] const void* head() const {
            return this->filteredHead;
        }
        [[nodiscard]] VkStructureType unsupportedStructureType() const {
            return this->unsupportedType;
        }

    private:
        static constexpr size_t maximumOwnedNodes = 16;
        static constexpr size_t maximumNodeBytes = 128;

        struct alignas(std::max_align_t) NodeStorage {
            [[nodiscard]] void* data() { return this->bytes.data(); }
            std::array<std::byte, maximumNodeBytes> bytes;
        };

        static_assert(sizeof(VkDeviceGroupPresentInfoKHR) <= maximumNodeBytes);
        static_assert(sizeof(VkDisplayPresentInfoKHR) <= maximumNodeBytes);
        static_assert(sizeof(VkPresentIdKHR) <= maximumNodeBytes);
        static_assert(sizeof(VkPresentRegionsKHR) <= maximumNodeBytes);
        static_assert(sizeof(VkPresentTimesInfoGOOGLE) <= maximumNodeBytes);
        static_assert(sizeof(detail::PresentTimingsInfoExtLayout) <=
            maximumNodeBytes);
        static_assert(sizeof(VkSwapchainPresentFenceInfoEXT) <= maximumNodeBytes);
        static_assert(sizeof(VkSwapchainPresentModeInfoEXT) <= maximumNodeBytes);
#if defined(VK_EXT_frame_boundary)
        static_assert(sizeof(VkFrameBoundaryEXT) <= maximumNodeBytes);
#endif
#if defined(VK_KHR_present_id2)
        static_assert(sizeof(VkPresentId2KHR) <= maximumNodeBytes);
#endif
#if defined(VK_ENABLE_BETA_EXTENSIONS) && \
    defined(VK_NV_present_metering)
        static_assert(sizeof(VkSetPresentConfigNV) <= maximumNodeBytes);
#endif
#if defined(VK_ARM_tensors)
        static_assert(sizeof(VkFrameBoundaryTensorsARM) <= maximumNodeBytes);
#endif
#if defined(VK_USE_PLATFORM_GGP)
        static_assert(sizeof(VkPresentFrameTokenGGP) <= maximumNodeBytes);
#endif

        [[nodiscard]] static size_t presentStructureSize(
                const VkStructureType type) noexcept {
            if (type == detail::presentTimingsInfoExtType)
                return sizeof(detail::PresentTimingsInfoExtLayout);
            switch (type) {
                case VK_STRUCTURE_TYPE_DEVICE_GROUP_PRESENT_INFO_KHR:
                    return sizeof(VkDeviceGroupPresentInfoKHR);
                case VK_STRUCTURE_TYPE_DISPLAY_PRESENT_INFO_KHR:
                    return sizeof(VkDisplayPresentInfoKHR);
                case VK_STRUCTURE_TYPE_PRESENT_ID_KHR:
                    return sizeof(VkPresentIdKHR);
                case VK_STRUCTURE_TYPE_PRESENT_REGIONS_KHR:
                    return sizeof(VkPresentRegionsKHR);
                case VK_STRUCTURE_TYPE_PRESENT_TIMES_INFO_GOOGLE:
                    return sizeof(VkPresentTimesInfoGOOGLE);
                case VK_STRUCTURE_TYPE_SWAPCHAIN_PRESENT_FENCE_INFO_EXT:
                    return sizeof(VkSwapchainPresentFenceInfoEXT);
                case VK_STRUCTURE_TYPE_SWAPCHAIN_PRESENT_MODE_INFO_EXT:
                    return sizeof(VkSwapchainPresentModeInfoEXT);
#if defined(VK_EXT_frame_boundary)
                case VK_STRUCTURE_TYPE_FRAME_BOUNDARY_EXT:
                    return sizeof(VkFrameBoundaryEXT);
#endif
#if defined(VK_KHR_present_id2)
                case VK_STRUCTURE_TYPE_PRESENT_ID_2_KHR:
                    return sizeof(VkPresentId2KHR);
#endif
#if defined(VK_ENABLE_BETA_EXTENSIONS) && \
    defined(VK_NV_present_metering)
                case VK_STRUCTURE_TYPE_SET_PRESENT_CONFIG_NV:
                    return sizeof(VkSetPresentConfigNV);
#endif
#if defined(VK_ARM_tensors)
                case VK_STRUCTURE_TYPE_FRAME_BOUNDARY_TENSORS_ARM:
                    return sizeof(VkFrameBoundaryTensorsARM);
#endif
#if defined(VK_USE_PLATFORM_GGP)
                case VK_STRUCTURE_TYPE_PRESENT_FRAME_TOKEN_GGP:
                    return sizeof(VkPresentFrameTokenGGP);
#endif
                default:
                    return 0;
            }
        }

        const void* filteredHead{nullptr};
        bool validChain{true};
        VkStructureType unsupportedType{VK_STRUCTURE_TYPE_MAX_ENUM};
        size_t ownedNodeCount{0};
        std::array<NodeStorage, maximumOwnedNodes> ownedNodes;
    };

}
