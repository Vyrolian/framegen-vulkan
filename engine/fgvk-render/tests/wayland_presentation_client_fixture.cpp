/* SPDX-License-Identifier: GPL-3.0-or-later */
// Runtime ABI peer for the production observer. Exports a fake display socket reader for the WR1 reader thread
// (wl_display_get_fd, prepare/read/cancel and flush, the read side backed by a pipe) and no surface-commit or
// display-disconnect APIs. Presented events wait on `wire` only in reader mode, where a commit also writes the pipe;
// outside reader mode the reader APIs are never called and every event waits on `events` as before.
#include "wayland_client_abi.hpp"

#include <algorithm>
#include <cerrno>
#include <cstdlib>
#include <cstring>
#include <deque>
#include <fcntl.h>
#include <mutex>
#include <string_view>
#include <unistd.h>
#include <vector>

struct wl_event_queue {};
struct wl_proxy {
    const wl_interface* interface{};
    wl_event_queue* queue{};
    void (**listener)(void){};
    void* data{};
    bool submitted{};
    uint32_t id{};
};
struct wl_display {};
struct wl_surface {};
namespace {
wl_display display;
wl_surface surface;
std::vector<wl_proxy*> objects;
struct Event { wl_proxy* proxy; int kind; uint64_t sequence; };
std::deque<Event> events;
// Reader mode: presented events wait here until the fake reader moves them to `events`.
std::deque<Event> wire;
bool readerMode{};
int pipeFds[2]{-1,-1};
int prepared{}, reads{}, cancels{};
int mode{}, queues{}, feedbacks{}, commits{};
// WR2: the number of the next feedback events commit queues that are `discarded`, whatever the mode.
int discardNext{};
uint32_t nextId{10};
// Every exported function that touches the state above takes this lock. Dispatch calls listeners, and they destroy
// proxies, so the lock is recursive.
std::recursive_mutex stateMutex;
wl_proxy* make(const wl_interface* interface, wl_event_queue* queue) {
    auto* proxy = new wl_proxy{.interface=interface, .queue=queue, .id=++nextId};
    objects.push_back(proxy);
    return proxy;
}
// The one wl_output the fixture advertises; sync_output names it before each presented event.
wl_proxy* outputProxy() {
    for (auto* proxy : objects)
        if (std::string_view(proxy->interface->name) == "wl_output") return proxy;
    return nullptr;
}
// The fake reader's pipe, created on first use. Both ends are non-blocking, so no fixture call blocks under the lock.
void ensurePipe() {
    if (pipeFds[0] < 0 && pipe2(pipeFds, O_CLOEXEC | O_NONBLOCK) != 0) std::abort();
}
}
extern "C" {
extern const wl_interface wl_registry_interface{"wl_registry", 1, 0, nullptr, 0, nullptr};
extern const wl_interface wl_callback_interface{"wl_callback", 1, 0, nullptr, 0, nullptr};
extern const wl_interface wl_surface_interface{"wl_surface", 1, 0, nullptr, 0, nullptr};
extern const wl_interface wl_output_interface{"wl_output", 1, 0, nullptr, 0, nullptr};
wl_display* fgvk_test_wayland_display() { return &display; }
wl_surface* fgvk_test_wayland_surface() { return &surface; }
int fgvk_test_wayland_objects() { const std::lock_guard lock(stateMutex); return static_cast<int>(objects.size()) + queues; }
int fgvk_test_wayland_feedbacks() { const std::lock_guard lock(stateMutex); return feedbacks; }
int fgvk_test_wayland_reads() { const std::lock_guard lock(stateMutex); return reads; }
void fgvk_test_wayland_mode(int value) { const std::lock_guard lock(stateMutex); mode=value; feedbacks=commits=reads=0; }
// WR2: the next `count` feedback events that a commit queues are `discarded` (kind 4), whatever the mode.
void fgvk_test_wayland_discard_next(int count) { const std::lock_guard lock(stateMutex); discardNext=count; }
// Reader mode makes presented events wait for the fake reader; turning it on creates the pipe.
void fgvk_test_wayland_reader(int on) {
    const std::lock_guard lock(stateMutex);
    readerMode = on != 0;
    if (readerMode) ensurePipe();
}
void fgvk_test_wayland_commit() {
    const std::lock_guard lock(stateMutex);
    ++commits;
    for (auto* proxy : objects) {
        if (std::string_view(proxy->interface->name) != "wp_presentation_feedback" || proxy->submitted) continue;
        proxy->submitted=true;
        if (mode == 4) continue;
        int kind = mode == 3 ? 4 : 3;
        if (discardNext > 0) {
            --discardNext;
            kind = 4;
        }
        const Event event{proxy, kind, static_cast<uint64_t>(mode == 5 ? 1 : commits)};
        if (!readerMode) {
            events.push_back(event);
            continue;
        }
        wire.push_back(event);
        const char byte=1;
        static_cast<void>(write(pipeFds[1], &byte, 1)); // Reader mode has created the pipe.
    }
}
wl_event_queue* wl_display_create_queue(wl_display* value) {
    const std::lock_guard lock(stateMutex);
    if (value != &display) std::abort();
    ++queues; return new wl_event_queue;
}
void wl_event_queue_destroy(wl_event_queue* queue) { const std::lock_guard lock(stateMutex); --queues; delete queue; }
void* wl_proxy_create_wrapper(void* value) {
    const std::lock_guard lock(stateMutex);
    if (value != &display) std::abort();
    return make(&wl_surface_interface, nullptr);
}
void wl_proxy_destroy(wl_proxy* proxy) {
    const std::lock_guard lock(stateMutex);
    std::erase_if(events, [proxy](const auto& event) { return event.proxy == proxy; });
    std::erase_if(wire, [proxy](const auto& event) { return event.proxy == proxy; });
    std::erase(objects, proxy); delete proxy;
}
void wl_proxy_wrapper_destroy(void* proxy) { wl_proxy_destroy(static_cast<wl_proxy*>(proxy)); }
void wl_proxy_set_queue(wl_proxy* proxy, wl_event_queue* queue) { const std::lock_guard lock(stateMutex); proxy->queue=queue; }
uint32_t wl_proxy_get_id(wl_proxy* proxy) { const std::lock_guard lock(stateMutex); return proxy->id; }
int wl_proxy_add_listener(wl_proxy* proxy, void (**listener)(void), void* data) {
    const std::lock_guard lock(stateMutex);
    if (!proxy->queue || proxy->listener) std::abort();
    proxy->listener=listener; proxy->data=data; return 0;
}
void wl_proxy_marshal_array(wl_proxy* proxy, uint32_t opcode, wl_argument*) {
    const std::lock_guard lock(stateMutex);
    if (std::string_view(proxy->interface->name) != "wp_presentation" || opcode != 0) std::abort();
}
wl_proxy* wl_proxy_marshal_array_constructor_versioned(wl_proxy* parent, uint32_t opcode,
        wl_argument* args, const wl_interface* interface, uint32_t version) {
    const std::lock_guard lock(stateMutex);
    if (version != 1 || !parent->queue) std::abort();
    const std::string_view kind=interface->name;
    if ((kind == "wl_registry" && opcode != 1) || (kind == "wl_callback" && opcode != 0)) std::abort();
    if (kind == "wp_presentation" && (opcode != 0 || args[0].u != 42 ||
            std::strcmp(args[1].s, "wp_presentation") || args[2].u != 1 || args[3].o)) std::abort();
    if (kind == "wl_output" && (opcode != 0 || args[0].u != 43 ||
            std::strcmp(args[1].s, "wl_output") || args[2].u != 1 || args[3].o)) std::abort();
    if (kind == "wp_presentation_feedback") {
        if (opcode != 1 || args[0].o != &surface || args[1].o || interface->event_count != 3 ||
                std::strcmp(interface->events[1].signature, "uuuuuuu")) std::abort();
        ++feedbacks;
    }
    auto* proxy=make(interface, parent->queue);
    if (kind == "wl_registry" && mode != 1) { events.push_back({proxy, 0, 0}); events.push_back({proxy, 5, 0}); }
    if (kind == "wl_callback") events.push_back({proxy, 1, 0});
    if (kind == "wp_presentation" && mode != 2) events.push_back({proxy, 2, 0});
    if (kind == "wl_output") events.push_back({proxy, 6, 0});
    return proxy;
}
int wl_display_dispatch_queue_pending(wl_display* value, wl_event_queue* queue) {
    const std::lock_guard lock(stateMutex);
    if (value != &display || !queue) std::abort();
    while (!events.empty()) {
        const auto event=events.front(); events.pop_front();
        auto* p=event.proxy;
        if (p->queue != queue || !p->listener) std::abort();
        if (event.kind == 0) {
            using Fn=void (*)(void*, wl_proxy*, uint32_t, const char*, uint32_t);
            reinterpret_cast<Fn>(p->listener[0])(p->data,p,42,"wp_presentation",3);
        } else if (event.kind == 1 || event.kind == 2) {
            using Fn=void (*)(void*, wl_proxy*, uint32_t);
            reinterpret_cast<Fn>(p->listener[0])(p->data,p,1); // CLOCK_MONOTONIC
        } else if (event.kind == 3) {
            // Modes 6 and 7 are variable refresh (presented refresh 0); mode 7 sends no sync_output, so the
            // observer falls back to the only bound output.
            const uint32_t refresh = mode >= 6 ? 0u : 8'000'000u;
            if (mode != 7) {
                if (auto* output=outputProxy()) {
                    using Sync=void (*)(void*, wl_proxy*, wl_proxy*);
                    reinterpret_cast<Sync>(p->listener[0])(p->data,p,output);
                }
            }
            using Fn=void (*)(void*, wl_proxy*, uint32_t,uint32_t,uint32_t,uint32_t,uint32_t,uint32_t,uint32_t);
            reinterpret_cast<Fn>(p->listener[1])(p->data,p,0,10,
                static_cast<uint32_t>(event.sequence*8'000'000),refresh,0,static_cast<uint32_t>(event.sequence),7);
        } else if (event.kind == 5) {
            using Fn=void (*)(void*, wl_proxy*, uint32_t, const char*, uint32_t);
            reinterpret_cast<Fn>(p->listener[0])(p->data,p,43,"wl_output",4);
        } else if (event.kind == 6) {
            // The current mode at 165 Hz, in mHz.
            using Fn=void (*)(void*, wl_proxy*, uint32_t, int32_t, int32_t, int32_t);
            reinterpret_cast<Fn>(p->listener[1])(p->data,p,1,2560,1440,165'000);
        } else {
            using Fn=void (*)(void*, wl_proxy*);
            reinterpret_cast<Fn>(p->listener[2])(p->data,p);
        }
    }
    return 0;
}
// Fake socket reader. libwayland refuses a read intent while the queue holds events, so the observer dispatches first.
int wl_display_get_fd(wl_display* value) {
    const std::lock_guard lock(stateMutex);
    if (value != &display) std::abort();
    ensurePipe();
    return pipeFds[0];
}
int wl_display_prepare_read_queue(wl_display* value, wl_event_queue* queue) {
    const std::lock_guard lock(stateMutex);
    if (value != &display || !queue) std::abort();
    const bool pending = std::any_of(events.begin(), events.end(),
        [queue](const Event& event) { return event.proxy->queue == queue; });
    if (pending) { errno = EAGAIN; return -1; }
    ++prepared;
    return 0;
}
int wl_display_read_events(wl_display* value) {
    const std::lock_guard lock(stateMutex);
    if (value != &display) std::abort();
    char drain[64];
    while (read(pipeFds[0], drain, sizeof drain) > 0) {}
    events.insert(events.end(), wire.begin(), wire.end());
    wire.clear();
    ++reads;
    return 0;
}
void wl_display_cancel_read(wl_display* value) {
    const std::lock_guard lock(stateMutex);
    if (value != &display) std::abort();
    ++cancels;
}
int wl_display_flush(wl_display* value) {
    if (value != &display) std::abort();
    return 0;
}
}
