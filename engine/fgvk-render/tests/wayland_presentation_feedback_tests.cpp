/* SPDX-License-Identifier: GPL-3.0-or-later */
#include "wayland_presentation_feedback.hpp"
#include "present_diagnostics.hpp"
#include "wayland_output_refresh.hpp"

#include <array>
#include <chrono>
#include <cstdint>
#include <cstdlib>
#include <cstring>
#include <filesystem>
#include <fstream>
#include <iterator>
#include <memory>
#include <string>
#include <thread>
#include <unistd.h>

extern "C" {
wl_display* fgvk_test_wayland_display();
wl_surface* fgvk_test_wayland_surface();
int fgvk_test_wayland_objects();
int fgvk_test_wayland_feedbacks();
int fgvk_test_wayland_reads();
void fgvk_test_wayland_mode(int);
void fgvk_test_wayland_reader(int);
void fgvk_test_wayland_commit();
void fgvk_test_wayland_discard_next(int);
}
using fgvk::layer::WaylandPresentationFeedback;
namespace {
void expect(bool value) { if (!value) std::abort(); }
int lowerCalls{};
int outputQueries{};
VkResult lowerResult=VK_SUCCESS;
const VkPresentInfoKHR* expected{};
VkResult VKAPI_CALL lower(VkQueue, const VkPresentInfoKHR* info) {
    expect(info == expected);
    ++lowerCalls;
    fgvk_test_wayland_commit();
    return lowerResult;
}
// WR2: a fake swapchain handle with the given value. VkSwapchainKHR is a pointer or a 64-bit integer, by platform.
VkSwapchainKHR swapchainHandle(uintptr_t value) {
    VkSwapchainKHR handle{};
    std::memcpy(&handle, &value, sizeof handle);
    return handle;
}
// WR2: one present of `swapchain` carrying VkPresentIdKHR `presentId` (0 sends no ID node), observed by `observer`.
VkResult presentWithId(WaylandPresentationFeedback& observer, VkSwapchainKHR swapchain, uint64_t presentId) {
    uint32_t image=0;
    const uint64_t id=presentId;
    VkPresentIdKHR ids{.sType=VK_STRUCTURE_TYPE_PRESENT_ID_KHR,.swapchainCount=1,.pPresentIds=&id};
    VkPresentInfoKHR info{.sType=VK_STRUCTURE_TYPE_PRESENT_INFO_KHR,.pNext=presentId ? &ids : nullptr,
        .swapchainCount=1,.pSwapchains=&swapchain,.pImageIndices=&image};
    expected=&info;
    lowerResult=VK_SUCCESS;
    return WaylandPresentationFeedback::observe(&observer,lower,VK_NULL_HANDLE,info,400,presentId,false);
}
}
// Stands in for the private connection, which needs a compositor.
void fgvk::layer::startWaylandOutputRefreshQuery(std::shared_ptr<std::atomic<uint32_t>> milliHz) noexcept {
    ++outputQueries;
    *milliHz=165'000;
}
int main() {
    char directory[]="/tmp/fgvk-wayland-feedback-test-XXXXXX";
    expect(mkdtemp(directory));
    const auto path=std::filesystem::path(directory)/"capture.log";
    setenv("FGVK_PACING_PROFILE_WAYLAND","1",1);
    setenv("FGVK_PACING_PROFILE_LOG",path.c_str(),1);
    uint32_t image=2;
    VkPresentInfoKHR info{.sType=VK_STRUCTURE_TYPE_PRESENT_INFO_KHR,.swapchainCount=1,.pImageIndices=&image};
    expected=&info;
    for (int mode=0;mode<=5;++mode) {
        fgvk_test_wayland_mode(mode);
        auto observer=WaylandPresentationFeedback::create(fgvk_test_wayland_display(),fgvk_test_wayland_surface(),true);
        expect(static_cast<bool>(observer));
        const int rounds=mode==4 ? 270 : 12;
        for (int i=0;i<rounds;++i) {
            lowerResult=i%2 ? VK_SUBOPTIMAL_KHR : VK_SUCCESS;
            expect(WaylandPresentationFeedback::observe(observer.get(),lower,VK_NULL_HANDLE,info,
                static_cast<uint64_t>(100+mode),static_cast<uint64_t>(i/2+1),i%2)==lowerResult);
        }
        if (mode==1 || mode==2) expect(fgvk_test_wayland_feedbacks()==0);
        else if (mode==4) expect(fgvk_test_wayland_feedbacks()==256);
        else expect(fgvk_test_wayland_feedbacks()==rounds);
        observer->stop();
        expect(fgvk_test_wayland_objects()==0);
        const int calls=lowerCalls;
        lowerResult=VK_ERROR_OUT_OF_DATE_KHR;
        expect(WaylandPresentationFeedback::observe(observer.get(),lower,VK_NULL_HANDLE,info,9,9,false)==lowerResult);
        expect(lowerCalls==calls+1);
        observer.reset();
        expect(fgvk_test_wayland_objects()==0);
    }
    // X6: without diagnostics the observer still reports the output refresh, and asks for feedback only on the cadence.
    fgvk_test_wayland_mode(0);
    {
        auto observer=WaylandPresentationFeedback::create(fgvk_test_wayland_display(),fgvk_test_wayland_surface(),false);
        expect(static_cast<bool>(observer));
        expect(observer->refreshNs()==0);
        lowerResult=VK_SUCCESS;
        const int calls=lowerCalls;
        for (int i=0;i<480;++i) {
            expect(WaylandPresentationFeedback::observe(observer.get(),lower,VK_NULL_HANDLE,info,7,7,false)==VK_SUCCESS);
            // Present 0's feedback is dispatched by present 1, so the refresh is known from present 1 on.
            expect(observer->refreshNs()==(i==0 ? 0u : 8'000'000u));
            // X7: a non-zero refresh never asks for the output's mode rate.
            expect(observer->outputMilliHz()==0);
        }
        expect(lowerCalls==calls+480);
        expect(fgvk_test_wayland_feedbacks()==2); // presents 0 and 240 only
        observer->stop();
        expect(observer->refreshNs()==8'000'000u); // stop keeps the last value
        expect(fgvk_test_wayland_objects()==0);
        observer.reset();
        expect(fgvk_test_wayland_objects()==0);
    }
    // X7: under variable refresh (presented refresh 0) the output's current mode, 165000 mHz, is the rate.
    // It is asked for once. The observer never binds an output itself: the fixture aborts on that.
    {
        fgvk_test_wayland_mode(6);
        const int asked=outputQueries;
        auto observer=WaylandPresentationFeedback::create(fgvk_test_wayland_display(),fgvk_test_wayland_surface(),false);
        expect(static_cast<bool>(observer));
        expect(observer->outputMilliHz()==0);
        lowerResult=VK_SUCCESS;
        const int calls=lowerCalls;
        for (int i=0;i<480;++i) {
            expect(WaylandPresentationFeedback::observe(observer.get(),lower,VK_NULL_HANDLE,info,7,7,false)==VK_SUCCESS);
            // Present 0's feedback is dispatched by present 1, so the output rate is known from present 1 on.
            expect(observer->refreshNs()==0);
            expect(observer->outputMilliHz()==(i==0 ? 0u : 165'000u));
        }
        expect(lowerCalls==calls+480);
        expect(fgvk_test_wayland_feedbacks()==2); // presents 0 and 240 only, as with a known refresh
        observer->stop();
        expect(observer->outputMilliHz()==165'000u); // stop keeps the last value
        expect(outputQueries==asked+1);
        expect(fgvk_test_wayland_objects()==0);
        observer.reset();
        expect(fgvk_test_wayland_objects()==0);
    }
    // WR1: a started reader reads the socket and dispatches the feedback without a second present.
    fgvk_test_wayland_mode(0);
    fgvk_test_wayland_reader(1);
    {
        auto observer=WaylandPresentationFeedback::create(fgvk_test_wayland_display(),fgvk_test_wayland_surface(),false);
        expect(static_cast<bool>(observer));
        expect(observer->startReader());
        expect(observer->startReader());
        lowerResult=VK_SUCCESS;
        expect(WaylandPresentationFeedback::observe(observer.get(),lower,VK_NULL_HANDLE,info,300,1,false)==VK_SUCCESS);
        for (int i=0;i<2000 && observer->refreshNs()!=8'000'000u;++i)
            std::this_thread::sleep_for(std::chrono::milliseconds(1));
        expect(observer->refreshNs()==8'000'000u);
        expect(fgvk_test_wayland_reads()>=1);
        observer->stop();
        expect(fgvk_test_wayland_objects()==0);
        expect(!observer->startReader());
        observer.reset();
        expect(fgvk_test_wayland_objects()==0);
    }
    // WR1: the destructor stops and joins a reader that has not seen a present.
    {
        auto observer=WaylandPresentationFeedback::create(fgvk_test_wayland_display(),fgvk_test_wayland_surface(),false);
        expect(static_cast<bool>(observer));
        expect(observer->startReader());
        observer.reset();
        expect(fgvk_test_wayland_objects()==0);
    }
    // WR2: with the reader started, a present with an ID is completed by its presented or discarded feedback, and a
    // wait for that ID (or a lower one on the same swapchain) returns once the feedback arrives.
    {
        using namespace std::chrono_literals;
        const VkSwapchainKHR sw=swapchainHandle(0x1234);
        const VkSwapchainKHR sw2=swapchainHandle(0x5678);
        fgvk_test_wayland_mode(0);
        fgvk_test_wayland_reader(1);
        auto observer=WaylandPresentationFeedback::create(fgvk_test_wayland_display(),fgvk_test_wayland_surface(),false);
        expect(static_cast<bool>(observer));
        expect(observer->startReader());
        expect(!observer->waitSettled(sw,1,0ns)); // (a) nothing settled before any present
        fgvk_test_wayland_discard_next(1);
        expect(presentWithId(*observer,sw,1)==VK_SUCCESS);
        expect(observer->waitSettled(sw,1,2s)); // (a) a discarded present completes its wait
        expect(presentWithId(*observer,sw,2)==VK_SUCCESS);
        expect(observer->waitSettled(sw,2,2s)); // (b) a presented present completes its wait
        expect(!observer->waitSettled(sw,3,20ms));
        expect(presentWithId(*observer,sw,0)==VK_SUCCESS);
        expect(observer->waitSettled(sw,2,0ns)); // (c) a present without an ID leaves the watermark alone
        expect(!observer->waitSettled(sw,3,20ms));
        expect(presentWithId(*observer,sw2,1)==VK_SUCCESS);
        expect(observer->waitSettled(sw2,1,2s)); // (d) the newest swapchain's watermark
        expect(!observer->waitSettled(sw,2,0ns));
        {
            // (e) a waiter blocked on an ID that never settles returns soon after stop().
            const auto started=std::chrono::steady_clock::now();
            bool settled=true;
            std::thread waiter([&] { settled=observer->waitSettled(sw,99,10s); });
            std::this_thread::sleep_for(20ms);
            observer->stop();
            waiter.join();
            expect(!settled);
            expect(std::chrono::steady_clock::now()-started < 2s);
        }
        observer.reset();
        expect(fgvk_test_wayland_objects()==0);
        // (f) without a started reader the wait never blocks, and IDed presents follow the old cadence.
        fgvk_test_wayland_reader(0);
        fgvk_test_wayland_mode(0);
        observer=WaylandPresentationFeedback::create(fgvk_test_wayland_display(),fgvk_test_wayland_surface(),false);
        expect(static_cast<bool>(observer));
        const auto started=std::chrono::steady_clock::now();
        expect(!observer->waitSettled(sw,1000,10s));
        expect(std::chrono::steady_clock::now()-started < 5s);
        lowerResult=VK_SUCCESS;
        for (uint64_t id=1;id<=480;++id)
            expect(presentWithId(*observer,sw,id)==VK_SUCCESS);
        expect(fgvk_test_wayland_feedbacks()==2); // presents 0 and 240 only, as without IDs
        expect(!observer->waitSettled(sw,1000,0ns));
        observer->stop();
        observer.reset();
        expect(fgvk_test_wayland_objects()==0);
    }
    fgvk_test_wayland_reader(0);
    // Records reach the file through the writer; the test reads it now, so flush first.
    fgvk::layer::present_diagnostics::flushPacingProfileForTests();
    std::ifstream file(path);
    const std::string contents((std::istreambuf_iterator<char>(file)),{});
    expect(contents.find("event=presented")!=std::string::npos);
    expect(contents.find("event=discarded")!=std::string::npos);
    expect(contents.find("event=abandoned")!=std::string::npos);
    expect(contents.find("event=unavailable")!=std::string::npos);
    for (const auto* field : {"reason=2", "reason=3", "clock_id=1", "sequence=1", "flags=7", "context=100", "generated=1"})
        expect(contents.find(field)!=std::string::npos);
    // Samples are queued, not buffered per second, so this run's few hundred samples are all kept.
    // A gap is only reported when the recorder queue itself is full, which this test never reaches.
    expect(contents.find("pacing-profile-wayland-gap")==std::string::npos);
    std::filesystem::remove_all(directory);
}
