/* SPDX-License-Identifier: GPL-3.0-or-later */
#ifdef FGVK_WAYLAND_DMABUF
#include "dma_output.hpp"
#include "fgvk-common/helpers/errors.hpp"
#include "fgvk-common/vulkan/vulkan.hpp"
#include <algorithm>
#include <array>
#include <cerrno>
#include <chrono>
#include <cstdlib>
#include <cstring>
#include <iostream>
#include <mutex>
#include <string>
#include <thread>
#include <unordered_map>
#include <unordered_set>
#include <sys/stat.h>
#include <sys/sysmacros.h>
#include "dma_barrier.hpp"
#include <wayland-client.h>
#include <xf86drm.h>
#include <drm_fourcc.h>
#include <fcntl.h>
#include <unistd.h>
#include "linux-dmabuf-v1.h"
#include "linux-drm-syncobj-v1.h"
#include "tearing-control-v1.h"
#ifdef FGVK_WAYLAND_COMMIT_TIMING
#include "dma_timer.hpp"
#endif

namespace dma {
bool enabled() noexcept {
    static const bool allowed = [] {
        const auto* setting = std::getenv("FGVK_DMABUF");
        return !setting || std::strcmp(setting, "0") != 0;
    }();
    return allowed;
}

// One-plane uncompressed NVIDIA block-linear layout. Require agreement
// between Vulkan and the compositor before taking ownership of a surface.
constexpr uint64_t modifier = 0x0300000000606015ULL;
constexpr auto memoryType = VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT;
constexpr auto syncType = VK_EXTERNAL_SEMAPHORE_HANDLE_TYPE_SYNC_FD_BIT;
inline void check(bool ok, const char* message) {
    if (!ok)
        throw std::runtime_error(message);
}
inline void require(VkResult r, const char* message) {
    if (r != VK_SUCCESS)
        throw ls::vulkan_error(r, message);
}

struct Window {
    VkInstance instance{};
    PFN_vkGetInstanceProcAddr gpa{};
    wl_display* display{};
    wl_surface* target{};
    wl_surface* dummy{};
    VkSurfaceKHR shadow{};
    wl_event_queue* events{};
    wl_registry* registry{};
    wl_compositor* compositor{};
    zwp_linux_dmabuf_v1* dm{};
    wp_linux_drm_syncobj_manager_v1* manager{};
    wp_linux_drm_syncobj_surface_v1* sync{};
    wp_tearing_control_manager_v1* tearingManager{};
    wp_tearing_control_v1* tearing{};
#ifdef FGVK_WAYLAND_COMMIT_TIMING
    SurfaceTimer timing;
#endif
    bool rgba{}, bgra{}, native{};
    dev_t renderNode{};
    int drm = -1;
    std::mutex mutex;

    static void global(void* data, wl_registry* r, uint32_t id, const char* name, uint32_t version) {
        auto& self = *static_cast<Window*>(data);
#define DMA_BIND(member, iface, ver)                                                                         \
    if (!self.member && version >= ver && std::strcmp(name, #iface) == 0)                                    \
    self.member = static_cast<iface*>(wl_registry_bind(r, id, &iface##_interface, ver))
#ifdef FGVK_WAYLAND_COMMIT_TIMING
        self.timing.global(r, id, name);
#endif
        DMA_BIND(compositor, wl_compositor, 4);
        DMA_BIND(manager, wp_linux_drm_syncobj_manager_v1, 1);
        DMA_BIND(tearingManager, wp_tearing_control_manager_v1, 1);
        if (!self.dm && version >= 3 && !std::strcmp(name, "zwp_linux_dmabuf_v1")) {
            self.dm =
                static_cast<zwp_linux_dmabuf_v1*>(wl_registry_bind(r, id, &zwp_linux_dmabuf_v1_interface, 3));
            static const zwp_linux_dmabuf_v1_listener listener{
                [](void*, zwp_linux_dmabuf_v1*, uint32_t) {},
                [](void* ptr, zwp_linux_dmabuf_v1*, uint32_t f, uint32_t hi, uint32_t lo) {
                    if (((uint64_t(hi) << 32) | lo) != modifier)
                        return;
                    auto* win = static_cast<Window*>(ptr);
                    if (f == DRM_FORMAT_XBGR8888)
                        win->rgba = true;
                    if (f == DRM_FORMAT_XRGB8888)
                        win->bgra = true;
                }};
            zwp_linux_dmabuf_v1_add_listener(self.dm, &listener, data);
        }
#undef DMA_BIND
    }
    void roundtrip() { check(wl_display_roundtrip_queue(display, events) >= 0, "DMA-BUF Wayland roundtrip"); }
    void setup(dev_t node) {
        check(wl_proxy_get_version(reinterpret_cast<wl_proxy*>(target)) >= 4, "Wayland surface too old");
        renderNode = node;
        const auto path = "/dev/dri/renderD" + std::to_string(minor(node));
        drm = open(path.c_str(), O_RDWR | O_CLOEXEC);
        struct stat st{};
        check(drm >= 0 && !fstat(drm, &st) && S_ISCHR(st.st_mode) && st.st_rdev == node,
              "DMA-BUF render node");
        events = wl_display_create_queue(display);
        check(events != nullptr, "Wayland private queue");
        auto* wrapper = static_cast<wl_display*>(wl_proxy_create_wrapper(display));
        check(wrapper != nullptr, "Wayland display wrapper");
        wl_proxy_set_queue(reinterpret_cast<wl_proxy*>(wrapper), events);
        registry = wl_display_get_registry(wrapper);
        wl_proxy_wrapper_destroy(wrapper);
        static const wl_registry_listener listener{global, [](void*, wl_registry*, uint32_t) {}};
        check(registry && wl_registry_add_listener(registry, &listener, this) == 0, "Wayland registry");
        roundtrip();
        roundtrip();
        check(compositor && manager && dm && tearingManager, "Wayland DMA-BUF protocols unavailable");
        dummy = wl_compositor_create_surface(compositor);
        const VkWaylandSurfaceCreateInfoKHR ci{
            .sType = VK_STRUCTURE_TYPE_WAYLAND_SURFACE_CREATE_INFO_KHR, .display = display, .surface = dummy};
        auto createSurface =
            reinterpret_cast<PFN_vkCreateWaylandSurfaceKHR>(gpa(instance, "vkCreateWaylandSurfaceKHR"));
        check(dummy && createSurface, "DMA-BUF private Vulkan surface");
        require(createSurface(instance, &ci, nullptr, &shadow), "DMA-BUF private surface creation");
    }
    void activate() {
        if (sync)
            return;
        sync = wp_linux_drm_syncobj_manager_v1_get_surface(manager, target);
        tearing = wp_tearing_control_manager_v1_get_tearing_control(tearingManager, target);
        check(sync && tearing, "DMA-BUF explicit sync / async hint");
#ifdef FGVK_WAYLAND_COMMIT_TIMING
        timing.activate(target);
#endif
        wp_tearing_control_v1_set_presentation_hint(tearing, WP_TEARING_CONTROL_V1_PRESENTATION_HINT_ASYNC);
        roundtrip();
    }
    ~Window() {
#ifdef FGVK_WAYLAND_COMMIT_TIMING
        timing.destroy();
#endif
        if (shadow)
            reinterpret_cast<PFN_vkDestroySurfaceKHR>(gpa(instance, "vkDestroySurfaceKHR"))(instance, shadow,
                                                                                            nullptr);
        if (tearing)
            wp_tearing_control_v1_destroy(tearing);
        if (sync)
            wp_linux_drm_syncobj_surface_v1_destroy(sync);
        if (dummy)
            wl_surface_destroy(dummy);
        if (tearingManager)
            wp_tearing_control_manager_v1_destroy(tearingManager);
        if (manager)
            wp_linux_drm_syncobj_manager_v1_destroy(manager);
        if (dm)
            zwp_linux_dmabuf_v1_destroy(dm);
        if (compositor)
            wl_compositor_destroy(compositor);
        if (registry)
            wl_registry_destroy(registry);
        if (events)
            wl_event_queue_destroy(events);
        if (drm >= 0)
            close(drm);
    }
};
struct Output;
struct Registry {
    std::mutex lock;
    std::unordered_map<VkSurfaceKHR, std::shared_ptr<Window>> windows;
    std::unordered_map<VkSwapchainKHR, std::shared_ptr<Output>> outputs;
    std::unordered_set<VkImage> images;
};
// No callbacks into a possibly disconnected display from DSO finalizers.
inline Registry& state() {
    static auto* registry = new Registry;
    return *registry;
}
void remember(VkSurfaceKHR key, VkInstance instance, const VkWaylandSurfaceCreateInfoKHR& ci,
              PFN_vkGetInstanceProcAddr gpa) {
    std::lock_guard lock(state().lock);
    for (auto& [id, w] : state().windows) {
        if (w->display == ci.display && w->target == ci.surface && w->instance == instance) {
            auto shared = w;
            state().windows.emplace(key, shared);
            return;
        }
    }
    auto w = std::make_shared<Window>();
    w->instance = instance;
    w->gpa = gpa;
    w->target = ci.surface;
    w->display = ci.display;
    state().windows.emplace(key, w);
}
Binding binding(VkSurfaceKHR key) {
    Surface w;
    {
        std::lock_guard lock(state().lock);
        const auto it = state().windows.find(key);
        if (it == state().windows.end())
            return Binding::Native;
        w = it->second;
    }
    std::lock_guard guard(w->mutex);
    if (w->shadow) return Binding::Dmabuf;
    return w->native ? Binding::Native : Binding::Unbound;
}
bool candidate(VkSurfaceKHR key, VkInstance instance) {
    Surface w;
    {
        std::lock_guard lock(state().lock);
        const auto it = state().windows.find(key);
        if (it == state().windows.end() || it->second->instance != instance)
            return false;
        w = it->second;
    }
    std::lock_guard guard(w->mutex);
    return !w->native && wl_proxy_get_version(reinterpret_cast<wl_proxy*>(w->target)) >= 4;
}
void forget(VkSurfaceKHR key) {
    std::shared_ptr<Window> old;
    std::lock_guard lock(state().lock);
    if (auto node = state().windows.extract(key))
        old = std::move(node.mapped());
}
static dev_t renderDevice(const vk::Vulkan& vk, const VkSwapchainCreateInfoKHR& info) {
    VkPhysicalDeviceDrmPropertiesEXT drm{.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_DRM_PROPERTIES_EXT};
    VkPhysicalDeviceProperties2 props{.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PROPERTIES_2, .pNext = &drm};
    vk.fi().GetPhysicalDeviceProperties2(vk.physdev(), &props);
    check(drm.hasRender && drm.renderMajor >= 0 && drm.renderMinor >= 0, "No DRM render node");

    VkPhysicalDeviceImageDrmFormatModifierInfoEXT tiling{
        .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_IMAGE_DRM_FORMAT_MODIFIER_INFO_EXT,
        .drmFormatModifier = modifier,
        .sharingMode = VK_SHARING_MODE_EXCLUSIVE};
    VkPhysicalDeviceExternalImageFormatInfo external{
        .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_EXTERNAL_IMAGE_FORMAT_INFO,
        .pNext = &tiling,
        .handleType = memoryType};
    VkPhysicalDeviceImageFormatInfo2 request{.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_IMAGE_FORMAT_INFO_2,
                                             .pNext = &external,
                                             .format = info.imageFormat,
                                             .type = VK_IMAGE_TYPE_2D,
                                             .tiling = VK_IMAGE_TILING_DRM_FORMAT_MODIFIER_EXT,
                                             .usage = VK_IMAGE_USAGE_TRANSFER_DST_BIT};
    VkExternalImageFormatProperties exportInfo{.sType = VK_STRUCTURE_TYPE_EXTERNAL_IMAGE_FORMAT_PROPERTIES};
    VkImageFormatProperties2 result{.sType = VK_STRUCTURE_TYPE_IMAGE_FORMAT_PROPERTIES_2,
                                    .pNext = &exportInfo};
    check(vk.fi().GetPhysicalDeviceImageFormatProperties2 &&
              vk.fi().GetPhysicalDeviceImageFormatProperties2(vk.physdev(), &request, &result) ==
                  VK_SUCCESS &&
              (exportInfo.externalMemoryProperties.externalMemoryFeatures &
               VK_EXTERNAL_MEMORY_FEATURE_EXPORTABLE_BIT) &&
              info.imageExtent.width <= result.imageFormatProperties.maxExtent.width &&
              info.imageExtent.height <= result.imageFormatProperties.maxExtent.height,
          "No compatible DMA-BUF export");
    return makedev(static_cast<unsigned>(drm.renderMajor), static_cast<unsigned>(drm.renderMinor));
}

unsigned commitLeadUs(const Surface& win) {
#ifdef FGVK_WAYLAND_COMMIT_TIMING
    return win ? win->timing.leadUs() : 0;
#else
    (void)win;
    return 0;
#endif
}
VkSurfaceKHR shadow(const Surface& win) { return win->shadow; }

Surface select(VkSurfaceKHR key, bool eligible, const vk::Vulkan& vk, const VkSwapchainCreateInfoKHR& info) {
    std::shared_ptr<Window> w;
    {
        std::lock_guard lock(state().lock);
        auto it = state().windows.find(key);
        if (it == state().windows.end())
            return {};
        w = it->second;
    }
    std::lock_guard guard(w->mutex);
    if (!eligible || w->native) {
        check(!w->shadow, "Can't mix driver and DMA-BUF on the same live surface");
        w->native = true;
        return {};
    }
    const auto node = renderDevice(vk, info);
    if (!w->shadow)
        w->setup(node);
    check(w->renderNode == node, "Changed DRM device");
    check(info.imageFormat == VK_FORMAT_R8G8B8A8_UNORM ? w->rgba : w->bgra,
          "Wayland DMA-BUF format unsupported");
    return w;
}
bool exported(VkImage im) {
    std::lock_guard lock(state().lock);
    return state().images.contains(im);
}
struct Timeline {
    uint32_t handle{};
    wp_linux_drm_syncobj_timeline_v1* proxy{};
    void init(Window& w) {
        check(!drmSyncobjCreate(w.drm, 0, &handle), "DRM create timeline");
        int fd = -1;
        check(!drmSyncobjHandleToFD(w.drm, handle, &fd), "DRM timeline fd");
        proxy = wp_linux_drm_syncobj_manager_v1_import_timeline(w.manager, fd);
        close(fd);
        check(proxy != nullptr, "Wayland import timeline");
    }
    void destroy(Window& w) {
        if (proxy)
            wp_linux_drm_syncobj_timeline_v1_destroy(proxy);
        if (handle)
            drmSyncobjDestroy(w.drm, handle);
    }
};
struct Slot {
    VkImage image{};
    VkDeviceMemory memory{};
    VkSemaphore done{};
    VkSemaphore completed{};
    wl_buffer* buffer{};
    Timeline ready, release;
    uint64_t point{};
    bool acquired{};

    VkResult waitWriter(VkDevice device, const vk::VulkanDeviceFuncs& df, uint64_t timeout) const {
        const VkSemaphoreWaitInfo wait{.sType = VK_STRUCTURE_TYPE_SEMAPHORE_WAIT_INFO,
            .semaphoreCount = 1, .pSemaphores = &completed, .pValues = &point};
        return df.WaitSemaphoresKHR(device, &wait, timeout);
    }
};
struct Output {
    std::shared_ptr<Window> w;
    VkDevice dev;
    VkQueue compute;
    vk::VulkanDeviceFuncs df;
    VkExtent2D extent;
    std::vector<Slot> slots;
    uint32_t binary{};
    uint32_t head{};
    uint64_t frames{}, reuses{}, busy{};
    std::mutex mutex;
    PFN_vkImportFenceFdKHR importFence{};
    bool failed{};

    Output(std::shared_ptr<Window> win, const vk::Vulkan& vk, VkQueue queue, VkExtent2D size, size_t n)
        : w(std::move(win)), dev(vk.dev()), compute(queue), df(vk.df()), extent(size), slots(n) {}
    void init(VkPhysicalDevice gpu, const vk::VulkanInstanceFuncs& fi, VkFormat format) {
        auto layout = reinterpret_cast<PFN_vkGetImageSubresourceLayout>(
            fi.GetDeviceProcAddr(dev, "vkGetImageSubresourceLayout"));
        importFence =
            reinterpret_cast<PFN_vkImportFenceFdKHR>(fi.GetDeviceProcAddr(dev, "vkImportFenceFdKHR"));
        check(layout && importFence && df.ImportSemaphoreFdKHR && df.GetMemoryFdKHR && df.GetSemaphoreFdKHR,
              "DMA-BUF missing fd functions");
        VkPhysicalDeviceMemoryProperties mem{};
        fi.GetPhysicalDeviceMemoryProperties(gpu, &mem);
        check(!drmSyncobjCreate(w->drm, 0, &binary), "DRM binary syncobj");
        std::lock_guard guard(w->mutex);
        for (auto& b : slots) {
            VkImageDrmFormatModifierListCreateInfoEXT mods{
                .sType = VK_STRUCTURE_TYPE_IMAGE_DRM_FORMAT_MODIFIER_LIST_CREATE_INFO_EXT,
                .drmFormatModifierCount = 1,
                .pDrmFormatModifiers = &modifier};
            VkExternalMemoryImageCreateInfo ext{.sType = VK_STRUCTURE_TYPE_EXTERNAL_MEMORY_IMAGE_CREATE_INFO,
                                                .pNext = &mods,
                                                .handleTypes = memoryType};
            VkImageCreateInfo ci{.sType = VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO,
                                 .pNext = &ext,
                                 .imageType = VK_IMAGE_TYPE_2D,
                                 .format = format,
                                 .extent = {extent.width, extent.height, 1},
                                 .mipLevels = 1,
                                 .arrayLayers = 1,
                                 .samples = VK_SAMPLE_COUNT_1_BIT,
                                 .tiling = VK_IMAGE_TILING_DRM_FORMAT_MODIFIER_EXT,
                                 .usage = VK_IMAGE_USAGE_TRANSFER_DST_BIT,
                                 .sharingMode = VK_SHARING_MODE_EXCLUSIVE};
            require(df.CreateImage(dev, &ci, nullptr, &b.image), "DMA-BUF image");
            VkMemoryRequirements req;
            df.GetImageMemoryRequirements(dev, b.image, &req);
            unsigned i = 0;
            while (i < mem.memoryTypeCount &&
                   (!(req.memoryTypeBits & (1u << i)) ||
                    !(mem.memoryTypes[i].propertyFlags & VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT)))
                ++i;
            check(i < mem.memoryTypeCount, "DMA-BUF device memory type");
            VkExportMemoryAllocateInfo em{.sType = VK_STRUCTURE_TYPE_EXPORT_MEMORY_ALLOCATE_INFO,
                                          .handleTypes = memoryType};
            VkMemoryDedicatedAllocateInfo dedicated{
                .sType = VK_STRUCTURE_TYPE_MEMORY_DEDICATED_ALLOCATE_INFO, .pNext = &em, .image = b.image};
            VkMemoryAllocateInfo ai{.sType = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO,
                                    .pNext = &dedicated,
                                    .allocationSize = req.size,
                                    .memoryTypeIndex = i};
            require(df.AllocateMemory(dev, &ai, nullptr, &b.memory), "DMA-BUF allocation");
            require(df.BindImageMemory(dev, b.image, b.memory, 0), "DMA-BUF bind");
            VkImageSubresource sub{VK_IMAGE_ASPECT_MEMORY_PLANE_0_BIT_EXT, 0, 0};
            VkSubresourceLayout plane{};
            layout(dev, b.image, &sub, &plane);
            check(plane.offset <= UINT32_MAX && plane.rowPitch <= UINT32_MAX, "DMA-BUF plane layout");
            VkMemoryGetFdInfoKHR mi{.sType = VK_STRUCTURE_TYPE_MEMORY_GET_FD_INFO_KHR,
                                    .memory = b.memory,
                                    .handleType = memoryType};
            int fd = -1;
            require(df.GetMemoryFdKHR(dev, &mi, &fd), "DMA-BUF export");
            auto* p = zwp_linux_dmabuf_v1_create_params(w->dm);
            if (!p) {
                close(fd);
                throw std::runtime_error("DMA-BUF params");
            }
            static const zwp_linux_buffer_params_v1_listener listener{
                [](void* ptr, zwp_linux_buffer_params_v1*, wl_buffer* result) {
                    static_cast<Slot*>(ptr)->buffer = result;
                },
                [](void*, zwp_linux_buffer_params_v1*) {}};
            zwp_linux_buffer_params_v1_add_listener(p, &listener, &b);
            zwp_linux_buffer_params_v1_add(p, fd, 0, uint32_t(plane.offset), uint32_t(plane.rowPitch),
                                           uint32_t(modifier >> 32), uint32_t(modifier));
            close(fd);
            zwp_linux_buffer_params_v1_create(
                p, int32_t(extent.width), int32_t(extent.height),
                format == VK_FORMAT_R8G8B8A8_UNORM ? DRM_FORMAT_XBGR8888 : DRM_FORMAT_XRGB8888, 0);
            const int imported = wl_display_roundtrip_queue(w->display, w->events);
            zwp_linux_buffer_params_v1_destroy(p);
            check(imported >= 0 && b.buffer, "Wayland rejected DMA-BUF");
            b.ready.init(*w);
            b.release.init(*w);
            VkExportSemaphoreCreateInfo es{.sType = VK_STRUCTURE_TYPE_EXPORT_SEMAPHORE_CREATE_INFO,
                                           .handleTypes = syncType};
            VkSemaphoreCreateInfo si{.sType = VK_STRUCTURE_TYPE_SEMAPHORE_CREATE_INFO, .pNext = &es};
            require(df.CreateSemaphore(dev, &si, nullptr, &b.done), "DMA-BUF semaphore");
            const VkSemaphoreTypeCreateInfo timeline{.sType = VK_STRUCTURE_TYPE_SEMAPHORE_TYPE_CREATE_INFO,
                .semaphoreType = VK_SEMAPHORE_TYPE_TIMELINE};
            si.pNext = &timeline;
            require(df.CreateSemaphore(dev, &si, nullptr, &b.completed), "DMA-BUF completion timeline");
        }
        w->roundtrip();
        w->activate();
    }
    ~Output() {
        for (auto& b : slots) {
            if (b.point)
                b.waitWriter(dev, df, UINT64_MAX);
            if (b.buffer)
                wl_buffer_destroy(b.buffer);
            b.ready.destroy(*w);
            b.release.destroy(*w);
            if (b.done)
                df.DestroySemaphore(dev, b.done, nullptr);
            if (b.completed)
                df.DestroySemaphore(dev, b.completed, nullptr);
            if (b.image)
                df.DestroyImage(dev, b.image, nullptr);
            if (b.memory)
                df.FreeMemory(dev, b.memory, nullptr);
        }
        if (binary)
            drmSyncobjDestroy(w->drm, binary);
        std::cerr << "framegen-vulkan: DMA-BUF commits=" << frames << " reused=" << reuses
                  << " unavailable=" << busy << '\n';
    }
    VkResult acquire(uint64_t timeout, VkSemaphore sem, VkFence fence, uint32_t* index) {
        const auto start = std::chrono::steady_clock::now();
        for (;;) {
            {
                std::lock_guard guard(mutex);
                if (failed || wl_display_get_error(w->display))
                    return VK_ERROR_SURFACE_LOST_KHR;
                for (uint32_t i = 0; i < slots.size(); ++i) {
                    auto j = uint32_t((head + i) % slots.size());
                    auto& b = slots[j];
                    if (b.acquired)
                        continue;
                    if (b.point) {
                        // A discard can release an unsignalled buffer. Check both producers.
                        uint32_t handles[] = {b.ready.handle, b.release.handle};
                        uint64_t points[] = {b.point, b.point};
                        if (drmSyncobjTimelineWait(w->drm, handles, points, 2, 0,
                                                   DRM_SYNCOBJ_WAIT_FLAGS_WAIT_ALL |
                                                       DRM_SYNCOBJ_WAIT_FLAGS_WAIT_FOR_SUBMIT,
                                                   nullptr)) {
                            if (errno == ETIME || errno == EINTR || errno == ETIMEDOUT)
                                continue;
                            return VK_ERROR_SURFACE_LOST_KHR;
                        }
                    }
                    // The DRM waits alone do not order the next Vulkan layout
                    // transition on another queue. Poll the writer even when
                    // the caller supplied its own retirement fence.
                    if (b.point) {
                        const auto result = b.waitWriter(dev, df, 0);
                        if (result == VK_TIMEOUT) continue;
                        if (result != VK_SUCCESS) return result;
                    }
                    if (sem) {
                        VkImportSemaphoreFdInfoKHR si{.sType = VK_STRUCTURE_TYPE_IMPORT_SEMAPHORE_FD_INFO_KHR,
                                                      .semaphore = sem,
                                                      .flags = VK_SEMAPHORE_IMPORT_TEMPORARY_BIT,
                                                      .handleType = syncType,
                                                      .fd = -1};
                        auto r = df.ImportSemaphoreFdKHR(dev, &si);
                        if (r != VK_SUCCESS)
                            return r;
                    }
                    if (fence) {
                        VkImportFenceFdInfoKHR fi{.sType = VK_STRUCTURE_TYPE_IMPORT_FENCE_FD_INFO_KHR,
                                                  .fence = fence,
                                                  .flags = VK_FENCE_IMPORT_TEMPORARY_BIT,
                                                  .handleType = VK_EXTERNAL_FENCE_HANDLE_TYPE_SYNC_FD_BIT,
                                                  .fd = -1};
                        auto r = importFence(dev, &fi);
                        if (r != VK_SUCCESS)
                            return r;
                    }
                    head = uint32_t((j + 1) % slots.size());
                    b.acquired = true;
                    if (b.point)
                        ++reuses;
                    *index = j;
                    return VK_SUCCESS;
                }
                ++busy;
            }
            if (!timeout)
                return VK_NOT_READY;
            auto elapsed =
                std::chrono::duration_cast<std::chrono::nanoseconds>(std::chrono::steady_clock::now() - start)
                    .count();
            if (uint64_t(elapsed) >= timeout)
                return VK_TIMEOUT;
            if (elapsed > 2000000000)
                return VK_ERROR_OUT_OF_DATE_KHR;
            std::this_thread::sleep_for(std::chrono::microseconds(80));
        }
    }
    VkResult present(VkQueue queue, const VkPresentInfoKHR& info) {
        std::lock_guard guard(mutex);
        if (failed || queue != compute || *info.pImageIndices >= slots.size() || info.waitSemaphoreCount > 16)
            return VK_ERROR_OUT_OF_DATE_KHR;
        auto& b = slots[*info.pImageIndices];
        if (!b.acquired)
            return VK_ERROR_OUT_OF_DATE_KHR;
        VkFence appFence{};
        for (auto* h = static_cast<const VkBaseInStructure*>(info.pNext); h; h = h->pNext) {
            if (h->sType == VK_STRUCTURE_TYPE_SWAPCHAIN_PRESENT_FENCE_INFO_EXT) {
                auto* f = reinterpret_cast<const VkSwapchainPresentFenceInfoEXT*>(h);
                if (f->swapchainCount == 1 && f->pFences)
                    appFence = f->pFences[0];
            }
        }
        std::array<VkPipelineStageFlags, 16> stages;
        stages.fill(VK_PIPELINE_STAGE_ALL_COMMANDS_BIT);
        const std::array<VkSemaphore, 2> signals{b.done, b.completed};
        const std::array<uint64_t, 2> values{0, b.point + 1};
        const std::array<uint64_t, 16> binaryWaits{};
        const VkTimelineSemaphoreSubmitInfo timeline{
            .sType = VK_STRUCTURE_TYPE_TIMELINE_SEMAPHORE_SUBMIT_INFO,
            .waitSemaphoreValueCount = info.waitSemaphoreCount,
            .pWaitSemaphoreValues = binaryWaits.data(),
            .signalSemaphoreValueCount = 2,
            .pSignalSemaphoreValues = values.data()};
        VkSubmitInfo submit{.sType = VK_STRUCTURE_TYPE_SUBMIT_INFO,
                            .pNext = &timeline,
                            .waitSemaphoreCount = info.waitSemaphoreCount,
                            .pWaitSemaphores = info.pWaitSemaphores,
                            .pWaitDstStageMask = stages.data(),
                            .signalSemaphoreCount = 2,
                            .pSignalSemaphores = signals.data()};
        // Same private queue lock as both output copies. The fence protects
        // Vulkan waits. Compositor access is tracked separately per slot.
        auto r = df.QueueSubmit(compute, 1, &submit, appFence);
        if (r != VK_SUCCESS)
            return r;
        ++b.point;
        failed = true;
        VkSemaphoreGetFdInfoKHR get{.sType = VK_STRUCTURE_TYPE_SEMAPHORE_GET_FD_INFO_KHR,
                                    .semaphore = b.done,
                                    .handleType = syncType};
        int fd = -1;
        // The submit has consumed the waits. Do not retry the presentation or
        // signal its fence again even if exporting the sync file runs out of memory.
        r = df.GetSemaphoreFdKHR(dev, &get, &fd);
        if (r != VK_SUCCESS)
            return r == VK_ERROR_DEVICE_LOST ? r : VK_ERROR_SURFACE_LOST_KHR;
        if (fd == -1) {
            if (drmSyncobjTimelineSignal(w->drm, &b.ready.handle, &b.point, 1))
                return VK_ERROR_SURFACE_LOST_KHR;
        } else {
            const int imported = drmSyncobjImportSyncFile(w->drm, binary, fd);
            close(fd);
            if (imported || drmSyncobjTransfer(w->drm, b.ready.handle, b.point, binary, 0, 0))
                return VK_ERROR_SURFACE_LOST_KHR;
        }
        {
            std::lock_guard windowGuard(w->mutex);
            if (wl_display_dispatch_queue_pending(w->display, w->events) < 0)
                return VK_ERROR_SURFACE_LOST_KHR;
            wp_linux_drm_syncobj_surface_v1_set_acquire_point(w->sync, b.ready.proxy, uint32_t(b.point >> 32),
                                                              uint32_t(b.point));
            wp_linux_drm_syncobj_surface_v1_set_release_point(w->sync, b.release.proxy,
                                                              uint32_t(b.point >> 32), uint32_t(b.point));
            wl_surface_attach(w->target, b.buffer, 0, 0);
            wl_surface_damage_buffer(w->target, 0, 0, INT32_MAX, INT32_MAX);
#ifdef FGVK_WAYLAND_COMMIT_TIMING
            if (w->timing.timer) w->timing.stamp();
#endif
            wl_surface_commit(w->target);
            if (wl_display_flush(w->display) < 0 && errno != EAGAIN)
                return VK_ERROR_SURFACE_LOST_KHR;
        }
        b.acquired = false;
        failed = false;
        if (!frames++)
            std::cerr << "framegen-vulkan: DMA-BUF active compute=" << queue << " outputs=" << slots.size()
                      << " extent=" << extent.width << 'x' << extent.height << '\n';
        return VK_SUCCESS;
    }
};
static std::shared_ptr<Output> find(VkSwapchainKHR key) {
    std::lock_guard lock(state().lock);
    auto it = state().outputs.find(key);
    return it == state().outputs.end() ? nullptr : it->second;
}
bool active(VkSwapchainKHR key) { return static_cast<bool>(find(key)); }

std::optional<VkResult> acquire(VkSwapchainKHR key, uint64_t timeout, VkSemaphore semaphore, VkFence fence,
                                uint32_t* index) {
    if (auto output = find(key))
        return output->acquire(timeout, semaphore, fence, index);
    return {};
}

// A WSI retry must relinquish both per-surface protocol objects first.
// Never take them away from a live or retained predecessor.
bool fallback(VkSurfaceKHR key) {
    Surface old;
    std::lock_guard lock(state().lock);
    auto it = state().windows.find(key);
    if (it == state().windows.end())
        return false;
    old = it->second;
    for (const auto& [handle, output] : state().outputs)
        if (output->w == old)
            return false;
    std::erase_if(state().windows, [&](const auto& pair) { return pair.second == old; });
    return true;
}

void create(const Surface& win, const vk::Vulkan& vk, VkSwapchainKHR key, VkFormat format, VkExtent2D extent,
            std::vector<VkImage>& images, VkQueue compute) {
    auto output = std::make_shared<Output>(win, vk, compute, extent, images.size());
    output->init(vk.physdev(), vk.fi(), format);
    std::lock_guard lock(state().lock);
    state().outputs.emplace(key, output);
    for (size_t i = 0; i < images.size(); ++i) {
        images[i] = output->slots[i].image;
        state().images.insert(images[i]);
    }
}
void retire(VkSwapchainKHR key) {
    std::shared_ptr<Output> old;
    std::lock_guard lock(state().lock);
    if (auto node = state().outputs.extract(key)) {
        old = std::move(node.mapped());
        for (auto& b : old->slots)
            state().images.erase(b.image);
    }
}
VkResult VKAPI_CALL commit(VkQueue queue, const VkPresentInfoKHR* info) {
    if (info->swapchainCount != 1)
        return VK_ERROR_OUT_OF_DATE_KHR;
    auto output = find(info->pSwapchains[0]);
    auto r = output ? output->present(queue, *info) : VK_ERROR_OUT_OF_DATE_KHR;
    if (info->pResults)
        info->pResults[0] = r;
    if (r != VK_SUCCESS)
        std::cerr << "framegen-vulkan: DMA-BUF commit failed " << r << " errno=" << errno << '\n';
    return r;
}
} // namespace dma

#endif
