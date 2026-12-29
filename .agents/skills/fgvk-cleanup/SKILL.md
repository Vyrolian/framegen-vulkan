---
name: fgvk-cleanup
description: Find disposable framegen-vulkan storage after releases across the repositories under ~/fgvk and related Codex archived chats, worktrees, generated assets, and temporary test or experiment environments. Report estimated savings, exact paths and what will be kept. The user deletes. Preserve Flatpak caches and regularly used build and release tooling.
---

# framegen-vulkan cleanup

Find what can go from completed builds, packages, investigations, and unused Codex material while retaining the inputs and tools needed for future builds and releases. The usual use is after a release: **there is no age cutoff; recent completed output is eligible too. The result is a concrete cleanup report. Delete nothing: the user does that.**

Cleaning test leftovers is a primary purpose of this skill. Explicitly inspect completed, failed, and abandoned test runs, generated test binaries and sanitizer builds, coverage, logs, screenshots, rendered comparisons, reports, temporary fixtures, and disposable test environments. Include recent results too. Preserve test source, canonical fixtures/baselines, shared tooling and caches, and files still in use; do not retain completed generated results merely because they are test evidence.

## Discover and classify

1. Locate the shared framegen-vulkan directory: normally `/home/deck/fgvk`, otherwise `~/fgvk` or the parent of the current framegen-vulkan checkout. Discover its actual repositories, including historical or experimental checkouts. Inspect each repository's branch, worktree, `AGENTS.md`, `.gitignore`, and owning build/storage guides. Preserve source and local changes. Do not switch branches, commit, push, or delete whole repositories.
2. Read [the storage map](references/storage-map.md). Trace current build scripts and path overrides before classifying storage. Build directories can contain reusable SDKs, Flatpak data, and dependency downloads. Do not treat `build`, `out`, `assets`, `cache`, or Git-ignored status alone as proof of disposability.
3. Measure disk use by filesystem and drill into the largest relevant directories. Use read-only `du -x`/`df` and Git inspection. Use host execution permissions when needed to inspect the actual storage; report inaccessible storage as unmeasured. Do not install tools, build projects, download packages, or clean anything during discovery.
4. Inspect Codex storage using [the Codex procedure](references/codex-cleanup.md). Establish framegen-vulkan ownership from project paths, repository identity, and thread IDs. Protect the current thread, running or otherwise in-use tasks, and unrelated chats. Inspect metadata first; do not dump transcripts or credentials into the report.
5. Inspect [temporary experiment environments](references/storage-map.md#temporary-experiment-environments), including Python virtual environments, one-off Gym/release sandboxes, and temporary prefixes. Follow verified framegen-vulkan/Codex task references outside the repositories into temporary or task-owned directories. Environments made only for completed experiments are eligible for removal, including their private dependencies; being a virtual environment does not automatically make one protected build tooling.
6. Build an exact-path plan: `remove` for verified disposable material, `keep` for protected/reusable material, and `review` for uncertain ownership or unavailable deletion mechanisms. Resolve uncertainty independently where possible. Include eligible archived chats, generated assets, and disposable environments, not just repository builds.

Propose removing all verified disposable output, including recent completed fgvk Gym runs and post-release candidates. Do not retain extra copies merely because they are recent or once supported a release. Preserve candidates or inputs still actively needed by a build, release, or investigation, and explain why. Disclose that deleting Gym results loses those local historical measurements. Curated fgvk Traces archives remain protected. Removing incremental build trees causes recompilation next time; retained dependency caches avoid unnecessary downloads.

## Measure and report

Write a temporary JSON plan outside every deletion target. Each entry has an absolute `path`, `decision` (`remove`, `keep`, or `review`), and `reason`. Optional labels such as `repository` and `thread_id` may be included. Split mixed trees into explicit children: list `engine/build/cache` as `keep` and verified disposable siblings separately. Never propose deleting a parent with a protected child.

For managed environments, also record the owning manager/runtime, host, exact resource ID or environment prefix, and its targeted removal operation. Measure these through the owner's read-only inventory; the filesystem helper only measures literal paths. Do not count a managed environment's mounted directory both as repository data and environment storage, or remote disk savings as local free space.

```json
{
  "entries": [
    {"path": "/absolute/framegen-vulkan/engine/build/cache", "decision": "keep", "reason": "Reusable build dependencies"},
    {"path": "/absolute/framegen-vulkan/engine/out/framegen-vulkan-vX.Y.Z-linux.tar.xz", "decision": "remove", "reason": "Completed release's local candidate archive"}
  ]
}
```

Run the bundled read-only helper with resolved paths:

```bash
python3 /path/to/fgvk-cleanup/scripts/measure.py /tmp/fgvk-cleanup-plan.json > /tmp/fgvk-cleanup-measurement.json
```

The helper has no deletion mode. It rejects overlapping roots and symlinked path ancestors, does not follow symlinks or descend into mounts, counts allocated blocks once per inode, and excludes hard-linked data from reclaimable bytes unless all links are selected for removal. It reports errors and metadata fingerprints for rechecking. It measures a plan; it does not decide whether deletion is safe. Estimates do not account for snapshots, reflink sharing, compression, or files held open by processes. Do not include incomplete rows or `review` entries in promised savings.

Present a concise report containing:

- Estimated reclaimable GiB, per-repository/category subtotals, and exact paths or a linked complete manifest. Identify storage that was not measured.
- A dedicated test-cleanup subtotal covering fgvk Gym and each repository's generated test output and temporary environments. Identify what was inspected, what is kept, and any test-storage area that could not be checked; do not double-count environments in the overall total.
- A separate Codex subtotal with exact chat titles/IDs and the deletion scope, including descendants. State that deletion is permanent.
- A disposable-environment subtotal with exact paths or resource IDs, the completed framegen-vulkan task that created each, and why it is no longer used by regular builds or tests. Identify shared environments retained for future work.
- What is kept and why, with measured sizes where practical: Flatpak caches/SDKs, toolchains, dependency caches, active work, source, installed framegen-vulkan, and durable evidence.
- Unresolved opportunities and sizes, excluded from the proposed total; explain why and what removal would lose.
- Expected rebuild cost, estimation limits, and free space on affected filesystems before cleanup.

Keep the report and plan for a later measurement.

## Hand the list over

The first rule in `AGENTS.md` forbids agents to delete folders with their contents, also after a yes. This skill therefore ends with the report:

1. Re-run the measurement and leave out what changed or is in use again.
2. Give the user the exact paths with their sizes, one per line, sorted by size, and what each one was. The user deletes them.
3. For Codex threads give the exact titles and IDs. The user deletes them in the app.
4. If the user says that it is done, measure again and report the change in free space.

Never write a script or a command for the user that deletes by pattern. A folder that `engine/scripts/own-folder` made is removed by the script that made it, not here.

Finish with the exact branch and staged/committed/pushed state of repositories involved. This skill does not deploy or change installed framegen-vulkan components.
