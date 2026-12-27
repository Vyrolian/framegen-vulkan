# FIFO and variable refresh timing experiment

`pacing-sim` models a full FIFO on a variable-refresh display. It runs on the CPU without Vulkan, a compositor, graphics hardware or a game. It uses no renderer code and changes no settings. Its purpose is to test whether display timing alone can produce a repeating hitch when every frame is ready.

## Run

From the repository root, run the synthetic experiment or compare it with a Rust pacing log containing Wayland feedback.

```sh
cargo run --locked --manifest-path engine/rust/Cargo.toml -p fgvk-dispatch --example pacing-sim --
cargo run --locked --manifest-path engine/rust/Cargo.toml -p fgvk-dispatch --example pacing-sim -- --hz 170 --depth 4 --context 2 --start 9 --end 16 --fit 200 "$LOG"
```

Set `LOG` to a capture path. The context and window in this example are specific to one capture. A dash reads the log from standard input. The standalone program also builds with `rustc --edition 2021 -O engine/rust/dispatch/examples/pacing-sim.rs`. Use `--help` for the controls and `--csv` for one row per interval in microseconds.

Choose a contiguous 2× segment after warm-up, without discards or missing feedback. Window times are seconds since the first arrival across the log. The program counts lost and pending feedback separately across the selected context. It checks queue depth at present return and uses reuse of the third subsequent copy slot as an upper bound on when a copy finished, assuming the renderer's three-slot fence discipline. Interpret the model only where the queue stays full and copies finish early.

## How to read the comparison

Present lateness measures the time from the scheduled slot to the start of the lower present. An early copy can precede its slot, and the submit-to-present interval can include a deliberate wait. Missing timestamps and presents sent before their slot are excluded from the lateness percentile.

The synthetic default sweeps the projected presentation interval down from 11.4 ms toward 3.9 ms, bounded by the 170 Hz scanout limit. For a constant projected interval, set `--initial-ms` and `--floor-ms` to the same value. Try 8.25 and 7.60 separately, then repeat with `--depth 3` and `--depth 5`.

With `--fit N`, the simulator estimates only the starting interval and long-term floor from the first N smooth intervals. It uses exponential least squares with a decay factor of 1 − 1/(4 × Hz). It then runs its own clock from the start, rounding the budget adjustment to whole microseconds per output. The comparison table excludes the training intervals. The remaining presentation times are used for scoring only. The reported capture diagnostics, including median arrival-to-screen latency, cover the whole selected window.

The table gives real and total frames per second, the 95th percentile of generated-frame midpoint error and of the absolute change between consecutive real-frame gaps, and the number of intervals within 25 µs of the fastest refresh. The cycle detector looks for both short and long intervals repeating at least three times with a period of 2 to 16 outputs. It lists the two longest distinct patterns by period, in the form `period x full repetitions`. A one-flip phase difference can give the same repeat counts and different individual intervals. The program reports the unshifted and both one-flip comparisons explicitly.

## Model and controls

- **FIFO + timers** assumes one replacement per flip, submitted after the compositor checks timed transactions. Mesa-style scheduling advances the target from presentation feedback, corrects whole missed periods once across outstanding frames, rounds to the refresh phase and subtracts a 500 µs margin. If an eligible pending transaction clears its timer at the pre-update check, the projected presentation time becomes a display deadline. Otherwise a ready image can go at the earliest refresh allowed by its timer.
- **Earlier commit** makes the newest replacement visible to that same check. **No correction** disables only the missed-period correction. **No timers** removes the commit timing constraints and goes at the minimum refresh interval. **Smooth estimate** follows the update estimate alone.
- The model assumes a nonzero refresh period available to the driver, FIFO barriers, commit timing, a full queue, stable work cost and no missed or discarded outputs. It does not simulate focus, GPU execution, panel response, frame generation or an actual KMS driver. It does not predict input latency. The layer's own `target_ns=0` does not reveal what the driver sent later.

The assumptions draw on Mesa 26.3's [Wayland timestamp selection](https://github.com/chaotic-cx/mesa-mirror/blob/mesa-26.3.0/src/vulkan/wsi/wsi_common_wayland.c#L3270-L3344) and Mutter 51's [update duration estimator](https://github.com/GNOME/mutter/blob/gnome-51/clutter/clutter/clutter-frame-clock.c#L541-L582), [variable refresh scheduling](https://github.com/GNOME/mutter/blob/gnome-51/clutter/clutter/clutter-frame-clock.c#L1284-L1338) and [timed transaction handling](https://github.com/GNOME/mutter/blob/gnome-51/src/wayland/meta-wayland.c#L427-L444). These paths vary by version. A matching pattern is a hypothesis to test with the affected driver's Wayland commit timestamps and the compositor's updates. A nested session on another desktop cannot establish the timing of the original physical display.

Run the model tests from the repository root with `scripts/sandbox.sh /usr/bin/env RUSTUP_TOOLCHAIN=stable cargo test --locked --manifest-path engine/rust/Cargo.toml -p fgvk-dispatch --example pacing-sim`.
