# Comparing Reflex wake cutoffs

This CPU experiment models Target FPS with exact simulation markers, one eligible start per output interval, no manual cap and no FIFO. It changes only the extra time allowed after the ordinary cutoff in [the start policy](../../../../docs/spec/rate.md). The separate correction for long holds stays active. The example runs outside the renderer.

From the repository root, run the synthetic search and the example tests in separate copies.

```sh
scripts/sandbox.sh cargo run --release --locked --manifest-path engine/rust/Cargo.toml -p fgvk-policy --example reflex-sweep
scripts/sandbox.sh cargo test --locked --manifest-path engine/rust/Cargo.toml -p fgvk-policy --example reflex-sweep
```

## Model

Each simulation start supplies the time of the next wake by adding the recorded work interval. After the simulated hold, the measured handoff determines the next simulation start. Choosing a different slot therefore changes subsequent wake times. Each run starts with a fresh clock. The model assumes sequential starts and unchanged work and handoff costs. It cannot predict how the driver, game, GPU queues or display will respond to a different schedule.

The example calls the production `Beat::start` with the cutoff shifted by the candidate allowance. The release cannot precede the actual wake. The production `Grid` plans the outputs and feeds the next origin back to the clock. Every baseline release is checked against `Beat::start_with_markers`. Only completed handoffs contribute to a prediction, and a restart clears eligibility until the history fills again.

The search varies the history length, cost estimator, reserve, share of remaining time, maximum allowance and influence of the previous marker's lateness. A budget rule reserves the estimated handoff multiplied by `reserve` from one sixteenth of the interval. It uses `share` of the nonnegative remainder, up to `cap` times the interval. A nonzero `previous_divisor` also limits the allowance to the preceding marker's lateness divided by that number. The estimators use the maximum, second largest, mean or mean excluding values above twice the median. Different parameter combinations can make identical decisions.

## Running with recorded timing

Pass `-- --stdin` after the Cargo arguments to read additional runs from standard input. Pass `--detail` to print individual scores. The sandbox closes its input, so feed the rows from inside it. This small example demonstrates the format.

```sh
scripts/sandbox.sh /usr/bin/bash -euc '
printf "%s\n" "train quiet 160 2" "5800000 180000" "6050000 210000" "check busy 240 1" "4190000 175000" |
  cargo run --release --locked --manifest-path engine/rust/Cargo.toml -p fgvk-policy --example reflex-sweep -- --stdin --detail
'
```

Each header contains `train` or `check`, a label without spaces, target FPS from 30 through 500 and the number of intervals. Each row gives two durations in integer nanoseconds, with positive work and a combined maximum of 250 ms. Use contiguous [Reflex events](../../../../docs/spec/diagnostics.md) from one swapchain at a constant target. Match one sleep to one successful wait and its next simulation marker. Split at gaps, ambiguous matches, changes of mode or rate, joint waits and timeouts.

- Work is `ready_ns` minus the preceding simulation marker. This includes the driver wait.
- Handoff is the current simulation marker minus `ready_ns` minus `hold_ns`. This includes wake jitter. The trace samples readiness just after the decision, so this split is approximate.

## Reading the result

The search ranks rules by the mean percentage change in simulated source FPS across training runs. Every run must have at most the baseline count of markers more than one eighth of an interval from the chosen slot (`outside`) and batches without an output (`empty`). The stricter ranking also requires no increase in mean absolute timing mismatch on any training run. Only the finalists and named controls are evaluated on the separate check runs.

`mismatch_us` measures how far the time between simulation starts differs from the number of planned outputs times the target interval. A marker outside the window can still produce a real frame. These measures describe the source clock and the plan. Measuring midpoint error, display gaps, latency and lost frames requires a display trace.
