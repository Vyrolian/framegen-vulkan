// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
// Probe-only ABI. All Vulkan handles in Attach are borrowed.
#include <fgvk-backend/fgvk.hpp>
#include <fgvk-common/helpers/errors.hpp>
#include <fgvk-common/vulkan/vulkan.hpp>

#include <cstdio>
#include <memory>

namespace {
struct Attach {
    uint32_t size, family;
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

struct Attached {
    VkDevice device;
    uint32_t family, capacity, sets;
    vk::Vulkan wrapper;
    fgvk::backend::Instance provider;
    fgvk::backend::Context& context;

    Attached(const Attach& a, const vk::VulkanInstanceFuncs& funcs)
        : device(a.device), family(a.family), capacity(a.capacity), sets(a.sets),
          wrapper(a.instance, device, a.physical, funcs,
                  vk::initVulkanDeviceFuncs(funcs, device, false, false), family, false, false,
                  a.setData ? std::optional{a.setData} : std::nullopt),
          provider(wrapper, {}, false, fgvk::backend::Algorithm::OpticalFlow),
          context(provider.openContext({a.sources[0], a.sources[1]},
                     std::span(a.destinations, capacity * sets), a.timeline,
                     a.extent.width, a.extent.height, fgvk::backend::FrameEncoding::Sdr8,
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

EXPORT VkResult fgvk_attach_v1(const Attach* a, Attached** out) noexcept {
    if (!out) return VK_ERROR_INITIALIZATION_FAILED;
    *out = nullptr;
    if (!a || a->size != sizeof(Attach) || !a->instanceProc || !a->deviceProc ||
        !a->capacity || a->capacity > 4 || !a->sets || a->sets > 3 ||
        !(a->flow >= 1 && a->flow <= 4) || a->performance > 1)
        return VK_ERROR_INITIALIZATION_FAILED;

    return protect([&] {
        auto funcs = vk::initVulkanInstanceFuncs(a->instance, a->instanceProc, false);
        funcs.GetDeviceProcAddr = a->deviceProc;
        *out = new Attached(*a, funcs);
        return VK_SUCCESS;
    });
}

EXPORT VkResult fgvk_schedule_v1(Attached* h, VkQueue queue, const float* samples,
                                 uint32_t count, uint32_t set) noexcept {
    if (!h || !queue || set >= h->sets || count > h->capacity || (count && !samples))
        return VK_ERROR_INITIALIZATION_FAILED;

    return protect([&] {
        vk::PresentQueueScope scope(h->device, h->family, queue);
        if (count)
            h->provider.scheduleFrames(h->context, std::span(samples, count), set);
        else
            h->provider.scheduleFrameHistory(h->context);
        return VK_SUCCESS;
    });
}

EXPORT VkResult fgvk_abandon_v1(Attached* h) noexcept {
    return protect([&] {
        h->provider.abandonSourceFrame(h->context);
        return VK_SUCCESS;
    });
}

EXPORT VkResult fgvk_ready_v1(Attached* h) noexcept {
    return protect([&] {
        return h->provider.contextReady(h->context) ? VK_SUCCESS : VK_NOT_READY;
    });
}

EXPORT VkResult fgvk_close_v1(Attached* h) noexcept {
    return protect([&] {
        std::unique_ptr<Attached> owner(h);
        h->provider.closeContext(h->context);
        return VK_SUCCESS;
    });
}
