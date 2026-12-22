/* SPDX-License-Identifier: GPL-3.0-or-later */

#include "helpers/lazy_shader.hpp"

#include <array>
#include <atomic>
#include <chrono>
#include <cstdlib>
#include <cstring>
#include <deque>
#include <filesystem>
#include <fstream>
#include <iostream>
#include <iterator>
#include <stdexcept>
#include <string>
#include <thread>
#include <type_traits>

using namespace fgvk::backend;

namespace {
    template<typename T> T handle(uintptr_t value = 1) {
        if constexpr (std::is_pointer_v<T>) return reinterpret_cast<T>(value);
        else return static_cast<T>(value);
    }
    void require(bool value, const char* message) {
        if (!value) throw std::runtime_error(message);
    }

    std::atomic_uint32_t built{0}, destroyed{0}, failures{0}, caches{0};
    std::atomic_int buildMilliseconds{0};
    constexpr std::string_view driverCache{"driver cache data"};

    vk::Vulkan makeVulkan(const std::optional<std::filesystem::path>& cachefile = std::nullopt) {
        vk::VulkanInstanceFuncs fi{};
        fi.GetPhysicalDeviceQueueFamilyProperties = [](VkPhysicalDevice, uint32_t* count, VkQueueFamilyProperties* properties) {
            *count = 1;
            if (properties) properties[0].queueFlags = VK_QUEUE_COMPUTE_BIT;
        };
        vk::VulkanDeviceFuncs df{};
        df.GetDeviceQueue = [](VkDevice, uint32_t, uint32_t, VkQueue* queue) { *queue = handle<VkQueue>(); };
        df.CreateCommandPool = [](VkDevice, const VkCommandPoolCreateInfo*, const VkAllocationCallbacks*, VkCommandPool* pool) {
            *pool = handle<VkCommandPool>(); return VK_SUCCESS;
        };
        df.DestroyCommandPool = [](VkDevice, VkCommandPool, const VkAllocationCallbacks*) {};
        // Like the NVIDIA driver: a damaged cache is an error.
        df.CreatePipelineCache = [](VkDevice, const VkPipelineCacheCreateInfo* info, const VkAllocationCallbacks*, VkPipelineCache* cache) {
            const std::string_view data(static_cast<const char*>(info->pInitialData), info->initialDataSize);
            if (!data.empty() && data != driverCache) return VK_ERROR_UNKNOWN;
            ++caches; *cache = handle<VkPipelineCache>(); return VK_SUCCESS;
        };
        df.DestroyPipelineCache = [](VkDevice, VkPipelineCache, const VkAllocationCallbacks*) {};
        df.GetPipelineCacheData = [](VkDevice, VkPipelineCache, size_t* size, void* data) {
            if (data) std::memcpy(data, driverCache.data(), driverCache.size());
            *size = driverCache.size(); return VK_SUCCESS;
        };
        df.CreateShaderModule = [](VkDevice, const VkShaderModuleCreateInfo*, const VkAllocationCallbacks*, VkShaderModule* module) {
            *module = handle<VkShaderModule>(); return VK_SUCCESS;
        };
        df.DestroyShaderModule = [](VkDevice, VkShaderModule, const VkAllocationCallbacks*) {};
        df.CreateDescriptorSetLayout = [](VkDevice, const VkDescriptorSetLayoutCreateInfo*, const VkAllocationCallbacks*, VkDescriptorSetLayout* layout) {
            *layout = handle<VkDescriptorSetLayout>(); return VK_SUCCESS;
        };
        df.DestroyDescriptorSetLayout = [](VkDevice, VkDescriptorSetLayout, const VkAllocationCallbacks*) {};
        df.CreatePipelineLayout = [](VkDevice, const VkPipelineLayoutCreateInfo*, const VkAllocationCallbacks*, VkPipelineLayout* layout) {
            *layout = handle<VkPipelineLayout>(); return VK_SUCCESS;
        };
        df.DestroyPipelineLayout = [](VkDevice, VkPipelineLayout, const VkAllocationCallbacks*) {};
        df.CreateComputePipelines = [](VkDevice, VkPipelineCache, uint32_t, const VkComputePipelineCreateInfo*, const VkAllocationCallbacks*, VkPipeline* pipeline) {
            std::this_thread::sleep_for(std::chrono::milliseconds(buildMilliseconds));
            if (failures > 0) { --failures; return VK_ERROR_OUT_OF_DEVICE_MEMORY; }
            *pipeline = handle<VkPipeline>(++built); return VK_SUCCESS;
        };
        df.DestroyPipeline = [](VkDevice, VkPipeline, const VkAllocationCallbacks*) { ++destroyed; };
        return {handle<VkInstance>(), handle<VkDevice>(), handle<VkPhysicalDevice>(), fi, df, 0, false, true,
            std::nullopt, cachefile};
    }

    constexpr std::array<uint32_t, 1> code{};
    struct Shaders {
        explicit Shaders(const vk::Vulkan& vk, size_t count) {
            for (size_t i = 0; i < count; ++i) shaders.emplace_back(vk, code, 0, 0, 0, 0);
        }
        [[nodiscard]] ShaderWarmup::List list(size_t first, size_t last) const {
            ShaderWarmup::List result;
            for (size_t i = first; i < last; ++i) result.push_back(&shaders.at(i));
            return result;
        }
        std::deque<LazyShader> shaders;
    };
    void reset(int milliseconds = 0) { built = destroyed = failures = 0; buildMilliseconds = milliseconds; }

    void builtOnceByOneThread(const vk::Vulkan& vk) {
        reset(5);
        {
            const LazyShader shader(vk, code, 0, 0, 0, 0);
            require(built == 0, "built before first use");
            std::vector<std::thread> threads;
            std::array<const vk::Shader*, 8> seen{};
            for (auto& entry : seen) threads.emplace_back([&] { entry = &shader.get(); });
            for (auto& thread : threads) thread.join();
            for (const auto* entry : seen) require(entry == seen[0], "threads saw different shaders");
            require(built == 1, "built more than once");
        }
        require(destroyed == 1, "pipeline leaked");
        failures = 1;
        const LazyShader shader(vk, code, 0, 0, 0, 0);
        bool threw{};
        try { static_cast<void>(shader.get()); } catch (const std::exception&) { threw = true; }
        require(threw && built == 1, "a failed build was hidden");
        static_cast<void>(shader.get());
        require(built == 2, "a failed build was not tried again");
    }

    void urgentFirstThenLater(const vk::Vulkan& vk) {
        reset(2);
        const Shaders shaders(vk, 12);
        std::atomic_uint32_t atFinish{0};
        ShaderWarmup warmup;
        warmup.start(shaders.list(0, 6), shaders.list(6, 12), [&] { atFinish = built.load(); }, 3);
        const auto afterStart = built.load();
        require(afterStart >= 6, "start returned before the urgent shaders were ready");
        for (const auto* shader : shaders.list(0, 6)) static_cast<void>(shader->get());
        for (int i = 0; atFinish == 0 && i < 5000; ++i) std::this_thread::sleep_for(std::chrono::milliseconds(1));
        require(atFinish == 12 && built == 12, "finished ran before every shader was built, or one was built twice");
        warmup.start(shaders.list(0, 6), {}, [&] { atFinish = 99; }, 3);
        warmup.stop();
        require(atFinish == 12, "a second start ran");
    }

    void stopSkipsTheRest(const vk::Vulkan& vk) {
        reset(5);
        bool finished{};
        const Shaders shaders(vk, 40);
        {
            ShaderWarmup warmup;
            warmup.start(shaders.list(0, 2), shaders.list(2, 40), [&] { finished = true; }, 2);
        }
        require(!finished && built >= 2 && built < 40, "stop did not end the background work");
        const auto before = built.load();
        std::this_thread::sleep_for(std::chrono::milliseconds(20));
        require(built == before, "a build ran after stop");
    }

    void failureAndNoHelpers(const vk::Vulkan& vk) {
        reset();
        const Shaders shaders(vk, 3);
        ShaderWarmup warmup;
        failures = 1;
        warmup.start(shaders.list(0, 3), {}, {}, 0);
        for (const auto* shader : shaders.list(0, 3)) static_cast<void>(shader->get());
        require(built == 3, "a shader is missing after a failed background build");
    }

    std::string contents(const std::filesystem::path& path) {
        std::ifstream file(path, std::ios::binary);
        return {std::istreambuf_iterator<char>(file), {}};
    }

    void cacheFile() {
        std::string name = (std::filesystem::temp_directory_path() / "fgvk-cache-XXXXXX").string();
        require(mkdtemp(name.data()) != nullptr, "no temporary directory");
        const std::filesystem::path directory(name), path = directory / "cache.bin";
        const auto write = [&](std::string_view text) { std::ofstream(path, std::ios::binary) << text; };
        try {
            { const auto vk = makeVulkan(path); vk.persistPipelineCache(); }
            require(contents(path) == driverCache, "cache not saved");
            const auto saved = std::filesystem::last_write_time(path);
            { const auto vk = makeVulkan(path); vk.persistPipelineCache(); }
            require(std::filesystem::last_write_time(path) == saved, "unchanged cache written again");
            // Damage that keeps the size must not survive either.
            for (const std::string& bad : {std::string("bad"), std::string(driverCache.size(), 'x')}) {
                write(bad);
                { const auto vk = makeVulkan(path); vk.persistPipelineCache(); }
                require(contents(path) == driverCache, "damaged cache not replaced");
            }
            size_t files{};
            for ([[maybe_unused]] const auto& entry : std::filesystem::directory_iterator(directory)) ++files;
            require(files == 1, "temporary cache file left behind");
            // A missing directory must not throw.
            { const auto vk = makeVulkan(directory / "missing" / "cache.bin"); vk.persistPipelineCache(); }
        } catch (...) {
            std::filesystem::remove_all(directory);
            throw;
        }
        std::filesystem::remove_all(directory);
    }
}

int main() {
    try {
        const auto vk = makeVulkan();
        builtOnceByOneThread(vk);
        urgentFirstThenLater(vk);
        stopSkipsTheRest(vk);
        failureAndNoHelpers(vk);
        cacheFile();
    } catch (const std::exception& error) {
        std::cerr << error.what() << '\n';
        return 1;
    }
}
