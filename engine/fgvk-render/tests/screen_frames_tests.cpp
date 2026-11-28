/* SPDX-License-Identifier: GPL-3.0-or-later */
#include "swapchain/screen_frames.hpp"

#include <chrono>
#include <cstdlib>
#include <iostream>
#include <thread>

using namespace fgvk::layer;
using namespace std::chrono_literals;

namespace {
void expect(bool value, const char* message) {
    if (!value) { std::cerr << "FAIL: " << message << '\n'; std::exit(1); }
}

using Clock = ScreenFrames::Clock;

// SG1: nothing is held before the first note, and a shown source releases its wait at once. A source that is not shown times out
// and reports it. A lower note never lowers the shown source.
void holdsOnlyForUnshownSources() {
    ScreenFrames frames;
    expect(frames.accepting(), "new screen frames are not accepting");
    expect(frames.waitShown(7, 3, Clock::now() + 1s), "a wait before any note held");
    frames.note(7, 3);
    expect(frames.waitShown(7, 3, Clock::now()), "a shown source did not release its wait");
    expect(frames.waitShown(7, 2, Clock::now()), "an earlier source did not release its wait");
    const auto started = Clock::now();
    expect(!frames.waitShown(7, 4, started + 30ms), "an unshown source released its wait");
    expect(Clock::now() - started < 5s, "a timed-out wait ran far past its end");
    frames.note(7, 2);
    expect(!frames.waitShown(7, 4, Clock::now()), "a lower note lowered the shown source");
    frames.note(7, 5);
    expect(frames.waitShown(7, 5, Clock::now()), "the newest shown source did not release its wait");
}

// SG1: a note of the awaited source, from another thread, releases a blocked wait.
void noteReleasesBlockedWait() {
    ScreenFrames frames;
    frames.note(7, 1);
    bool released = false;
    const auto started = Clock::now();
    std::thread waiter([&] { released = frames.waitShown(7, 5, Clock::now() + 10s); });
    std::this_thread::sleep_for(20ms);
    frames.note(7, 5);
    waiter.join();
    expect(released, "a note did not release the blocked wait");
    expect(Clock::now() - started < 5s, "the blocked wait ran far past the note");
}

// SG1: a new context restarts the count at its own first source, does not carry the old count, and does not hold a wait that
// names the old context.
void newContextRestartsCount() {
    ScreenFrames frames;
    frames.note(7, 9);
    bool released = false;
    std::thread waiter([&] { released = frames.waitShown(7, 12, Clock::now() + 10s); });
    std::this_thread::sleep_for(20ms);
    frames.note(8, 2);
    waiter.join();
    expect(released, "a new context did not release the wait on the old context");
    expect(frames.waitShown(8, 2, Clock::now()), "the new context's first source did not show");
    expect(!frames.waitShown(8, 3, Clock::now() + 20ms), "the old context's count carried into the new context");
    expect(frames.waitShown(7, 12, Clock::now()), "a wait on an old context held after the context changed");
}

// SG1: stop() releases every wait at once, and a stopped frames object does not accept or hold.
void stopReleasesWaitAndStays() {
    ScreenFrames frames;
    frames.note(7, 1);
    bool released = false;
    const auto started = Clock::now();
    std::thread waiter([&] { released = frames.waitShown(7, 9, Clock::now() + 10s); });
    std::this_thread::sleep_for(20ms);
    frames.stop();
    waiter.join();
    expect(released, "stop did not release the wait");
    expect(Clock::now() - started < 5s, "stop did not end the wait promptly");
    expect(!frames.accepting(), "stopped screen frames still accept");
    expect(frames.waitShown(7, 9, Clock::now()), "a wait on stopped screen frames held");
}

}

int main() {
    holdsOnlyForUnshownSources();
    noteReleasesBlockedWait();
    newContextRestartsCount();
    stopReleasesWaitAndStays();
    std::cout << "screen frames tests passed\n";
}
