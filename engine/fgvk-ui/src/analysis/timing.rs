//! Match source frames to simulation, GPU and presentation timestamps.

use super::*;

struct BenchPoint {
    app: Option<u64>,
    sim: Option<u64>,
    segment: usize,
}

impl Capture {
    fn app_time(&self, key: Source, first_call: u64) -> Option<u64> {
        if let Some(exact) = self.app.get(&key) {
            return exact.value().filter(|&at| at <= first_call);
        }
        let mut candidates = self
            .legacy_app
            .get(&(key.0, key.2))?
            .iter()
            .copied()
            .filter(|&at| at <= first_call && first_call - at <= LEGACY_APP_LIMIT);
        let at = candidates.next()?;
        candidates.next().is_none().then_some(at)
    }

    fn simulation_by_app(&self) -> HashMap<(u64, u64), Observation<u64>> {
        let mut app_times: HashMap<u64, Vec<u64>> = HashMap::new();
        for (&(pid, _, _), app) in &self.app {
            app_times.entry(pid).or_default().extend(app.value());
        }
        for (&(pid, _), times) in &self.legacy_app {
            app_times.entry(pid).or_default().extend(times);
        }
        for times in app_times.values_mut() {
            times.sort_unstable();
            times.dedup();
        }
        let mut simulations: HashMap<_, Observation<u64>> = HashMap::new();
        for (&(pid, _), markers) in &self.markers {
            let (Some(sim), Some(present), Some(times)) = (
                markers.simulation.value(),
                markers.present.value(),
                app_times.get(&pid),
            ) else {
                continue;
            };
            if sim >= present {
                continue;
            }
            let begin = times.partition_point(|&at| at < present.saturating_sub(MARKER_TOLERANCE));
            let end = times.partition_point(|&at| at <= present.saturating_add(MARKER_TOLERANCE));
            if let [at] = times[begin..end] {
                if sim < at {
                    simulations.entry((pid, at)).or_default().add(sim);
                }
            }
        }
        simulations
    }

    fn benchmark_points(
        &self,
        segments: &[Segment],
        segment_windows: &SegmentWindows,
    ) -> HashMap<Source, BenchPoint> {
        let simulations = self.simulation_by_app();
        let mut source_calls = HashMap::<_, (u64, u64)>::new();
        for output in self.outputs.values().filter_map(Observation::value) {
            let (first, phases) = source_calls.entry(output.key).or_insert((output.at, 0));
            *first = (*first).min(output.at);
            *phases |= 1 << output.phase;
        }
        let mut app_matches = HashMap::new();
        let mut app_uses = HashMap::new();
        for (&key, &(first, _)) in &source_calls {
            if let Some(app) = self.app_time(key, first) {
                app_matches.insert(key, app);
                *app_uses.entry((key.0, app)).or_insert(0usize) += 1;
            }
        }
        let mut points = HashMap::new();
        for (key, (first, phases)) in source_calls {
            let Some(windows) = segment_windows.get(&(key.0, key.1)) else {
                continue;
            };
            let app = app_matches
                .get(&key)
                .copied()
                .filter(|&at| app_uses[&(key.0, at)] == 1);
            let t = app.unwrap_or(first);
            let slot = windows.partition_point(|&(_, end, _)| end <= t);
            let Some(&(begin, _, segment)) = windows.get(slot) else {
                continue;
            };
            if t < begin {
                continue;
            }
            let multiplier = segments[segment].first.multiplier;
            if !(1..=5).contains(&multiplier) {
                continue;
            }
            let mask = (0..multiplier).fold(0u64, |mask, ordinal| {
                mask | (1 << (ordinal * (60 / multiplier)))
            });
            // The summary's settings may have changed within this second. Keep only
            // batches whose observed phases agree with it, including incomplete batches.
            if phases & !mask != 0 || (multiplier > 1 && phases & (1 << (60 / multiplier)) == 0) {
                continue;
            }
            let sim = app.and_then(|at| simulations.get(&(key.0, at))?.value());
            points.insert(key, BenchPoint { app, sim, segment });
        }
        points
    }

    pub(super) fn collect_timings(&self, segments: &mut [Segment], windows: &SegmentWindows) {
        let points = self.benchmark_points(segments, windows);
        for (key, gpu) in &self.gpu {
            if let (Some(point), Some((start, end))) = (points.get(key), gpu.value()) {
                segments[point.segment]
                    .timing
                    .gpu_cost
                    .extend(subtract(end, start));
            }
        }
        self.collect_presentation(segments, &points);
    }

    fn collect_presentation(&self, segments: &mut [Segment], points: &HashMap<Source, BenchPoint>) {
        let mut presentation = Vec::new();
        let mut used_outputs: HashMap<OutputFeedback, usize> = HashMap::new();
        let mut commits = HashMap::new();
        for (&key, request) in &self.requests {
            let Some(request) = request.value() else {
                continue;
            };
            let identity = (key.0, request.key.1, key.2);
            let Some(output) = self.outputs.get(&identity).and_then(Observation::value) else {
                continue;
            };
            if request.key != output.key
                || request.generated != (output.phase != 0)
                || !(output.at..=output.finished).contains(&request.at)
            {
                continue;
            }
            *used_outputs.entry(identity).or_default() += 1;
            let Some(outcome) = self.outcomes.get(&key).and_then(Observation::value) else {
                continue;
            };
            let commit = match outcome {
                Outcome::Shown {
                    at,
                    output: screen,
                    sequence,
                    ..
                } => Some((key.0, key.1, screen, at, sequence)),
                Outcome::Discarded => None,
            };
            if let Some(commit) = commit {
                *commits.entry(commit).or_insert(0usize) += 1;
            }
            if let Some(point) = points.get(&output.key) {
                presentation.push((key, point, output, outcome, commit));
            }
        }
        presentation.retain(|(key, _, output, _, commit)| {
            used_outputs[&(key.0, output.key.1, key.2)] == 1
                && commit.is_none_or(|identity| commits[&identity] == 1)
        });
        presentation.sort_unstable_by_key(|(key, point, output, _, _)| {
            (point.segment, key.1, output.ordinal)
        });
        let mut prior = None;
        for (key, point, output, outcome, _) in presentation {
            let timing = &mut segments[point.segment].timing;
            let Outcome::Shown {
                at,
                output: screen,
                flags,
                ..
            } = outcome
            else {
                timing.discarded += 1;
                continue;
            };
            if !output.success || at < output.at {
                continue;
            }
            timing.shown += 1;
            timing.vsync += u64::from(flags & 1 != 0);
            timing.zero_copy += u64::from(flags & 8 != 0);
            if output.phase == 0 {
                if let Some(app) = point.app {
                    timing.app_to_real.extend(subtract(at, app));
                    if let Some(sim) = point.sim {
                        timing.sim_to_app.extend(subtract(app, sim));
                        timing.sim_to_real.extend(subtract(at, sim));
                    }
                }
            } else if let Some(latency) = point.sim.and_then(|sim| subtract(at, sim)) {
                timing
                    .sim_to_generated
                    .entry(output.phase)
                    .or_default()
                    .push(latency);
            }
            if let Some((group, ordinal, previous)) = prior {
                if group == (point.segment, key.1, screen, flags)
                    && output.ordinal.checked_sub(1) == Some(ordinal)
                {
                    timing.display_gap.extend(subtract(at, previous));
                }
            }
            prior = Some(((point.segment, key.1, screen, flags), output.ordinal, at));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn close_markers_and_legacy_presents_with_multiple_candidates_stay_unmatched() {
        let mut capture = Capture::default();
        capture.legacy_app.insert((1, 1), vec![10 * MS, 11 * MS]);
        let marker = capture.markers.entry((1, 1)).or_default();
        marker.present.add(10 * MS);
        marker.simulation.add(MS);
        assert!(capture.simulation_by_app().is_empty());
        assert_eq!(capture.app_time((1, 22, 1), 12 * MS), None);

        capture.app.entry((1, 22, 1)).or_default().add(11 * MS);
        assert_eq!(capture.app_time((1, 22, 1), 12 * MS), Some(11 * MS));
    }
}
