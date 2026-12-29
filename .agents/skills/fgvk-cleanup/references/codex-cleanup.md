# Codex chats and assets

Resolve storage from `CODEX_HOME`, falling back to `~/.codex`. Inspect only framegen-vulkan-owned data. Preserve config, credentials, skills, plugins, runtime packages, automations, active sessions, shared databases, and unrelated projects. Never bulk-delete Codex home or shared asset directories.

## Attribute and inventory

Prefer app tools for projects, threads, archived threads, and artifacts; paginate archived results fully. Match canonical project roots under the shared framegen-vulkan directory or a worktree's verified Git common directory/remote, not the word “framegen-vulkan” in a title. A projectless chat needs corroborating metadata or user identification. Use exact source-provided titles in the report.

Inspect `archived_sessions` and session metadata as needed to locate/measure rollouts. A JSONL file's first `session_meta` record identifies its `cwd` and thread ID, but filenames and fork metadata alone do not prove current archive status. Confirm against the app inventory. If necessary, inspect the local state schema and select only identity/path/archive/project fields through a read-only database connection. Database versions are not stable; do not hardcode one or read message bodies/authentication fields. Never alter database records manually.

Inventory `generated_images`, `visualizations`, and `attachments` by owning thread ID; include linked projectless output directories only after verifying ownership. Preserve the current thread and its assets. Archived status does not mean an asset is unused: check retained chats, attached artifacts, source/release artwork references, and ongoing work. If only an original exists, classify it for review rather than calling it a duplicate. Broad directory totals are not automatically reclaimable savings.

Include task-private virtual environments and experiment sandboxes referenced by completed framegen-vulkan threads, even when located outside the repository or Codex home. Follow [temporary experiment environments](storage-map.md#temporary-experiment-environments) to distinguish disposable installations from Codex's own bundled runtime and regular framegen-vulkan build/test tooling. Collect their paths and ownership evidence before deleting the chats that identify them.

For managed worktrees, inspect attachments, status, untracked/ignored inputs, unique commits, and active consumers. Use supported lifecycle tools only for worktrees they can manage. Account for retained recovery snapshots. Do not bypass ownership restrictions by removing checkout directories directly. Archiving the current chat or deleting the current checkout is outside this skill.

## What the user has to know before deleting

The agent deletes no threads. The user deletes them in the app, so tell them what goes with each one: the official [Codex app-server documentation](https://learn.chatgpt.com/docs/app-server#delete-a-thread) says that deleting a thread removes its persisted rollouts and metadata **and spawned descendants**. Include the full descendant set in the report. Leave out a thread if any descendant is running, current, pinned, unrelated, or still needed.

[Archiving](https://learn.chatgpt.com/docs/app-server#archive-a-thread) keeps the conversation data and frees nothing.

After the user has deleted threads, do not assume that attachments, images, visualizations, snapshots, or SQLite files also shrank. Measure again and list what is left.
