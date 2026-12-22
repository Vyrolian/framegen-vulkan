/* SPDX-License-Identifier: GPL-3.0-or-later */
#include "entry/state.hpp"
#include "dma_output.hpp"
#include "fgvk-common/helpers/errors.hpp"
#include "fgvk-common/vulkan/device_features.hpp"
#include "layer_role.hpp"
#include "pnext_chain.hpp"
#include "present_diagnostics.hpp"
#include "swapchain/create_policy.hpp"
#include "swapchain/present_layout.hpp"
#include "swapchain/present_marker.hpp"
#include "swapchain/queue_start_probes.hpp"
#include "swapchain/reflex_out_of_band.hpp"
#include "swapchain/release_gate.hpp"
#include "swapchain/retirement.hpp"
#include "swapchain/submit_tag_tracker.hpp"

#include <algorithm>
#include <array>
#include <dlfcn.h>
#include <iostream>
#include <link.h>
#include <span>
#include <sstream>
#include <string_view>
#include <type_traits>
#include <vulkan/vk_layer.h>

#if VK_HEADER_VERSION >= 365
#include "device_create_sizes.hpp"
#endif

namespace fgvk::layer::entry {
    vk::VulkanDeviceFuncs dmaDispatch(vk::VulkanDeviceFuncs table, bool enabled) {
        if (!enabled) return table;
        table.AcquireNextImageKHR = [](VkDevice dev, VkSwapchainKHR sc, uint64_t timeout,
                VkSemaphore sem, VkFence fence, uint32_t* index) {
            if (auto result = dma::acquire(sc, timeout, sem, fence, index)) return *result;
            return reinterpret_cast<PFN_vkAcquireNextImageKHR>(instance_info->funcs.GetDeviceProcAddr(
                dev,"vkAcquireNextImageKHR"))(dev,sc,timeout,sem,fence,index);
        };
        table.DestroySwapchainKHR = [](VkDevice dev, VkSwapchainKHR sc, const VkAllocationCallbacks* alloc) {
            dma::retire(sc);
            reinterpret_cast<PFN_vkDestroySwapchainKHR>(instance_info->funcs.GetDeviceProcAddr(
                dev,"vkDestroySwapchainKHR"))(dev,sc,alloc);
        };
        return table;
    }

    std::optional<uint32_t> selectLayerQueueFamily(
            const VkPhysicalDevice physicalDevice,
            const VkDeviceCreateInfo& createInfo) {
        uint32_t familyCount{};
        instance_info->funcs.GetPhysicalDeviceQueueFamilyProperties(
            physicalDevice, &familyCount, nullptr
        );
        std::vector<VkQueueFamilyProperties> families(familyCount);
        instance_info->funcs.GetPhysicalDeviceQueueFamilyProperties(
            physicalDevice, &familyCount, families.data()
        );
        const VkQueueFlags required = VK_QUEUE_GRAPHICS_BIT;
        for (uint32_t i = 0; i < createInfo.queueCreateInfoCount; ++i) {
            const auto& requested = createInfo.pQueueCreateInfos[i];
            if (requested.queueCount == 0 || requested.flags != 0 ||
                    requested.queueFamilyIndex >= familyCount) {
                continue;
            }
            if ((families.at(requested.queueFamilyIndex).queueFlags &
                    required) == required) {
                return requested.queueFamilyIndex;
            }
        }
        return std::nullopt;
    }

    std::optional<const char*> supportedSwapchainMaintenance1Extension(
            const VkPhysicalDevice physicalDevice,
            const bool presentationResourcesProvisioned) {
        if (!presentationResourcesProvisioned ||
                !instance_info->funcs.GetPhysicalDeviceFeatures2) {
            return std::nullopt;
        }

        uint32_t extensionCount{};
        auto result = instance_info->funcs.EnumerateDeviceExtensionProperties(
            physicalDevice, nullptr, &extensionCount, nullptr
        );
        if (result != VK_SUCCESS)
            return std::nullopt;
        std::vector<VkExtensionProperties> extensions(extensionCount);
        result = instance_info->funcs.EnumerateDeviceExtensionProperties(
            physicalDevice, nullptr, &extensionCount, extensions.data()
        );
        if (result != VK_SUCCESS)
            return std::nullopt;

        const auto hasExtension = [&](const char* const name) {
            return std::ranges::any_of(
                extensions,
                [name](const VkExtensionProperties& extension) {
                    return std::strcmp(extension.extensionName, name) == 0;
                }
            );
        };
        const bool hasKhr = hasExtension(
            khrSwapchainMaintenance1ExtensionName
        ) && instance_info->surfaceMaintenance1.khr;
        const bool hasExt = hasExtension(
            VK_EXT_SWAPCHAIN_MAINTENANCE_1_EXTENSION_NAME
        ) && instance_info->surfaceMaintenance1.ext;
        if (!hasKhr && !hasExt)
            return std::nullopt;

        VkPhysicalDeviceSwapchainMaintenance1FeaturesEXT maintenance1{
            .sType =
                VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_SWAPCHAIN_MAINTENANCE_1_FEATURES_EXT,
        };
        VkPhysicalDeviceFeatures2 features{
            .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_FEATURES_2,
            .pNext = &maintenance1,
        };
        instance_info->funcs.GetPhysicalDeviceFeatures2(
            physicalDevice, &features
        );
        const char* const selected = selectSwapchainMaintenance1Extension(
            hasKhr, hasExt, maintenance1.swapchainMaintenance1 == VK_TRUE
        );
        if (!selected)
            return std::nullopt;
        return selected;
    }

    // create device
    std::vector<VkExtensionProperties> lowerDeviceExtensions(VkPhysicalDevice physicalDevice) {
        for (unsigned attempt = 0; attempt < 3; ++attempt) {
            uint32_t count{};
            auto result = instance_info->funcs.EnumerateDeviceExtensionProperties(
                physicalDevice, nullptr, &count, nullptr);
            if (result != VK_SUCCESS || count > 4096)
                throw ls::vulkan_error(result == VK_SUCCESS ? VK_ERROR_INITIALIZATION_FAILED : result,
                    "device extension enumeration failed");
            std::vector<VkExtensionProperties> extensions(count);
            result = instance_info->funcs.EnumerateDeviceExtensionProperties(
                physicalDevice, nullptr, &count, extensions.data());
            if (result == VK_SUCCESS && count <= extensions.size()) {
                extensions.resize(count);
                return extensions;
            }
            if (result != VK_INCOMPLETE)
                throw ls::vulkan_error(result, "device extension enumeration failed");
        }
        throw ls::vulkan_error(VK_INCOMPLETE, "device extensions changed during enumeration");
    }

#if VK_HEADER_VERSION >= 365
    struct SleetRequest {
        VkPhysicalDeviceCooperativeMatrixFeaturesKHR matrices{
            .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_COOPERATIVE_MATRIX_FEATURES_KHR,
            .cooperativeMatrix = VK_TRUE,
        };
        VkPhysicalDeviceVulkanMemoryModelFeatures memory{
            .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_VULKAN_MEMORY_MODEL_FEATURES,
            .vulkanMemoryModel = VK_TRUE,
            .vulkanMemoryModelDeviceScope = VK_TRUE,
        };
        std::vector<const char*> names;
        struct alignas(std::max_align_t) Storage {
            std::array<std::byte, 512> bytes;
        };
        std::vector<Storage> prefix;

        // Copy only through the last disabled bit we need to enable.
        // Leave the application chain intact if a prefix size is unknown.
        bool requestFeatures(VkDeviceCreateInfo& ci) {
            bool hasMemory = false, hasMatrices = false;
            const auto* start = static_cast<const VkBaseInStructure*>(ci.pNext);
            size_t count = 0, depth = 0;
            for (auto* n = start; n; n = n->pNext) {
                ++depth;
                if (n->sType == matrices.sType) {
                    hasMatrices = true;
                    if (!reinterpret_cast<const VkPhysicalDeviceCooperativeMatrixFeaturesKHR*>(n)
                             ->cooperativeMatrix)
                        count = depth;
                } else if (n->sType == memory.sType) {
                    hasMemory = true;
                    const auto* features = reinterpret_cast<const VkPhysicalDeviceVulkanMemoryModelFeatures*>(n);
                    if (!features->vulkanMemoryModel || !features->vulkanMemoryModelDeviceScope)
                        count = depth;
                } else if (n->sType == VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_VULKAN_1_2_FEATURES) {
                    hasMemory = true;
                    const auto* features = reinterpret_cast<const VkPhysicalDeviceVulkan12Features*>(n);
                    if (!features->vulkanMemoryModel || !features->vulkanMemoryModelDeviceScope)
                        count = depth;
                }
            }
            prefix.resize(count);
            auto* src = start;
            for (size_t i = 0; i < count; ++i, src = src->pNext) {
                const auto bytes = deviceCreateStructureSize(src->sType);
                if (!bytes || bytes > sizeof(Storage)) {
                    std::clog << "framegen-vulkan: Sleet unsupported feature prefix " << src->sType << '\n';
                    return false;
                }
                std::memcpy(prefix[i].bytes.data(), src, bytes);
                auto* node = reinterpret_cast<VkBaseOutStructure*>(prefix[i].bytes.data());
                if (i + 1 < count)
                    node->pNext = reinterpret_cast<VkBaseOutStructure*>(prefix[i + 1].bytes.data());
                if (node->sType == memory.sType) {
                    auto* features = reinterpret_cast<VkPhysicalDeviceVulkanMemoryModelFeatures*>(node);
                    features->vulkanMemoryModel = VK_TRUE;
                    features->vulkanMemoryModelDeviceScope = VK_TRUE;
                }
                if (node->sType == VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_VULKAN_1_2_FEATURES) {
                    auto* features = reinterpret_cast<VkPhysicalDeviceVulkan12Features*>(node);
                    features->vulkanMemoryModel = VK_TRUE;
                    features->vulkanMemoryModelDeviceScope = VK_TRUE;
                }
                if (node->sType == matrices.sType)
                    reinterpret_cast<VkPhysicalDeviceCooperativeMatrixFeaturesKHR*>(node)->cooperativeMatrix =
                        VK_TRUE;
            }
            if (count)
                ci.pNext = prefix.front().bytes.data();
            if (!hasMemory) {
                memory.pNext = const_cast<void*>(ci.pNext);
                ci.pNext = &memory;
            }
            if (!hasMatrices) {
                matrices.pNext = const_cast<void*>(ci.pNext);
                ci.pNext = &matrices;
            }
            return true;
        }

        bool apply(VkInstance owner, VkPhysicalDevice phys, VkDeviceCreateInfo& ci, bool half) {
            const auto& fi = instance_info->funcs;
            if (!fi.GetPhysicalDeviceProperties2 || !fi.GetPhysicalDeviceFeatures2)
                return false;
            VkPhysicalDeviceSubgroupProperties group{
                .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_SUBGROUP_PROPERTIES};
            VkPhysicalDeviceProperties2 props{.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PROPERTIES_2,
                                              .pNext = &group};
            fi.GetPhysicalDeviceProperties2(phys, &props);
            constexpr VkSubgroupFeatureFlags required =
                VK_SUBGROUP_FEATURE_BASIC_BIT | VK_SUBGROUP_FEATURE_SHUFFLE_BIT |
                VK_SUBGROUP_FEATURE_SHUFFLE_RELATIVE_BIT | VK_SUBGROUP_FEATURE_ARITHMETIC_BIT;
            if (props.properties.vendorID != 0x10de || group.subgroupSize != 32 ||
                props.properties.apiVersion < VK_API_VERSION_1_3 ||
                !(group.supportedStages & VK_SHADER_STAGE_COMPUTE_BIT) ||
                (group.supportedOperations & required) != required)
                return false;
            if (!half)
                return true;
            if (!vk::shaderFloat16Enabled(ci.pNext))
                return false;
            const auto extensions = lowerDeviceExtensions(phys);
            if (!std::ranges::any_of(extensions, [](const auto& ext) {
                    return std::strcmp(ext.extensionName, VK_KHR_COOPERATIVE_MATRIX_EXTENSION_NAME) == 0;
                }))
                return false;
            VkPhysicalDeviceCooperativeMatrixPropertiesKHR support{
                .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_COOPERATIVE_MATRIX_PROPERTIES_KHR};
            props.pNext = &support;
            fi.GetPhysicalDeviceProperties2(phys, &props);
            if (!(support.cooperativeMatrixSupportedStages & VK_SHADER_STAGE_COMPUTE_BIT))
                return false;
            VkPhysicalDeviceVulkanMemoryModelFeatures mm{.sType = memory.sType};
            VkPhysicalDeviceCooperativeMatrixFeaturesKHR coop{.sType = matrices.sType, .pNext = &mm};
            VkPhysicalDeviceFeatures2 features{.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_FEATURES_2,
                                               .pNext = &coop};
            fi.GetPhysicalDeviceFeatures2(phys, &features);
            if (!mm.vulkanMemoryModel || !mm.vulkanMemoryModelDeviceScope || !coop.cooperativeMatrix)
                return false;
            const auto enumerate = reinterpret_cast<PFN_vkGetPhysicalDeviceCooperativeMatrixPropertiesKHR>(
                layer_info->GetInstanceProcAddr(owner, "vkGetPhysicalDeviceCooperativeMatrixPropertiesKHR"));
            uint32_t count = 0;
            if (!enumerate || enumerate(phys, &count, nullptr) != VK_SUCCESS || !count || count > 4096)
                return false;
            std::vector<VkCooperativeMatrixPropertiesKHR> shapes(count);
            for (auto& s : shapes)
                s.sType = VK_STRUCTURE_TYPE_COOPERATIVE_MATRIX_PROPERTIES_KHR;
            if (enumerate(phys, &count, shapes.data()) != VK_SUCCESS)
                return false;
            if (!std::ranges::any_of(shapes, [](const auto& s) {
                    return s.MSize == 16 && s.NSize == 16 && s.KSize == 16 && !s.saturatingAccumulation &&
                           s.scope == VK_SCOPE_SUBGROUP_KHR && s.AType == VK_COMPONENT_TYPE_FLOAT16_KHR &&
                           s.BType == VK_COMPONENT_TYPE_FLOAT16_KHR &&
                           s.CType == VK_COMPONENT_TYPE_FLOAT16_KHR &&
                           s.ResultType == VK_COMPONENT_TYPE_FLOAT16_KHR;
                }))
                return false;
            if (!requestFeatures(ci)) {
                std::clog << "framegen-vulkan: Sleet unavailable, cannot extend device features\n";
                return false;
            }
            for (uint32_t i = 0; i < ci.enabledExtensionCount; ++i)
                names.push_back(ci.ppEnabledExtensionNames[i]);
            if (!std::ranges::any_of(names, [](const char* n) {
                    return std::strcmp(n, VK_KHR_COOPERATIVE_MATRIX_EXTENSION_NAME) == 0;
                }))
                names.push_back(VK_KHR_COOPERATIVE_MATRIX_EXTENSION_NAME);
            ci.ppEnabledExtensionNames = names.data();
            ci.enabledExtensionCount = static_cast<uint32_t>(names.size());
            std::clog << "framegen-vulkan: Sleet cooperative matrices enabled, copied feature nodes="
                      << prefix.size() << '\n';
            return true;
        }
    };
#endif

    constexpr std::array dmaNames{
        "VK_EXT_external_memory_dma_buf", "VK_EXT_image_drm_format_modifier",
        "VK_EXT_queue_family_foreign", "VK_KHR_external_memory_fd",
        "VK_KHR_external_semaphore_fd", "VK_KHR_external_fence_fd", "VK_EXT_physical_device_drm"};

    // The requests own the priorities and queue arrays referenced by VkDeviceCreateInfo.
    // Keep them at a stable address until the driver has consumed the create request.
    struct DeviceQueues {
        std::optional<uint32_t> graphicsFamily;
        std::optional<uint32_t> outputFamilyIndex;
        std::optional<uint32_t> workerIndex;
        std::optional<uint32_t> spareIndex;
        bool dmaCapable{};
        std::optional<PrivatePresentQueueRequest> graphics;
        std::optional<PrivatePresentQueueRequest> worker;
        std::array<float, 2> extraPriorities{1.f, 1.f};
        std::vector<VkDeviceQueueCreateInfo> extraQueues;

        DeviceQueues(const DeviceQueues&) = delete;
        DeviceQueues& operator=(const DeviceQueues&) = delete;

        DeviceQueues(VkPhysicalDevice physdev, const VkDeviceCreateInfo* info,
                bool presentationDevice, bool frameGenerationInteropEnabled) {
            graphicsFamily = presentationDevice
                ? selectLayerQueueFamily(physdev, *info)
                : std::nullopt;
            uint32_t privateFamilyCount{};
            instance_info->funcs.GetPhysicalDeviceQueueFamilyProperties(physdev, &privateFamilyCount, nullptr);
            std::vector<VkQueueFamilyProperties> privateFamilies(privateFamilyCount);
            instance_info->funcs.GetPhysicalDeviceQueueFamilyProperties(physdev, &privateFamilyCount, privateFamilies.data());
            graphics.emplace(*info, privateFamilies,
                frameGenerationInteropEnabled ? graphicsFamily : std::nullopt);
            auto graphicsInfo = *info;
            graphics->apply(graphicsInfo);
            bool amdOutput = false;
            const bool gamescope = layer_info->root.gamescopeSession();
            const bool requestOutputQueue = gamescope
                ? layer_info->root.workerOutputRequested() && computePresentEnabled()
                : computePresentEnabled() || dma::enabled();
            if (frameGenerationInteropEnabled && requestOutputQueue && graphicsFamily &&
                    *graphicsFamily < privateFamilies.size() &&
                    privateFamilies[*graphicsFamily].timestampValidBits == 64 &&
                    instance_info->funcs.GetPhysicalDeviceProperties2) {
                VkPhysicalDeviceProperties2 properties{.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PROPERTIES_2};
                instance_info->funcs.GetPhysicalDeviceProperties2(physdev, &properties);
                const auto vendor = properties.properties.vendorID;
                amdOutput = vendor == 0x1002 && computePresentEnabled();
                if (vendor == 0x10de || amdOutput)
                    outputFamilyIndex = outputFamily(privateFamilies, *info);
                if (outputFamilyIndex && !gamescope && dma::enabled() && vendor == 0x10de && graphicsFamily == 0 && outputFamilyIndex == 2) {
                    const auto available = lowerDeviceExtensions(physdev);
                    dmaCapable = std::ranges::all_of(dmaNames, [&](const char* name) {
                        return std::ranges::any_of(available, [&](const auto& extension) {
                            return std::strcmp(extension.extensionName, name) == 0;
                        });
                    });
                }
            }
            worker.emplace(graphicsInfo, privateFamilies, outputFamilyIndex, true);
            workerIndex = worker->index;
            spareIndex = worker->spare;
            if (outputFamilyIndex && !workerIndex) {
                const std::span existing{graphicsInfo.pQueueCreateInfos, graphicsInfo.queueCreateInfoCount};
                if (std::ranges::none_of(existing, [&](const auto& q) { return q.queueFamilyIndex == *outputFamilyIndex; })) {
                    extraQueues.assign(existing.begin(), existing.end());
                    const uint32_t count = amdOutput ? 1u : std::min(2u, privateFamilies[*outputFamilyIndex].queueCount);
                    extraQueues.push_back(VkDeviceQueueCreateInfo{
                        .sType = VK_STRUCTURE_TYPE_DEVICE_QUEUE_CREATE_INFO,
                        .queueFamilyIndex = *outputFamilyIndex,
                        .queueCount = count,
                        .pQueuePriorities = extraPriorities.data(),
                    });
                    workerIndex = count - 1;
                    if (count == 2) spareIndex = 0;
                }
            }
        }

        void apply(VkDeviceCreateInfo& newInfo) const {
            graphics->apply(newInfo);
            worker->apply(newInfo);
            if (!extraQueues.empty()) {
                newInfo.pQueueCreateInfos = extraQueues.data();
                newInfo.queueCreateInfoCount = static_cast<uint32_t>(extraQueues.size());
            }
        }
    };

    // Preserve the application's extension order and append each missing extension once.
    void addDeviceExtension(VkDeviceCreateInfo& info, std::vector<const char*>& names, const char* name) {
        if (names.empty())
            for (uint32_t i = 0; i < info.enabledExtensionCount; ++i)
                names.push_back(info.ppEnabledExtensionNames[i]);
        if (std::ranges::none_of(names, [name](const char* current) { return std::strcmp(name, current) == 0; }))
            names.push_back(name);
        info.enabledExtensionCount = static_cast<uint32_t>(names.size());
        info.ppEnabledExtensionNames = names.data();
    }

    struct DeviceFeatures {
        bool ownedPresentTiming{};
        bool presentMeteringEnabled{};
        bool copyCalibrationEnabled{};
        bool presentRetirementEnabled{};
        bool shaderFloat16Enabled{};
        bool sleetEnabled{};
        const char* appCalibratedTimestamps{};

        void queryPresentation(VkPhysicalDevice physdev, const VkDeviceCreateInfo* info,
                bool frameGenerationInteropEnabled) {
#if defined(VK_NV_present_metering)
            if (frameGenerationInteropEnabled && instance_info->funcs.GetPhysicalDeviceFeatures2) {
                const auto extensions = lowerDeviceExtensions(physdev);
                bool supplied = false;
                for (auto* node = info->pNext; node && !supplied;) {
                    const auto header = pNextHeader(node);
                    supplied = header.sType == VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PRESENT_METERING_FEATURES_NV;
                    node = header.pNext;
                }
                if (!supplied && std::ranges::any_of(extensions, [](const auto& extension) {
                        return std::strcmp(extension.extensionName, VK_NV_PRESENT_METERING_EXTENSION_NAME) == 0;
                    })) {
                    VkPhysicalDevicePresentMeteringFeaturesNV metering{.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PRESENT_METERING_FEATURES_NV};
                    VkPhysicalDeviceFeatures2 features{.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_FEATURES_2, .pNext = &metering};
                    instance_info->funcs.GetPhysicalDeviceFeatures2(physdev, &features);
                    presentMeteringEnabled = metering.presentMetering;
                }
            }
#endif
#if defined(VK_EXT_present_timing) && defined(VK_KHR_present_id2)
            if (frameGenerationInteropEnabled && instance_info->surfaceCapabilities2 &&
                    OwnedPresentTiming::ownsNamespace(*info) &&
                    instance_info->funcs.GetPhysicalDeviceFeatures2) {
                const auto extensions = lowerDeviceExtensions(physdev);
                const auto supported = [&](const char* name) {
                    return std::ranges::any_of(extensions, [name](const auto& extension) {
                        return std::strcmp(extension.extensionName, name) == 0;
                    });
                };
                if (supported(VK_EXT_PRESENT_TIMING_EXTENSION_NAME) &&
                        supported(VK_KHR_PRESENT_ID_2_EXTENSION_NAME) &&
                        supported(VK_KHR_CALIBRATED_TIMESTAMPS_EXTENSION_NAME)) {
                    VkPhysicalDevicePresentId2FeaturesKHR ids{
                        .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PRESENT_ID_2_FEATURES_KHR,
                    };
                    VkPhysicalDevicePresentTimingFeaturesEXT timing{
                        .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PRESENT_TIMING_FEATURES_EXT,
                        .pNext = &ids,
                    };
                    VkPhysicalDeviceFeatures2 features{
                        .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_FEATURES_2,
                        .pNext = &timing,
                    };
                    instance_info->funcs.GetPhysicalDeviceFeatures2(physdev, &features);
                    ownedPresentTiming = ids.presentId2 && timing.presentTiming && timing.presentAtAbsoluteTime;
                }
            }
#endif
        }

        void enableCalibration(VkPhysicalDevice physdev, VkDeviceCreateInfo& newInfo,
                std::vector<const char*>& extensions) {
            const auto supported = lowerDeviceExtensions(physdev);
            const char* calibrationExtension{};
            for (const auto* name : {VK_KHR_CALIBRATED_TIMESTAMPS_EXTENSION_NAME, VK_EXT_CALIBRATED_TIMESTAMPS_EXTENSION_NAME})
                if (!calibrationExtension && std::ranges::any_of(supported, [name](const auto& extension) {
                        return std::strcmp(extension.extensionName, name) == 0;
                    })) calibrationExtension = name;
            auto domains = reinterpret_cast<PFN_vkGetPhysicalDeviceCalibrateableTimeDomainsKHR>(
                layer_info->GetInstanceProcAddr(instance_info->handles.front(), "vkGetPhysicalDeviceCalibrateableTimeDomainsKHR"));
            if (!domains) domains = reinterpret_cast<PFN_vkGetPhysicalDeviceCalibrateableTimeDomainsKHR>(
                layer_info->GetInstanceProcAddr(instance_info->handles.front(), "vkGetPhysicalDeviceCalibrateableTimeDomainsEXT"));
            std::array<VkTimeDomainKHR, 8> supportedDomains{};
            uint32_t count = supportedDomains.size();
            if (calibrationExtension && domains && domains(physdev, &count, supportedDomains.data()) == VK_SUCCESS && count <= supportedDomains.size()) {
                const auto available = std::span{supportedDomains}.first(count);
                copyCalibrationEnabled = std::ranges::find(available, VK_TIME_DOMAIN_DEVICE_KHR) != available.end() &&
                    std::ranges::find(available, VK_TIME_DOMAIN_CLOCK_MONOTONIC_KHR) != available.end();
            }
            if (copyCalibrationEnabled) {
                appCalibratedTimestamps = calibrationExtension;
                addDeviceExtension(newInfo, extensions, calibrationExtension);
            }
        }

        // All pNext nodes and extension storage stay in this scope through the lower call.
        void create(VkPhysicalDevice physdev, const VkDeviceCreateInfo* info, const VkAllocationCallbacks* alloc,
                VkDevice* device, const DeviceQueues& queues, bool presentationDevice,
                bool frameGenerationInteropEnabled, const char* maintenanceExtension, bool& lowerDeviceCreated) {
            VkDeviceCreateInfo newInfo = *info;
            queues.apply(newInfo);
            std::vector<const char*> extensions;
            // With inline generation enabled (the default), the attached backend runs on this device, so it needs
            // the features its own device would enable. Each is requested only when the physical device supports it, and
            // the application's own requests are kept.
            const bool inlineRequested = inlineGenerationRequested() && frameGenerationInteropEnabled &&
                instance_info->funcs.GetPhysicalDeviceFeatures2 != nullptr;
            VkPhysicalDeviceVulkan12Features inlineSupported12{
                .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_VULKAN_1_2_FEATURES,
            };
            VkPhysicalDeviceFeatures2 inlineSupported{
                .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_FEATURES_2,
                .pNext = &inlineSupported12,
            };
            if (inlineRequested)
                instance_info->funcs.GetPhysicalDeviceFeatures2(physdev, &inlineSupported);
            vk::ShaderFloat16FeatureRequest inlineFp16(newInfo,
                inlineRequested && layer_info->root.fp16RequestedAtStartup() &&
                    inlineSupported12.shaderFloat16 == VK_TRUE);
#if VK_HEADER_VERSION >= 365
            SleetRequest sleet;
            const auto* localFlow = std::getenv("FGVK_LOCAL_FLOW");
            if (inlineRequested && layer_info->root.opticalAtStartup() &&
                    (!localFlow || std::string_view(localFlow) != "0")) {
                const auto owner = instance_info->sleetInstance(physdev);
                sleetEnabled = owner && sleet.apply(owner, physdev, newInfo, layer_info->root.fp16RequestedAtStartup());
            }
#endif
            VkPhysicalDeviceFeatures inlineFeatures{};
            if (inlineRequested && inlineSupported.features.shaderStorageImageExtendedFormats == VK_TRUE &&
                    !(newInfo.pEnabledFeatures && newInfo.pEnabledFeatures->shaderStorageImageExtendedFormats == VK_TRUE)) {
                if (newInfo.pEnabledFeatures)
                    inlineFeatures = *newInfo.pEnabledFeatures;
                inlineFeatures.shaderStorageImageExtendedFormats = VK_TRUE;
                newInfo.pEnabledFeatures = &inlineFeatures;
            }
#if defined(VK_EXT_present_timing) && defined(VK_KHR_present_id2)
            VkPhysicalDevicePresentId2FeaturesKHR timingIds{
                .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PRESENT_ID_2_FEATURES_KHR,
                .pNext = const_cast<void*>(newInfo.pNext),
                .presentId2 = VK_TRUE,
            };
            VkPhysicalDevicePresentTimingFeaturesEXT timingFeatures{
                .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PRESENT_TIMING_FEATURES_EXT,
                .pNext = &timingIds,
                .presentTiming = VK_TRUE,
                .presentAtAbsoluteTime = VK_TRUE,
            };
            if (ownedPresentTiming) {
                for (const auto* name : {VK_EXT_PRESENT_TIMING_EXTENSION_NAME,
                        VK_KHR_PRESENT_ID_2_EXTENSION_NAME, VK_KHR_CALIBRATED_TIMESTAMPS_EXTENSION_NAME})
                    addDeviceExtension(newInfo, extensions, name);
                newInfo.pNext = &timingFeatures;
            }
#endif
#if defined(VK_NV_present_metering)
            VkPhysicalDevicePresentMeteringFeaturesNV meteringFeatures{
                .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PRESENT_METERING_FEATURES_NV,
                .pNext = const_cast<void*>(newInfo.pNext), .presentMetering = VK_TRUE,
            };
            if (presentMeteringEnabled) {
                addDeviceExtension(newInfo, extensions, VK_NV_PRESENT_METERING_EXTENSION_NAME);
                newInfo.pNext = &meteringFeatures;
            }
#endif
            // The per-submit probe can also observe a presentation device with frame generation off.
            // Negotiate the calibration extension without adding a feature node.
            const bool captureQueueSubmits = presentationDevice && layer_info->root.active() &&
                present_diagnostics::pacingProfileEnabled() && queue_start::perSubmitEnabled();
            if (captureQueueSubmits || (frameGenerationInteropEnabled &&
                    (present_diagnostics::pacingGpuSplitProfileEnabled() || inlineRequested))) {
                enableCalibration(physdev, newInfo, extensions);
            }
            if (queues.workerIndex && queues.dmaCapable)
                for (auto name : dmaNames)
                    addDeviceExtension(newInfo, extensions, name);

            layer_info->root.modifyDeviceCreateInfo(
                newInfo,
                maintenanceExtension,
                [&, newInfo = &newInfo]() {
                    presentRetirementEnabled =
                        swapchainMaintenance1Enabled(*newInfo);
                    shaderFloat16Enabled = vk::shaderFloat16Enabled(newInfo->pNext);
                    auto res = instance_info->funcs.CreateDevice(physdev, newInfo, alloc, device);
                    present_diagnostics::traceVulkanSetup(layerRoleName, *info, *newInfo,
                        res, res == VK_SUCCESS ? *device : VK_NULL_HANDLE, physdev);
                    if (res != VK_SUCCESS)
                        throw ls::vulkan_error(res, "vkCreateDevice() failed");
                    lowerDeviceCreated = true;
                }
            );
        }

        void registerCapabilities(VkDevice device, const VkDeviceCreateInfo* info) const {
            if (presentRetirementEnabled)
                instance_info->presentRetirementDevices.insert(device);
            if (ownedPresentTiming)
                instance_info->presentTimingDevices.insert(device);
            if (presentMeteringEnabled)
                instance_info->presentMeteringDevices.insert(device);
            if (copyCalibrationEnabled)
                instance_info->copyCalibrationDevices.insert(device);
            if (applicationOwnsPresentationTiming(*info))
                instance_info->applicationTimingDevices.insert(device);
            if (enablesApplicationPresentId2Wait2(info->pNext))
                instance_info->presentFeedbackDevices.insert(device);
        }
    };

    void initializePrivateQueues(vk::Vulkan& vk, const VkDeviceCreateInfo* info, const DeviceQueues& queues) {
        const auto device = vk.dev();
        const auto family = queues.outputFamilyIndex;
        const auto workerIndex = queues.workerIndex;
        const auto graphicsIndex = queues.graphics->index;
        if (!graphicsIndex && !workerIndex) return;
        auto privateQueue = std::make_shared<DeferredPresentQueue>();
        if (graphicsIndex)
            vk.df().GetDeviceQueue(device, *queues.graphicsFamily,
                *graphicsIndex, &privateQueue->queue);
        if (privateQueue->queue && vk.loaderdatafunc()) {
            const auto result = (*vk.loaderdatafunc())(device, privateQueue->queue);
            if (result != VK_SUCCESS) privateQueue->queue = VK_NULL_HANDLE;
        }
        if (family && workerIndex) {
            vk.df().GetDeviceQueue(device, *family, *workerIndex, &privateQueue->realCopyQueue);
            if (privateQueue->realCopyQueue && vk.loaderdatafunc() &&
                    (*vk.loaderdatafunc())(device, privateQueue->realCopyQueue) != VK_SUCCESS)
                privateQueue->realCopyQueue = VK_NULL_HANDLE;
            if (privateQueue->realCopyQueue) {
                privateQueue->realCopyFamily = *family;
                privateQueue->dmaCapable = queues.dmaCapable;
                if (!privateQueue->queue) privateQueue->queue = privateQueue->realCopyQueue;
                if (queues.spareIndex) {
                    vk.df().GetDeviceQueue(device, *family, *queues.spareIndex, &privateQueue->spare);
                    if (privateQueue->spare && vk.loaderdatafunc() &&
                            (*vk.loaderdatafunc())(device, privateQueue->spare) != VK_SUCCESS)
                        privateQueue->spare = VK_NULL_HANDLE;
                }
                std::cerr << "framegen-vulkan: private output queue family=" << *family << " index=" << *workerIndex
                          << " compute=" << privateQueue->realCopyQueue << " graphics=" << (privateQueue->computeOnly() ? VK_NULL_HANDLE : privateQueue->queue) << '\n';
            }
        }
        if (privateQueue->realCopyQueue && present_diagnostics::pacingProfileEnabled()) {
            std::ostringstream line;
            line << "framegen-vulkan: present diagnostics: operation=dmabuf-queue"
                 << " family=" << *family << " index=" << *workerIndex << " compute=" << privateQueue->realCopyQueue
                 << " graphics=" << (privateQueue->computeOnly() ? VK_NULL_HANDLE : privateQueue->queue) << '\n';
            present_diagnostics::writePacingProfileRecords(line.str());
        }
        // The private queue's tail timeline. Every submit on that queue signals
        // it, and the host acquire signal reads it. On failure it stays null and the
        // acquire is always queued.
        if (privateQueue->queue) {
            const VkSemaphoreTypeCreateInfo tailType{
                .sType = VK_STRUCTURE_TYPE_SEMAPHORE_TYPE_CREATE_INFO,
                .semaphoreType = VK_SEMAPHORE_TYPE_TIMELINE,
                .initialValue = 0,
            };
            const VkSemaphoreCreateInfo tailInfo{
                .sType = VK_STRUCTURE_TYPE_SEMAPHORE_CREATE_INFO,
                .pNext = &tailType,
            };
            VkSemaphore tail{VK_NULL_HANDLE};
            if (vk.df().CreateSemaphore(device, &tailInfo, nullptr, &tail) == VK_SUCCESS)
                privateQueue->tail = tail;
            // The submit history exists only with the pacing profile.
            privateQueue->history = present_diagnostics::pacingProfileEnabled();
        }
        // The host acquire signal needs the tail timeline and both counter functions.
        // It is also refused for the device's lifetime after a failed import.
        if (!hostAcquireRequested()) privateQueue->hostAcquireDisabled.store(true);
        const bool hostAcquireAvailable = hostAcquireRequested() && privateQueue->tail != VK_NULL_HANDLE &&
            vk.df().GetSemaphoreCounterValueKHR != nullptr &&
            vk.df().ImportSemaphoreFdKHR != nullptr;
        std::cerr << "framegen-vulkan: internal acquire queue: internal_prepare="
                  << 1
                  << " acquire_tail=" << (privateQueue->tail != VK_NULL_HANDLE ? 1 : 0)
                  << " host_acquire=" << (hostAcquireAvailable ? 1 : 0)
                  << " stall_recovery=" << (hostAcquireAvailable && privateQueue->spare ? 1 : 0)
                  << '\n';
        // GPU timestamps for the real present lead and split profiling.
        if (privateQueue->queue && !privateQueue->computeOnly()) {
            privateQueue->marker = createPresentMarker(vk,
                instance_info->copyCalibrationDevices.contains(device));
            if (privateQueue->marker) {
                privateQueue->markAfterPresent = &presentMarkerAfterPresent;
                if (realPresentLeadEnvironment() != 0) privateQueue->readMarkerSamples = &readPresentMarkerSamples;
            }
        }
        // An out-of-band queue type on the private present queue only (never the application's queues),
        // and only when the application enabled VK_NV_low_latency2 on this device.
        const auto requested = reflexOutOfBandRequest();
        if (privateQueue->queue && requested != ReflexOutOfBandType::None) {
            const auto applicationExtensions = std::span{info->ppEnabledExtensionNames, info->enabledExtensionCount};
            const bool enabled = std::ranges::any_of(applicationExtensions, [](const char* name) {
                return std::strcmp(name, VK_NV_LOW_LATENCY_2_EXTENSION_NAME) == 0;
            });
            const auto notify = enabled ? reinterpret_cast<PFN_vkQueueNotifyOutOfBandNV>(
                instance_info->funcs.GetDeviceProcAddr(device, "vkQueueNotifyOutOfBandNV")) : nullptr;
            const VkOutOfBandQueueTypeInfoNV typeInfo{
                .sType = VK_STRUCTURE_TYPE_OUT_OF_BAND_QUEUE_TYPE_INFO_NV,
                .pNext = nullptr,
                .queueType = requested == ReflexOutOfBandType::Present
                    ? VK_OUT_OF_BAND_QUEUE_TYPE_PRESENT_NV : VK_OUT_OF_BAND_QUEUE_TYPE_RENDER_NV,
            };
            const bool applied = notify != nullptr;
            if (applied) notify(privateQueue->queue, &typeInfo);
            reflexOutOfBandApplied.store(applied ? static_cast<uint32_t>(requested) : 0u,
                std::memory_order_relaxed);
            std::cerr << "framegen-vulkan: reflex out-of-band queue: type="
                      << (requested == ReflexOutOfBandType::Present ? "present" : "render")
                      << " applied=" << (applied ? 1 : 0) << '\n';
        }
        if (privateQueue->queue)
            instance_info->deferredPresentQueues.emplace(device, std::move(privateQueue));
    }

    void registerApplicationQueues(vk::Vulkan& vk, const VkDeviceCreateInfo* info, uint32_t graphicsFamily) {
        const auto device = vk.dev();
        // Queue handles are stable for the device lifetime. Register
        // every ordinary queue the application requested so scaling can
        // submit only on the exact externally-synchronized presentation
        // queue and only with a compatible command-pool family.
        for (uint32_t i = 0; i < info->queueCreateInfoCount; ++i) {
            const auto& requested = info->pQueueCreateInfos[i];
            if (requested.flags != 0 || requested.queueFamilyIndex != graphicsFamily) {
                instance_info->incompatiblePresentQueues[device].push_back(
                    {requested.queueFamilyIndex, requested.flags});
            }
            if (requested.flags != 0) {
                continue;
            }
            for (uint32_t queueIndex = 0;
                    queueIndex < requested.queueCount; ++queueIndex) {
                VkQueue queue{VK_NULL_HANDLE};
                vk.df().GetDeviceQueue(
                    device, requested.queueFamilyIndex,
                    queueIndex, &queue
                );
                if (queue == VK_NULL_HANDLE)
                    continue;
                if (queue != vk.defaultQueue() &&
                        vk.loaderdatafunc()) {
                    const auto loaderResult =
                        (*vk.loaderdatafunc())(device, queue);
                    if (loaderResult != VK_SUCCESS) {
                        throw ls::vulkan_error(
                            loaderResult,
                            "vkSetDeviceLoaderData() failed for application queue"
                        );
                    }
                }
                instance_info->queueIdentities.insert_or_assign(
                    queue,
                    InstanceInfo::QueueIdentity{
                        .device = device,
                        .familyIndex = requested.queueFamilyIndex,
                    }
                );
            }
        }
        const auto owned = instance_info->deferredPresentQueues.find(device);
        if (owned != instance_info->deferredPresentQueues.end() && owned->second->dmaCapable) {
            const std::lock_guard lock(instance_info->apiLock);
            instance_info->dmaDevices.emplace(device, std::pair{vk.physdev(), owned->second->realCopyFamily});
        }
    }

    VkResult myvkCreateDevice(
            VkPhysicalDevice physdev,
            const VkDeviceCreateInfo* info,
            const VkAllocationCallbacks* alloc,
            VkDevice* device) {
        if (!layer_info || !instance_info) {
            std::cerr << "framegen-vulkan: device creation requested before "
                         "instance initialization\n";
            return VK_ERROR_INITIALIZATION_FAILED;
        }
        // apply layer chaining
        auto* layerInfo = reinterpret_cast<VkLayerDeviceCreateInfo*>(const_cast<void*>(info->pNext));
        while (layerInfo && (layerInfo->sType != VK_STRUCTURE_TYPE_LOADER_DEVICE_CREATE_INFO
                || layerInfo->function != VK_LAYER_LINK_INFO)) {
            layerInfo = reinterpret_cast<VkLayerDeviceCreateInfo*>(const_cast<void*>(layerInfo->pNext));
        }
        if (!layerInfo) {
            std::cerr << "framegen-vulkan: no layer info found in pNext chain, "
                "the previous layer does not follow spec\n";
            return VK_ERROR_INITIALIZATION_FAILED;
        }

        auto* linkInfo = layerInfo->u.pLayerInfo;
        if (!linkInfo) {
            std::cerr << "framegen-vulkan: link info is null, "
                "the previous layer does not follow spec\n";
            return VK_ERROR_INITIALIZATION_FAILED;
        }

        instance_info->funcs.GetDeviceProcAddr = linkInfo->pfnNextGetDeviceProcAddr;
        if (!linkInfo->pfnNextGetDeviceProcAddr) {
            std::cerr << "framegen-vulkan: next layer's vkGetDeviceProcAddr is null, "
                "the previous layer does not follow spec\n";
            return VK_ERROR_INITIALIZATION_FAILED;
        }

        layerInfo->u.pLayerInfo = linkInfo->pNext; // advance for next layer

        // fetch device loader functions
        layerInfo = reinterpret_cast<VkLayerDeviceCreateInfo*>(const_cast<void*>(info->pNext));
        while (layerInfo && (layerInfo->sType != VK_STRUCTURE_TYPE_LOADER_DEVICE_CREATE_INFO
                || layerInfo->function != VK_LOADER_DATA_CALLBACK)) {
            layerInfo = reinterpret_cast<VkLayerDeviceCreateInfo*>(const_cast<void*>(layerInfo->pNext));
        }
        if (!layerInfo) {
            std::cerr << "framegen-vulkan: no layer loader data found in pNext chain.\n";
            return VK_ERROR_INITIALIZATION_FAILED;
        }

        auto* setLoaderData = layerInfo->u.pfnSetDeviceLoaderData;
        if (!setLoaderData) {
            std::cerr << "framegen-vulkan: instance loader data function is null.\n";
            return VK_ERROR_INITIALIZATION_FAILED;
        }

        const bool presentationDevice =
            swapchainPresentationEnabled(*info);
        const bool frameGenerationInteropEnabled = presentationDevice &&
            layer_info->root.frameGenerationInteropProvisioned();
        const auto swapchainMaintenance1Extension =
            supportedSwapchainMaintenance1Extension(
                physdev, presentationDevice && presentationRetirementRequired(
                    frameGenerationInteropEnabled)
            );
        const DeviceQueues queues(physdev, info, presentationDevice, frameGenerationInteropEnabled);
        DeviceFeatures features;
        features.queryPresentation(physdev, info, frameGenerationInteropEnabled);
        bool lowerDeviceCreated = false;
        const auto rollbackCreatedDevice = [&]() noexcept {
            if (!lowerDeviceCreated || !device || *device == VK_NULL_HANDLE)
                return;

            auto* vkDestroyDevice = reinterpret_cast<PFN_vkDestroyDevice>(
                instance_info->funcs.GetDeviceProcAddr(
                    *device, "vkDestroyDevice"
                )
            );
            if (vkDestroyDevice) {
                vkDestroyDevice(*device, alloc);
                *device = VK_NULL_HANDLE;
            } else {
                std::cerr << "framegen-vulkan: failed to roll back a lower Vulkan device "
                             "after layer initialization failed\n";
            }
            lowerDeviceCreated = false;
        };

        // create device
        try {
            features.create(physdev, info, alloc, device, queues, presentationDevice, frameGenerationInteropEnabled,
                swapchainMaintenance1Extension.value_or(nullptr), lowerDeviceCreated);
        } catch (const ls::vulkan_error& e) {
            rollbackCreatedDevice();
            if (e.error() == VK_ERROR_EXTENSION_NOT_PRESENT)
                std::cerr << "framegen-vulkan: required Vulkan device extensions are not present. "
                    "Your GPU driver is not supported.\n";
            return e.error();
        } catch (const std::exception& e) {
            rollbackCreatedDevice();
            std::cerr << "framegen-vulkan: device creation failed:\n";
            std::cerr << "- " << e.what() << '\n';
            return VK_ERROR_INITIALIZATION_FAILED;
        }

        if (layer_info->root.frameGenerationInteropProvisioned() &&
                !present_layout::registerDevice(*device, instance_info->funcs.GetDeviceProcAddr)) {
            rollbackCreatedDevice();
            return VK_ERROR_OUT_OF_HOST_MEMORY;
        }

        features.registerCapabilities(*device, info);

        // No game profile matched when this device was created. Keep only the
        // layer lifecycle hooks needed to chain and clean up correctly; all
        // presentation entrypoints are forwarded directly by the GPA paths.
        if (!layer_info->root.active() || !presentationDevice) {
            instance_info->nativeDevices.insert(*device);
            lowerDeviceCreated = false;
            return VK_SUCCESS;
        }

        // create layer instance
        bool layerDeviceInserted = false;
        const auto discardLayerDevice = [&]() noexcept {
            std::erase_if(
                instance_info->queueIdentities,
                [deviceHandle = *device](const auto& entry) {
                    return entry.second.device == deviceHandle;
                }
            );
            if (layerDeviceInserted) {
                instance_info->devices.erase(*device);
                layerDeviceInserted = false;
            }
            instance_info->presentRetirementDevices.erase(*device);
            instance_info->presentTimingDevices.erase(*device);
            instance_info->presentMeteringDevices.erase(*device);
            instance_info->copyCalibrationDevices.erase(*device);
            instance_info->applicationTimingDevices.erase(*device);
            instance_info->presentFeedbackDevices.erase(*device);
            instance_info->deferredPresentQueues.erase(*device);
            instance_info->incompatiblePresentQueues.erase(*device);
        };
        try {
            if (!queues.graphicsFamily) {
                throw ls::error("the application did not create an ordinary graphics queue family");
            }
            auto [wrapper, inserted] = instance_info->devices.emplace(
                *device,
                vk::Vulkan(
                    instance_info->handles.front(), *device, physdev,
                    instance_info->funcs, dmaDispatch(vk::initVulkanDeviceFuncs(instance_info->funcs, *device,
                        true, frameGenerationInteropEnabled), queues.workerIndex && queues.dmaCapable),
                    *queues.graphicsFamily,
                    frameGenerationInteropEnabled,
                    // The attached backend builds its pipelines on this device.
                    true, setLoaderData, frameGenerationInteropEnabled
                        ? std::optional{backend::pipelineCacheFile()} : std::nullopt,
                    features.shaderFloat16Enabled, features.appCalibratedTimestamps
                )
            );
            if (!inserted)
                throw ls::error("duplicate Vulkan device handle");
            layerDeviceInserted = true;
            if (features.sleetEnabled)
                wrapper->second.enableSleet();

            initializePrivateQueues(wrapper->second, info, queues);
            registerApplicationQueues(wrapper->second, info, *queues.graphicsFamily);
        } catch (const std::exception& e) {
            // Destroy layer-owned command pools/cache while the valid lower
            // VkDevice still exists; only then may rollback destroy the device
            // or native fallback expose it without a stale wrapper.
            discardLayerDevice();
            // The lower layer already returned a valid VkDevice. Do not leave
            // it exposed to framegen-vulkan's swapchain hooks without a matching Vulkan
            // wrapper: retain the device as a completely native pass-through.
            instance_info->nativeDevices.insert(*device);
            std::cerr << "framegen-vulkan: device initialization failed; "
                         "native Vulkan device retained:\n";
            std::cerr << "- " << e.what() << '\n';
        }

        lowerDeviceCreated = false;

        return VK_SUCCESS;
    }

    // Retain the newest overlapped batch during gameplay. A snapshot can
    // outlive removal, so check the context again under its own lock.
    void drainDeferredDevice(VkDevice device, bool retainOverlap) {
        layer_info->root.swapchains.visit([&](LiveSwapchain& live) {
            if (live.device != device || !live.managed) return;
            const std::lock_guard lock(live.mutex);
            if (!live.context) return;
            try {
                if (retainOverlap)
                    static_cast<void>(live.context->completeDeferredPresentRetainingOverlap());
                else
                    static_cast<void>(live.context->completeDeferredPresent(UINT64_MAX));
            } catch (const std::exception&) {}
        });
    }

    VkResult myvkDeviceWaitIdleBody(VkDevice device);
    VkResult myvkDeviceWaitIdle(VkDevice device) {
        present_diagnostics::LayerCallSpan span(present_diagnostics::LayerCall::DeviceWaitIdle);
        return span.returned(myvkDeviceWaitIdleBody(device));
    }
    VkResult myvkDeviceWaitIdleBody(VkDevice device) {
        drainDeferredDevice(device);
        const auto lower = reinterpret_cast<PFN_vkDeviceWaitIdle>(
            instance_info->funcs.GetDeviceProcAddr(device, "vkDeviceWaitIdle"));
        // vkDeviceWaitIdle host-synchronises every queue of the device, so it holds
        // the private queue's lock too.
        if (const auto owned = instance_info->deferredPresentQueues.find(device);
                owned != instance_info->deferredPresentQueues.end()) {
            const std::lock_guard queueLock(owned->second->mutex);
            return lower(device);
        }
        return lower(device);
    }

    VkResult myvkQueueWaitIdleBody(VkQueue queue);
    VkResult myvkQueueWaitIdle(VkQueue queue) {
        present_diagnostics::LayerCallSpan span(present_diagnostics::LayerCall::QueueWaitIdle);
        return span.returned(myvkQueueWaitIdleBody(queue));
    }
    VkResult myvkQueueWaitIdleBody(VkQueue queue) {
        const auto identity = instance_info->queueIdentities.find(queue);
        if (identity == instance_info->queueIdentities.end()) {
            const auto lower = reinterpret_cast<PFN_vkQueueWaitIdle>(
                layer_info->GetInstanceProcAddr(instance_info->handles.front(), "vkQueueWaitIdle"));
            return lower(queue);
        }
        const auto device = identity->second.device;
        drainDeferredDevice(device);
        const auto lower = reinterpret_cast<PFN_vkQueueWaitIdle>(
            instance_info->funcs.GetDeviceProcAddr(device, "vkQueueWaitIdle"));
        if (const auto owned = instance_info->deferredPresentQueues.find(device);
                owned != instance_info->deferredPresentQueues.end()) {
            {
                const std::lock_guard queueLock(owned->second->mutex);
                const auto result = lower(owned->second->queue);
                if (result != VK_SUCCESS) return result;
                if (owned->second->realCopyQueue && !owned->second->computeOnly()) {
                    const auto computeResult = lower(owned->second->realCopyQueue);
                    if (computeResult != VK_SUCCESS) return computeResult;
                }
            }
        }
        return lower(queue);
    }

    // destroy device
    void myvkDestroyDevice(VkDevice device, const VkAllocationCallbacks* alloc) {
        if (!instance_info)
            return;
        deviceDispatchEpoch.fetch_add(1, std::memory_order_acq_rel);

        {
            const std::lock_guard lock(instance_info->apiLock);
            instance_info->dmaDevices.erase(device);
        }
        collectRetiredSwapchains(device, 250'000'000);
        forceFinalizeRetiredSwapchains(device);
        drainDeferredDevice(device);
        // The attached backend borrows this device. Its contexts were closed with their swapchains, so the device is
        // idled before the backend's own objects are destroyed, both before the lower device.
        if (layer_info->root.hasAttachedBackend(device)) {
            if (const auto wrapper = instance_info->devices.find(device); wrapper != instance_info->devices.end())
                wrapper->second.df().DeviceWaitIdle(device);
            layer_info->root.destroyAttachedBackend(device);
        }
        // The tail timeline goes with its queue. Device destruction requires the
        // queues to be idle, so no wait is needed before it is destroyed.
        if (const auto owned = instance_info->deferredPresentQueues.find(device);
                owned != instance_info->deferredPresentQueues.end() && owned->second->tail != VK_NULL_HANDLE) {
            if (const auto wrapper = instance_info->devices.find(device); wrapper != instance_info->devices.end())
                wrapper->second.df().DestroySemaphore(device, owned->second->tail, nullptr);
            owned->second->tail = VK_NULL_HANDLE;
        }
        // The marker's pools and fences go before the device. The device is idle here.
        if (const auto owned = instance_info->deferredPresentQueues.find(device);
                owned != instance_info->deferredPresentQueues.end()) {
            const std::lock_guard lock(owned->second->mutex);
            owned->second->markAfterPresent = nullptr;
            owned->second->marker.reset();
        }
        instance_info->deferredPresentQueues.erase(device);

        // destroy layer instance
        auto it = instance_info->devices.find(device);
        if (it != instance_info->devices.end())
            instance_info->devices.erase(it);
        std::erase_if(
            instance_info->queueIdentities,
            [device](const auto& entry) {
                return entry.second.device == device;
            }
        );
        instance_info->nativeDevices.erase(device);
        instance_info->incompatiblePresentQueues.erase(device);
        instance_info->presentRetirementDevices.erase(device);
        instance_info->presentTimingDevices.erase(device);
        instance_info->presentMeteringDevices.erase(device);
        instance_info->copyCalibrationDevices.erase(device);
        instance_info->applicationTimingDevices.erase(device);
        instance_info->presentFeedbackDevices.erase(device);
        AntiLagFrameLimitRegistry::erase(device);

        // destroy device
        auto vkDestroyDevice = reinterpret_cast<PFN_vkDestroyDevice>(
            instance_info->funcs.GetDeviceProcAddr(device, "vkDestroyDevice"));
        if (!vkDestroyDevice) {
            std::cerr << "framegen-vulkan: failed to get next layer's vkDestroyDevice, "
                "the previous layer does not follow spec\n";
            return;
        }

        if (layer_info->root.frameGenerationInteropProvisioned())
            present_layout::unregisterDevice(device);
        queue_start::destroyDevice(device);
        vkDestroyDevice(device, alloc);
    }
}
