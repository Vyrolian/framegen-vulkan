// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
// Attached provider ABI. All Vulkan handles in Attach are borrowed.
#include <fgvk-backend/fgvk.hpp>
#include <fgvk-common/helpers/errors.hpp>
#include <fgvk-common/vulkan/vulkan.hpp>

#include <cstdio>
#include <cstring>
#include <filesystem>
#include <memory>

namespace {
struct Attach {
    uint32_t size, family;
    VkQueue queue;
    VkInstance instance;
    VkPhysicalDevice physical;
    VkDevice device;
    PFN_vkGetInstanceProcAddr instanceProc;
    PFN_vkGetDeviceProcAddr deviceProc;
    PFN_vkSetDeviceLoaderData setData;
    VkImage sources[2];
    VkImage destinations[12];
    VkSemaphore timeline;
    VkExtent2D extent;
    uint32_t capacity, sets;
    float flow;
    uint32_t performance;
};

struct Parameters {
    uint32_t size, encoding, shaderFloat16, allowFp16, algorithm;
    const char* dll;
    size_t dllSize;
};

using fgvk::backend::Algorithm;
using fgvk::backend::FrameEncoding;

// These numeric tags belong to the probe ABI, independent of provider enum values.
std::optional<FrameEncoding> encoding(uint32_t tag) {
    switch (tag) {
    case 0: return FrameEncoding::Sdr8;
    case 1: return FrameEncoding::SdrHighPrecision;
    case 2: return FrameEncoding::ScRgbLinear;
    case 3: return FrameEncoding::Hdr10Pq;
    default: return std::nullopt;
    }
}

vk::Vulkan& configure(vk::Vulkan& wrapper, const Parameters& p) {
    if (p.algorithm == 2) wrapper.enableSleet();
    return wrapper;
}

struct Attached {
    VkDevice device;
    uint32_t family, capacity, sets;
    std::filesystem::path dll;
    vk::Vulkan wrapper;
    fgvk::backend::Instance provider;
    fgvk::backend::Context& context;
    bool failed{}, mayAbandon{};

    Attached(const Attach& a, const Parameters& p, FrameEncoding format,
             const vk::VulkanInstanceFuncs& funcs)
        : device(a.device), family(a.family), capacity(a.capacity), sets(a.sets),
          dll(p.dll ? std::filesystem::path(p.dll, p.dll + p.dllSize) : std::filesystem::path{}),
          wrapper(a.instance, device, a.physical, funcs,
                  vk::initVulkanDeviceFuncs(funcs, device, false, false), family, false, false,
                  a.setData ? std::optional{a.setData} : std::nullopt,
                  std::nullopt, p.shaderFloat16 != 0),
          provider(configure(wrapper, p), dll, p.allowFp16 != 0,
                   p.algorithm != 1 ? Algorithm::OpticalFlow : Algorithm::Lossless),
          context(provider.openContext({a.sources[0], a.sources[1]},
                     std::span(a.destinations, capacity * sets), a.timeline,
                     a.extent.width, a.extent.height, format,
                     a.flow, a.performance != 0, sets)) {}
};

template<class F>
VkResult protect(F operation) noexcept {
    try {
        return operation();
    } catch (const std::bad_alloc&) {
        return VK_ERROR_OUT_OF_HOST_MEMORY;
    } catch (const ls::vulkan_error& e) {
        std::fprintf(stderr, "framegen-vulkan: attached probe failed (%s)\n", e.what());
        const auto status = e.error();
        return status < VK_SUCCESS ? status : VK_ERROR_UNKNOWN;
    } catch (const std::exception& e) {
        std::fprintf(stderr, "framegen-vulkan: attached probe failed (%s)\n", e.what());
    } catch (...) {
        std::fputs("framegen-vulkan: attached probe failed\n", stderr);
    }
    return VK_ERROR_UNKNOWN;
}
} // namespace

#define EXPORT extern "C" __attribute__((visibility("default")))

EXPORT VkResult fgvk_attach_v2(const Attach* a, const Parameters* p, Attached** out) noexcept {
    if (!out) return VK_ERROR_INITIALIZATION_FAILED;
    *out = nullptr;
    if (!a || a->size != sizeof(Attach) || !p || p->size != sizeof(Parameters) ||
        !a->queue || !a->instanceProc || !a->deviceProc || !a->instance || !a->physical || !a->device ||
        !a->timeline || !a->extent.width || !a->extent.height || !a->sources[0] || !a->sources[1] ||
        !a->capacity || a->capacity > 4 || !a->sets || a->sets > 3 ||
        !(a->flow >= 1 && a->flow <= 4) || a->performance > 1 ||
        p->shaderFloat16 > 1 || p->allowFp16 > 1 || p->algorithm > 2)
        return VK_ERROR_INITIALIZATION_FAILED;
    for (uint32_t i = 0; i < a->capacity * a->sets; ++i)
        if (!a->destinations[i]) return VK_ERROR_INITIALIZATION_FAILED;
    const auto format = encoding(p->encoding);
    if (!format || (p->algorithm != 1 && (p->dll || p->dllSize)) ||
        (p->algorithm == 1 && (!p->dll || !p->dllSize || std::memchr(p->dll, 0, p->dllSize))))
        return VK_ERROR_INITIALIZATION_FAILED;
    if (p->allowFp16 && !p->shaderFloat16) return VK_ERROR_FEATURE_NOT_PRESENT;

    return protect([&] {
        vk::PresentQueueScope scope(a->device, a->family, a->queue);
        auto funcs = vk::initVulkanInstanceFuncs(a->instance, a->instanceProc, false);
        funcs.GetDeviceProcAddr = a->deviceProc;
        *out = new Attached(*a, *p, *format, funcs);
        return VK_SUCCESS;
    });
}

EXPORT VkResult fgvk_schedule_v2(Attached* h, VkQueue queue, const float* samples,
                                 uint32_t count, uint32_t set) noexcept {
    if (!h || h->failed || !queue) return VK_ERROR_INITIALIZATION_FAILED;
    h->failed = true;
    if (set >= h->sets || count > h->capacity || (count && !samples)) {
        h->mayAbandon = true;
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    return protect([&] {
        vk::PresentQueueScope scope(h->device, h->family, queue);
        try {
            if (count)
                h->provider.scheduleFrames(h->context, std::span(samples, count), set);
            else
                h->provider.scheduleFrameHistory(h->context);
        } catch (const std::exception&) {
            // Only this exception path marks partially submitted contexts
            // broken. abandonSourceFrame then rejects them without advancing.
            h->mayAbandon = true;
            throw;
        }
        h->failed = false;
        return VK_SUCCESS;
    });
}

EXPORT VkResult fgvk_abandon_v2(Attached* h) noexcept {
    if (!h || !h->mayAbandon) return VK_ERROR_INITIALIZATION_FAILED;
    h->mayAbandon = false;
    return protect([&] {
        h->provider.abandonSourceFrame(h->context);
        h->failed = false;
        return VK_SUCCESS;
    });
}

EXPORT VkResult fgvk_ready_v2(Attached* h) noexcept {
    if (!h) return VK_ERROR_INITIALIZATION_FAILED;
    return protect([&] {
        return h->provider.contextReady(h->context) ? VK_SUCCESS : VK_NOT_READY;
    });
}

EXPORT VkResult fgvk_close_v2(Attached* h) noexcept {
    if (!h) return VK_ERROR_INITIALIZATION_FAILED;
    return protect([&] {
        std::unique_ptr<Attached> owner(h);
        // The caller has drained both private queues. A broken batch can
        // have a reset fence whose submit failed. Let the sole owning
        // Instance destroy that context without waiting for this fence.
        if (!h->failed) h->provider.closeContext(h->context);
        return VK_SUCCESS;
    });
}
