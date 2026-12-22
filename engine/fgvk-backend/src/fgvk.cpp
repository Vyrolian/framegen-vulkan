/* SPDX-License-Identifier: GPL-3.0-or-later */

#include "context_impl.hpp"
#include "extraction/dll_reader.hpp"
#include "helpers/frame_color_policy.hpp"
#include "fgvk-common/helpers/errors.hpp"
#include <cstdlib>
#include <iostream>
#include <exception>
#include <stdexcept>
#ifdef FGVK_TESTING_RENDERDOC
#include <dlfcn.h>
#endif

using namespace fgvk;
using namespace fgvk::backend;

namespace fgvk::backend {
    error::error(const std::string& msg, const std::exception& inner)
        : std::runtime_error(msg + "\n- " + inner.what()) {}
    error::error(const std::string& msg)
        : std::runtime_error(msg) {}
    error::~error() = default;
}

Instance::Instance(
        const DevicePicker& devicePicker,
        const std::filesystem::path& shaderDllPath,
        bool allowLowPrecision, Algorithm algorithm) {
    const auto selectFunc = [&devicePicker](const vk::VulkanInstanceFuncs funcs,
            const std::vector<VkPhysicalDevice>& devices) {
        for (const auto& device : devices) {
            // check if the physical device supports VK_EXT_pci_bus_info
            uint32_t ext_count{};
            funcs.EnumerateDeviceExtensionProperties(device, nullptr, &ext_count, VK_NULL_HANDLE);

            std::vector<VkExtensionProperties> extensions(ext_count);
            funcs.EnumerateDeviceExtensionProperties(device, nullptr, &ext_count, extensions.data());

            const bool has_pci_ext = std::ranges::find_if(extensions,
                [](const VkExtensionProperties& ext) {
                    return std::string(std::to_array(ext.extensionName).data())
                        == VK_EXT_PCI_BUS_INFO_EXTENSION_NAME;
                }) != extensions.end();

            // then fetch all available properties
            VkPhysicalDevicePCIBusInfoPropertiesEXT pciInfo{
                .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PCI_BUS_INFO_PROPERTIES_EXT
            };
            VkPhysicalDeviceProperties2 props{
                .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PROPERTIES_2,
                .pNext = has_pci_ext ? &pciInfo : nullptr
            };
            funcs.GetPhysicalDeviceProperties2(device, &props);

            std::array<char, 256> devname = std::to_array(props.properties.deviceName);
            devname.at(255) = '\0'; // ensure null-termination

            if (devicePicker(
                std::string(devname.data()),
                { backend::to_hex_id(props.properties.vendorID),
                  backend::to_hex_id(props.properties.deviceID) },
                has_pci_ext ? std::optional<std::string>{
                    std::to_string(pciInfo.pciBus) + ":" +
                    std::to_string(pciInfo.pciDevice) + "." +
                    std::to_string(pciInfo.pciFunction)
                } : std::nullopt
            ))
                return device;
        }

        throw ls::vulkan_error("no suitable physical device found");
    };

    this->m_impl = std::make_unique<InstanceImpl>(
        selectFunc, shaderDllPath, allowLowPrecision, algorithm
    );
}

/// find the cache file path
std::filesystem::path backend::pipelineCacheFile() {
    const char* xdgCacheHome = std::getenv("XDG_CACHE_HOME");
    if (xdgCacheHome && *xdgCacheHome != '\0')
        return std::filesystem::path(xdgCacheHome) / "fgvk_pipeline_cache.bin";

    const char* home = std::getenv("HOME");
    if (home && *home != '\0')
        return std::filesystem::path(home) / ".cache" / "fgvk_pipeline_cache.bin";

    return{"/tmp/fgvk_pipeline_cache.bin"};
}

namespace {
    constexpr size_t maximumRetiredContextCount = 2;

    /// create a Vulkan instance
    vk::Vulkan createVulkanInstance(vk::PhysicalDeviceSelector selectPhysicalDevice) {
        try {
            return{
                "fgvk", vk::version{2, 0, 0},
                "fgvk-engine", vk::version{2, 0, 0},
                selectPhysicalDevice,
                false, std::nullopt,
                backend::pipelineCacheFile()
            };
        } catch (const std::exception& e) {
            throw backend::error("Unable to initialize Vulkan", e);
        }
    }
    /// build a shader registry
    ShaderRegistry createShaderRegistry(const vk::Vulkan& vk,
            const std::filesystem::path& shaderDllPath,
            bool allowLowPrecision) {
        std::shared_ptr<const backend::DllResourceArchive> archive;

        try {
            archive = backend::loadDllResourceArchive(shaderDllPath);
        } catch (const std::exception& e) {
            throw backend::error("Unable to parse Lossless Scaling DLL", e);
        }

        try {
            if (allowLowPrecision && !vk.supportsFP16())
                throw ls::error("LSFG FP16 requested but shaderFloat16 is unavailable on the selected GPU; select FP32");
            const bool fp16 = allowLowPrecision;
            auto registry = backend::buildShaderRegistry(
                vk, fp16, *archive, shaderDllPath
            );
            std::clog << "framegen-vulkan: model DLL inspected: component=lsfg"
                      << "; dll_sha256=" << archive->fileSha256
                      << "; resource_layout_sha256="
                      << archive->resourceLayoutSha256
                      << "; resource_count=" << archive->resources.size()
                      << "; precision=" << (registry.is_fp16 ? "fp16" : "fp32")
                      << "; compatibility=structural-and-vulkan" << '\n';
            return registry;
        } catch (const std::exception& e) {
            throw backend::error("Unable to build shader registry", e);
        }
    }
#ifdef FGVK_TESTING_RENDERDOC
    /// load RenderDoc integration
    std::optional<RENDERDOC_API_1_6_0> loadRenderDocIntegration() {
        void* module = dlopen("librenderdoc.so", RTLD_NOW | RTLD_NOLOAD);
        if (!module)
            return std::nullopt;

        auto renderdocGetAPI = reinterpret_cast<pRENDERDOC_GetAPI>(
            dlsym(module, "RENDERDOC_GetAPI"));
        if (!renderdocGetAPI)
            return std::nullopt;

        RENDERDOC_API_1_6_0* api{};
        renderdocGetAPI(eRENDERDOC_API_Version_1_6_0, reinterpret_cast<void**>(&api));
        if (!api)
            return std::nullopt;

        return *api;
    }
#endif
}

InstanceImpl::InstanceImpl(vk::PhysicalDeviceSelector selectPhysicalDevice,
            const std::filesystem::path& shaderDllPath,
            bool allowLowPrecision, Algorithm algorithm)
        : owned(std::in_place, createVulkanInstance(selectPhysicalDevice)) {
    const bool fp16 = allowLowPrecision && owned->supportsFP16();
    if (algorithm == Algorithm::OpticalFlow)
        opticalShaders.emplace(*owned, fp16);
    else
        shaders.emplace(createShaderRegistry(*owned, shaderDllPath, fp16));
#ifdef FGVK_TESTING_RENDERDOC
    this->renderdoc = loadRenderDocIntegration();
#endif
    std::clog << "framegen-vulkan: robustImageAccess2 "
        << (owned->supportsRobustImageAccess2() ? "enabled" : "unavailable")
        << '\n';
    // The optical-flow shaders are built later and save the cache themselves.
    if (shaders) owned->persistPipelineCache(); // will silently fail
}

namespace {
    /// a command pool on the device's queue family, owned by the attached instance
    ls::owned_ptr<VkCommandPool> createAttachedCommandPool(const vk::Vulkan& vk) {
        const VkCommandPoolCreateInfo info{
            .sType = VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO,
            .flags = VK_COMMAND_POOL_CREATE_RESET_COMMAND_BUFFER_BIT,
            .queueFamilyIndex = vk.queueFamilyIndex(),
        };
        VkCommandPool pool{};
        const auto res = vk.df().CreateCommandPool(vk.dev(), &info, VK_NULL_HANDLE, &pool);
        if (res != VK_SUCCESS)
            throw ls::vulkan_error(res, "vkCreateCommandPool() failed for the attached backend");
        return ls::owned_ptr<VkCommandPool>(new VkCommandPool(pool),
            [device = vk.dev(), destroy = vk.df().DestroyCommandPool](VkCommandPool& handle) {
                destroy(device, handle, VK_NULL_HANDLE);
            });
    }
}

InstanceImpl::InstanceImpl(const vk::Vulkan& device,
            const std::filesystem::path& shaderDllPath,
            bool allowLowPrecision, Algorithm algorithm)
        : borrowed(&device),
        attachedPool(createAttachedCommandPool(device)) {
    const bool fp16 = allowLowPrecision && device.supportsFP16();
    if (algorithm == Algorithm::OpticalFlow)
        opticalShaders.emplace(device, fp16);
    else
        shaders.emplace(createShaderRegistry(device, shaderDllPath, fp16));
#ifdef FGVK_TESTING_RENDERDOC
    this->renderdoc = loadRenderDocIntegration();
#endif
}

Context& Instance::openContext(std::pair<int, int> sourceFds, const std::vector<int>& destFds,
        int syncFd, uint32_t width, uint32_t height,
        const FrameEncoding encoding, float flow, bool perf, uint32_t outputSets) {
    // Take the complete batch before any operation that can fail. Individual
    // import wrappers consume their descriptor even on failure; unattempted
    // descriptors remain here until construction succeeds or unwinds.
    const std::array sourceDescriptors{sourceFds.first, sourceFds.second};
    ls::FileDescriptorScope sourceScope{sourceDescriptors};
    ls::FileDescriptorScope destinationScope{destFds};
    ls::FileDescriptorScope syncScope{{&syncFd, 1}};
    if (this->m_impl->attached())
        throw backend::error("descriptor openContext needs a detached instance; use the same-device overload");
    this->collectRetiredContexts();
    if (this->m_retiredContexts.size() >= maximumRetiredContextCount) {
        throw backend::error(
            "Too many frame-generation contexts are still retiring"
        );
    }
    const VkExtent2D extent{ width, height };
    auto context = std::make_unique<ContextImpl>(*this->m_impl,
        sourceScope, destinationScope, syncScope,
        extent, encoding, flow, perf, outputSets
    );
    if (usesHdrModel(encoding)) {
        std::clog << "framegen-vulkan: HDR generation: encoding="
            << (requiresPqConversion(encoding) ? "hdr10-pq" : "scrgb-linear")
            << " pq_conversion=" << requiresPqConversion(encoding) << '\n';
    }
    auto* result = this->m_contexts.emplace_back(std::move(context)).get();
    return *result;
}

Instance::Instance(const vk::Vulkan& device,
        const std::filesystem::path& shaderDllPath,
        bool allowLowPrecision, Algorithm algorithm)
    : m_impl(std::make_unique<InstanceImpl>(device, shaderDllPath, allowLowPrecision, algorithm)) {}

bool Instance::attached() const {
    return this->m_impl->attached();
}

Context& Instance::openContext(std::pair<VkImage, VkImage> sources,
        std::span<const VkImage> destinations, VkSemaphore timeline,
        uint32_t width, uint32_t height,
        const FrameEncoding encoding, float flow, bool perf, uint32_t outputSets) {
    if (!this->m_impl->attached())
        throw backend::error("same-device openContext needs an attached instance");
    if (sources.first == VK_NULL_HANDLE || sources.second == VK_NULL_HANDLE ||
            timeline == VK_NULL_HANDLE ||
            std::ranges::find(destinations, VK_NULL_HANDLE) != destinations.end())
        throw backend::error("same-device exchange has a null image or timeline");
    this->collectRetiredContexts();
    if (this->m_retiredContexts.size() >= maximumRetiredContextCount) {
        throw backend::error(
            "Too many frame-generation contexts are still retiring"
        );
    }
    const VkExtent2D extent{ width, height };
    const ContextExchange exchange{
        .attached = true,
        .sources = sources,
        .destinations = destinations,
        .timeline = timeline,
        .outputSets = outputSets,
    };
    auto context = std::make_unique<ContextImpl>(*this->m_impl, exchange,
        extent, encoding, flow, perf
    );
    if (usesHdrModel(encoding)) {
        std::clog << "framegen-vulkan: HDR generation: encoding="
            << (requiresPqConversion(encoding) ? "hdr10-pq" : "scrgb-linear")
            << " pq_conversion=" << requiresPqConversion(encoding) << '\n';
    }
    auto* attachedResult = this->m_contexts.emplace_back(std::move(context)).get();
    return *attachedResult;
}

void Instance::collectRetiredContexts() {
    std::erase_if(this->m_retiredContexts,
        [](const std::unique_ptr<ContextImpl>& context) {
            try {
                return context->waitForIdle(0);
            } catch (const std::exception& e) {
                std::cerr << "framegen-vulkan: unable to poll a retired backend context: "
                          << e.what() << '\n';
                return false;
            }
        });
}

void Instance::closeContext(const Context& context) {
    this->collectRetiredContexts();
    auto it = std::ranges::find_if(this->m_contexts,
        [context = &context](const std::unique_ptr<ContextImpl>& ctx) {
            return ctx.get() == context;
        });
    if (it == this->m_contexts.end())
        throw backend::error("attempted to close unknown context",
            std::runtime_error("no such context"));

    if (this->m_impl->attached()) {
        // The caller destroys the images this context borrows right after closing it, so a busy
        // context is waited for here instead of deferred.
        bool reported{false};
        for (;;) {
            try {
                if ((*it)->waitForIdle(previousWorkFenceTimeoutNs))
                    break;
            } catch (const std::exception& e) {
                std::cerr << "framegen-vulkan: unable to wait for an inline backend context: "
                          << e.what() << '\n';
                break;
            }
            if (!reported) {
                std::cerr << "framegen-vulkan: inline backend context still busy; waiting for it to retire\n";
                reported = true;
            }
        }
        {
            // The erased context frees its command buffers into the attached pool.
            const std::lock_guard poolLock(this->m_impl->commandPoolLock());
            this->m_contexts.erase(it);
        }
        return;
    }

    try {
        if ((*it)->waitForIdle(previousWorkFenceTimeoutNs)) {
            this->m_contexts.erase(it);
            return;
        }
    } catch (const std::exception& e) {
        std::cerr << "framegen-vulkan: unable to wait for backend context retirement: "
                  << e.what() << '\n';
    }

    // Never issue a device-wide indefinite wait while the game is replacing a
    // swapchain. Keep the exceptional in-flight context alive and reclaim it
    // on a later open/close once its own completion fence signals.
    std::cerr << "framegen-vulkan: backend context did not retire within "
              << previousWorkFenceTimeout.count() << " ms; "
                 "deferring resource destruction\n";
    this->m_retiredContexts.push_back(std::move(*it));
    this->m_contexts.erase(it);
}

Instance::~Instance() = default;

// leaking shenanigans

namespace {
    bool leaking{false}; // NOLINT (global variable)
}

InstanceImpl::~InstanceImpl() {
    // No background build may outlive the device or see it move.
    if (this->opticalShaders) this->opticalShaders->stopWarming();
    // A borrowed device belongs to the application: it is neither leaked nor destroyed here.
    if (!leaking || !this->owned) return;

    try {
        new vk::Vulkan(std::move(*this->owned));
    } catch (...) {
        std::cerr << "framegen-vulkan: failed to leak Vulkan instance\n";
    }

}

void backend::makeLeaking() {
    leaking = true;
}
