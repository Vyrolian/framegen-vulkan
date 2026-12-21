/* SPDX-License-Identifier: GPL-3.0-or-later */
#include "swapchain/internal_images_impl.hpp"
namespace fgvk::layer {

    namespace {
        constexpr uint64_t destroyWaitTimeoutNs = 2'000'000'000ULL;
    }

    bool InternalSwapchainImages::Impl::allocateScratch(const vk::Vulkan& vk, VkFormat format) {
        const auto bytes = outputTexelBytes(format);
        if (!bytes) return false;
        const VkBufferCreateInfo info{
            .sType = VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO,
            .size = VkDeviceSize{extent.width} * extent.height * bytes,
            .usage = VK_BUFFER_USAGE_TRANSFER_SRC_BIT | VK_BUFFER_USAGE_TRANSFER_DST_BIT,
            .sharingMode = VK_SHARING_MODE_EXCLUSIVE,
        };
        VkBuffer handle{};
        if (funcs.CreateBuffer(device, &info, nullptr, &handle) != VK_SUCCESS) return false;
        scratch = handle;
        VkMemoryRequirements bounds{};
        funcs.GetBufferMemoryRequirements(device, scratch, &bounds);
        const auto type = vk.findMemoryTypeIndex(bounds.memoryTypeBits, false);
        if (!type) return false;
        const VkMemoryDedicatedAllocateInfo dedicated{
            .sType = VK_STRUCTURE_TYPE_MEMORY_DEDICATED_ALLOCATE_INFO,
            .buffer = scratch,
        };
        const VkMemoryAllocateInfo alloc{
            .sType = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO,
            .pNext = &dedicated, .allocationSize = bounds.size, .memoryTypeIndex = *type,
        };
        VkDeviceMemory memory{};
        if (funcs.AllocateMemory(device, &alloc, nullptr, &memory) != VK_SUCCESS) return false;
        scratchMemory = memory;
        if (funcs.BindBufferMemory(device, scratch, scratchMemory, 0) != VK_SUCCESS) return false;
        std::ostringstream line;
        line << "framegen-vulkan: present diagnostics: operation=queue-buffer swapchain=" << lowerSwapchain
             << " format=" << static_cast<int>(format) << " width=" << extent.width
             << " height=" << extent.height << " bytes=" << info.size << '\n';
        std::cerr << line.str();
        if (present_diagnostics::pacingProfileEnabled())
            present_diagnostics::writePacingProfileRecords(line.str());
        return true;
    }

    bool InternalSwapchainImages::Impl::initialize(const vk::Vulkan& vk,
            const VkSwapchainCreateInfoKHR& application,
            const VkExtent2D applicationExtent,
            const std::span<const VkImage> lowerHandles,
            const uint32_t imageCount) {
        extent = applicationExtent;
        copyFamily = vk.queueFamilyIndex();
        if (computeOutput && queue->realCopyQueue) {
            const VkCommandPoolCreateInfo info{
                .sType = VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO,
                .queueFamilyIndex = queue->realCopyFamily,
            };
            const auto result = funcs.CreateCommandPool(device, &info, nullptr, &computeCopyPool);
            if (result != VK_SUCCESS) {
                computeCopyPool = VK_NULL_HANDLE;
                if (queue->computeOnly()) return false;
                std::cerr << "framegen-vulkan: compute real copy unavailable: command pool result="
                          << static_cast<int>(result) << '\n';
            } else {
                VkCommandPool created{};
                if (funcs.CreateCommandPool(device, &info, nullptr, &created) != VK_SUCCESS) return false;
                genPool = created;
                computeRelease.emplace(vk, 0);
                if (!allocateScratch(vk, application.imageFormat)) {
                    std::cerr << "framegen-vulkan: output transfer buffer unavailable\n";
                    return false;
                }
            }
        }
        lowerImages.assign(lowerHandles.begin(), lowerHandles.end());
        const size_t lowerCount = lowerImages.size();

        if (!createImages(vk, application, imageCount))
            return false;

        release.emplace(vk, 0);
        callRelease.emplace(vk, 0);
        copied.reserve(lowerCount);
        for (size_t i = 0; i < lowerCount; ++i)
            copied.emplace_back(vk);
        handoff.reserve(images.size());
        for (size_t i = 0; i < images.size(); ++i)
            handoff.emplace_back(vk);

        // Slots beyond the lower count let one lower image be acquired while
        // earlier copies still hold their own slots.
        const size_t slotCount = lowerCount + 2;
        lowerAcquire.reserve(slotCount);
        lowerFences.reserve(slotCount);
        for (size_t i = 0; i < slotCount; ++i) {
            lowerAcquire.emplace_back(vk);
            // Created signalled: the first wait on each slot must return at once.
            const VkFenceCreateInfo fenceInfo{
                .sType = VK_STRUCTURE_TYPE_FENCE_CREATE_INFO,
                .flags = VK_FENCE_CREATE_SIGNALED_BIT,
            };
            VkFence fence{VK_NULL_HANDLE};
            if (funcs.CreateFence(device, &fenceInfo, nullptr, &fence) != VK_SUCCESS)
                return false;
            lowerFences.push_back(fence);
        }
        copies.resize(static_cast<size_t>(imageCount) * lowerCount);
        if (computeCopyPool) computeCopies.resize(copies.size());
        if (computeOutput)
            std::cerr << "framegen-vulkan: output real copy: mode="
                      << (computeCopyPool ? "compute" : "graphics")
                      << " graphics_family=" << copyFamily
                      << " compute_family=" << queue->realCopyFamily << '\n';
        return true;
    }

    bool InternalSwapchainImages::Impl::createImages(const vk::Vulkan& vk,
            const VkSwapchainCreateInfoKHR& application, const uint32_t imageCount) {
        // A mutable application swapchain (Zink) lets the application create UNORM and
        // sRGB views on these images, so they take the bit and the same format list.
        const auto formats = imageFormatListOf(application.pNext);
        viewFormats.assign(formats.begin(), formats.end());
        const VkImageFormatListCreateInfo formatList{
            .sType = VK_STRUCTURE_TYPE_IMAGE_FORMAT_LIST_CREATE_INFO,
            .pNext = nullptr,
            .viewFormatCount = static_cast<uint32_t>(viewFormats.size()),
            .pViewFormats = viewFormats.data(),
        };
        const VkImageCreateFlags flags = internalImageCreateFlags(application.flags);
        const bool chainFormatList = (flags & VK_IMAGE_CREATE_MUTABLE_FORMAT_BIT) != 0 &&
            !viewFormats.empty();
        images.reserve(imageCount);
        memories.reserve(imageCount);
        for (uint32_t i = 0; i < imageCount; ++i) {
            const VkImageCreateInfo imageInfo{
                .sType = VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO,
                .pNext = chainFormatList ? &formatList : nullptr,
                .flags = flags,
                .imageType = VK_IMAGE_TYPE_2D,
                .format = application.imageFormat,
                .extent = {.width = extent.width, .height = extent.height, .depth = 1},
                .mipLevels = 1,
                .arrayLayers = 1,
                .samples = VK_SAMPLE_COUNT_1_BIT,
                .tiling = VK_IMAGE_TILING_OPTIMAL,
                .usage = application.imageUsage | VK_IMAGE_USAGE_TRANSFER_SRC_BIT,
                .sharingMode = application.imageSharingMode,
                .queueFamilyIndexCount = application.queueFamilyIndexCount,
                .pQueueFamilyIndices = application.pQueueFamilyIndices,
                .initialLayout = VK_IMAGE_LAYOUT_UNDEFINED,
            };
            VkImage image{VK_NULL_HANDLE};
            if (funcs.CreateImage(device, &imageInfo, nullptr, &image) != VK_SUCCESS)
                return false;
            images.push_back(image);

            VkMemoryRequirements requirements{};
            funcs.GetImageMemoryRequirements(device, image, &requirements);
            const auto memoryType = vk.findMemoryTypeIndex(requirements.memoryTypeBits, false);
            if (!memoryType)
                return false;
            const VkMemoryDedicatedAllocateInfo dedicated{
                .sType = VK_STRUCTURE_TYPE_MEMORY_DEDICATED_ALLOCATE_INFO,
                .image = image,
            };
            const VkMemoryAllocateInfo allocation{
                .sType = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO,
                .pNext = &dedicated,
                .allocationSize = requirements.size,
                .memoryTypeIndex = *memoryType,
            };
            VkDeviceMemory memory{VK_NULL_HANDLE};
            if (funcs.AllocateMemory(device, &allocation, nullptr, &memory) != VK_SUCCESS ||
                    memory == VK_NULL_HANDLE)
                return false;
            memories.push_back(memory);
            if (funcs.BindImageMemory(device, image, memory, 0) != VK_SUCCESS)
                return false;
        }
        return true;
    }

    InternalSwapchainImages::Impl::~Impl() {
        // Wait for the last copy so no pending GPU work reads the images or
        // signals the semaphores that are destroyed below. FI2b: a copy may have
        // signalled a release timeline on the graphics, game or compute queue.
        if (release && callRelease && (lastReleaseValue || lastCallReleaseValue || lastComputeReleaseValue)) {
            const std::array handles{release->handle(), callRelease->handle(),
                computeRelease ? computeRelease->handle() : VK_NULL_HANDLE};
            const std::array values{lastReleaseValue, lastCallReleaseValue, lastComputeReleaseValue};
            const VkSemaphoreWaitInfo waitInfo{
                .sType = VK_STRUCTURE_TYPE_SEMAPHORE_WAIT_INFO,
                .semaphoreCount = computeRelease ? 3u : 2u,
                .pSemaphores = handles.data(),
                .pValues = values.data(),
            };
            if (funcs.WaitSemaphoresKHR(device, &waitInfo, destroyWaitTimeoutNs) == VK_TIMEOUT) {
                std::cerr << "framegen-vulkan: internal swapchain images: destroy wait timed out\n";
                static_cast<void>(funcs.DeviceWaitIdle(device));
            }
        }
        copies.clear();
        computeCopies.clear();
        if (genPool) funcs.DestroyCommandPool(device, genPool, nullptr);
        if (scratch) funcs.DestroyBuffer(device, scratch, nullptr);
        if (scratchMemory) funcs.FreeMemory(device, scratchMemory, nullptr);
        if (computeCopyPool) funcs.DestroyCommandPool(device, computeCopyPool, nullptr);
        lowerAcquire.clear();
        copied.clear();
        handoff.clear();
        release.reset();
        callRelease.reset();
        for (const VkFence fence : lowerFences) {
            if (fence != VK_NULL_HANDLE)
                funcs.DestroyFence(device, fence, nullptr);
        }
        lowerFences.clear();
        for (const VkImage image : images) {
            if (image != VK_NULL_HANDLE)
                funcs.DestroyImage(device, image, nullptr);
        }
        images.clear();
        for (size_t i = 0; i < memories.size(); ++i) {
            if (memories[i] == VK_NULL_HANDLE)
                continue;
            funcs.FreeMemory(device, memories[i], nullptr);
        }
        memories.clear();
    }

    std::shared_ptr<InternalSwapchainImages> InternalSwapchainImages::create(
            const vk::Vulkan& vk, const VkSwapchainKHR lowerSwapchain,
            const VkSwapchainCreateInfoKHR& application,
            const VkExtent2D extent, const std::span<const VkImage> lowerImages,
            const uint32_t imageCount, std::shared_ptr<DeferredPresentQueue> queue,
            const bool computeOutput) {
        if (imageCount < InternalImageRing::minCount || imageCount > InternalImageRing::maxCount ||
                lowerImages.size() < 2 || !queue || queue->queue == VK_NULL_HANDLE ||
                lowerSwapchain == VK_NULL_HANDLE) {
            return nullptr;
        }
        auto state = std::make_unique<Impl>(vk, lowerSwapchain, imageCount, std::move(queue));
        state->computeOutput = computeOutput;
        try {
            if (!state->initialize(vk, application, extent, lowerImages, imageCount))
                return nullptr;
        } catch (const std::exception& error) {
            std::cerr << "framegen-vulkan: internal swapchain images: setup failed: "
                      << error.what() << '\n';
            return nullptr;
        }
        auto images = std::shared_ptr<InternalSwapchainImages>(
            new InternalSwapchainImages(std::move(state)));
        if (present_diagnostics::pacingProfileEnabled())
            registerStallProbe(images.get());
        return images;
    }

    InternalSwapchainImages::InternalSwapchainImages(std::unique_ptr<Impl> state)
        : impl(std::move(state)) {}

    InternalSwapchainImages::~InternalSwapchainImages() {
        // Removed before impl is destroyed, so the stall watchdog never dumps a destroyed owner.
        if (present_diagnostics::pacingProfileEnabled())
            unregisterStallProbe(this);
    }

    InternalImageDeviceSupport queryInternalImageSupport(const vk::Vulkan& vk,
            const VkFormat format, const VkImageUsageFlags usage,
            const VkImageCreateFlags flags, const std::span<const VkFormat> viewFormats) {
        InternalImageDeviceSupport support{};
        support.formatBlitCapable = vk.supportsOptimalTilingFormatFeatures(
            format, VK_FORMAT_FEATURE_BLIT_SRC_BIT | VK_FORMAT_FEATURE_BLIT_DST_BIT);
        const auto query = vk.fi().GetPhysicalDeviceImageFormatProperties2;
        if (!query)
            return support;
        // The list is queried only with the mutable bit, the same condition createImages uses.
        const VkImageFormatListCreateInfo formatList{
            .sType = VK_STRUCTURE_TYPE_IMAGE_FORMAT_LIST_CREATE_INFO,
            .pNext = nullptr,
            .viewFormatCount = static_cast<uint32_t>(viewFormats.size()),
            .pViewFormats = viewFormats.data(),
        };
        const bool chainFormatList = (flags & VK_IMAGE_CREATE_MUTABLE_FORMAT_BIT) != 0 &&
            !viewFormats.empty();
        const VkPhysicalDeviceImageFormatInfo2 formatInfo{
            .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_IMAGE_FORMAT_INFO_2,
            .pNext = chainFormatList ? &formatList : nullptr,
            .format = format,
            .type = VK_IMAGE_TYPE_2D,
            .tiling = VK_IMAGE_TILING_OPTIMAL,
            .usage = usage | VK_IMAGE_USAGE_TRANSFER_SRC_BIT,
            .flags = flags,
        };
        VkImageFormatProperties2 properties{
            .sType = VK_STRUCTURE_TYPE_IMAGE_FORMAT_PROPERTIES_2,
        };
        support.imageFormatSupported =
            query(vk.physdev(), &formatInfo, &properties) == VK_SUCCESS;
        return support;
    }
}
