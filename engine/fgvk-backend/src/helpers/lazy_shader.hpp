/* SPDX-License-Identifier: GPL-3.0-or-later */

#pragma once

#include "fgvk-common/vulkan/shader.hpp"
#include "fgvk-common/vulkan/vulkan.hpp"

#include <atomic>
#include <cstddef>
#include <cstdint>
#include <functional>
#include <mutex>
#include <optional>
#include <span>
#include <thread>
#include <vector>

namespace fgvk::backend {

    /// A shader whose pipeline is built on first use, by whichever thread needs it first. Other threads wait for
    /// that build instead of repeating it. `vk` and `code` must outlive the shader.
    class LazyShader {
    public:
        LazyShader(const vk::Vulkan& vk, std::span<const uint32_t> code,
                size_t sampledImages, size_t storageImages, size_t buffers, size_t samplers)
            : vk(&vk), code(code), sampledImages(sampledImages), storageImages(storageImages),
              buffers(buffers), samplers(samplers) {}

        /// @throws ls::vulkan_error if the build fails; the next call tries again
        [[nodiscard]] const vk::Shader& get() const {
            const std::lock_guard lock(this->mutex);
            if (!this->shader)
                this->shader.emplace(*this->vk, this->code, this->sampledImages, this->storageImages,
                    this->buffers, this->samplers);
            return *this->shader;
        }
        operator const vk::Shader&() const { return this->get(); } // NOLINT (implicit conversion)

        LazyShader(const LazyShader&) = delete;
        LazyShader& operator=(const LazyShader&) = delete;
        LazyShader(LazyShader&&) = delete;
        LazyShader& operator=(LazyShader&&) = delete;
        ~LazyShader() = default;
    private:
        const vk::Vulkan* vk;
        std::span<const uint32_t> code;
        size_t sampledImages, storageImages, buffers, samplers;
        mutable std::mutex mutex;
        mutable std::optional<vk::Shader> shader;
    };

    /// Builds shaders ahead of use on a few threads. The shaders must outlive this object.
    class ShaderWarmup {
    public:
        using List = std::vector<const LazyShader*>;

        ShaderWarmup() = default;
        /// Build `urgent` on this thread and up to `helpers` others, and return once every one was tried. One helper
        /// then builds `later` at low priority and calls `finished`, unless stop() came first. Only the first call
        /// does anything. A failed build is left for the thread that uses the shader, which gets the exception.
        void start(List urgent, List later, std::function<void()> finished, size_t helpers = defaultHelpers());
        /// Finish the builds in progress, skip the rest and join. Must come before the device is destroyed.
        void stop() noexcept;

        [[nodiscard]] static size_t defaultHelpers();

        ShaderWarmup(const ShaderWarmup&) = delete;
        ShaderWarmup& operator=(const ShaderWarmup&) = delete;
        ShaderWarmup(ShaderWarmup&&) = delete;
        ShaderWarmup& operator=(ShaderWarmup&&) = delete;
        ~ShaderWarmup() { this->stop(); }
    private:
        void buildUrgent() noexcept;
        void buildLater() noexcept;

        std::atomic_bool started{false};
        std::atomic_bool stopping{false};
        std::atomic_size_t next{0};
        List urgent, later;
        std::function<void()> finished;
        std::vector<std::thread> threads;
    };

}
