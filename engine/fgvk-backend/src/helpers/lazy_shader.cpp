/* SPDX-License-Identifier: GPL-3.0-or-later */

#include "lazy_shader.hpp"

#include <algorithm>
#include <exception>
#include <iostream>
#include <utility>

#ifdef __linux__
#include <sys/resource.h>
#endif

using namespace fgvk::backend;

namespace {
    void build(const LazyShader& shader) noexcept {
        try {
            static_cast<void>(shader.get());
        } catch (const std::exception&) {
            // The thread that uses this shader builds it again and reports the error.
        }
    }
}

size_t ShaderWarmup::defaultHelpers() {
    return std::clamp<size_t>(std::thread::hardware_concurrency() / 4, 1, 3);
}

void ShaderWarmup::start(List urgentShaders, List laterShaders, std::function<void()> onFinished, size_t helpers) {
    if (this->started.exchange(true)) return;
    this->urgent = std::move(urgentShaders);
    this->later = std::move(laterShaders);
    this->finished = std::move(onFinished);
    try {
        this->threads.reserve(helpers);
        for (size_t i = 0; i < helpers; ++i)
            this->threads.emplace_back([this, last = i == 0] {
                this->buildUrgent();
                if (last) this->buildLater();
            });
    } catch (const std::exception& e) {
        // Whatever no thread builds here is built on first use.
        std::cerr << "framegen-vulkan: unable to build shaders in the background: " << e.what() << '\n';
    }
    this->buildUrgent();
    // The helpers may still be busy with their last urgent shader.
    if (!this->stopping)
        for (const auto* shader : this->urgent) build(*shader);
}

void ShaderWarmup::stop() noexcept {
    this->stopping = true;
    for (auto& thread : this->threads)
        if (thread.joinable()) thread.join();
    this->threads.clear();
}

void ShaderWarmup::buildUrgent() noexcept {
    while (!this->stopping) {
        const auto index = this->next.fetch_add(1);
        if (index >= this->urgent.size()) return;
        build(*this->urgent[index]);
    }
}

void ShaderWarmup::buildLater() noexcept {
#ifdef __linux__
    // Linux applies this to the calling thread only. The game is running by now.
    static_cast<void>(setpriority(PRIO_PROCESS, 0, 10));
#endif
    for (const auto* list : {&this->urgent, &this->later})
        for (const auto* shader : *list) {
            if (this->stopping) return;
            build(*shader);
        }
    if (this->stopping || !this->finished) return;
    try {
        this->finished();
    } catch (const std::exception& e) {
        std::cerr << "framegen-vulkan: background shader build: " << e.what() << '\n';
    }
}
