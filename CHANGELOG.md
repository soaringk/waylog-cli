# Changelog

User-facing features and critical fixes are documented here from version 0.3.0 onward.

## [0.7.0] - 2026-12-30

### Changed

- **Breaking**: unified Antigravity into a single `antigravity` provider (`antigravity-cli` alias retained) covering `~/.gemini/antigravity-cli/` (`agy` CLI), `~/.gemini/antigravity/` (Antigravity 2.0 App), and `<app-data-dir>/orca/agy-sessions/<hash>/`, with cross-root newest-transcript deduplication across local discovery and `--source` directory imports.

### Removed

- **Breaking**: removed legacy `antigravity-2` (`antigravity-2.0`) and `antigravity-ide` provider names (now rejected with exit code `64`).
- Removed obsolete 1.x Antigravity workspace metadata fallbacks (`history.jsonl`, `cache/last_conversations.json`, and `raw_summary` protobuf decoding); workspace attribution is now read solely from `conversation_summaries.db` (`workspace_uris`, with `conversations_fts` fallback).

## [0.6.3] - 2026-12-30

### Added

- Antigravity (`antigravity` / `antigravity-cli`): automatically discover Orca-managed session pools under `<app-data-dir>/orca/agy-sessions/<hash>/` alongside `~/.gemini/antigravity-cli/`, applying per-pool `conversation_summaries.db` subagent filtering, deduplicating conversations by ID (preferring the newest transcript), and preferring a real workspace path over `orca/chat-scratch` when multiple workspace URIs are recorded.

## [0.6.2] - 2026-12-30

### Added

- Structured JSON export (`--format json --include-tool-calls`): emit optional `"status": "running"` on in-progress asynchronous tool calls (when `is_error` is `null`) across Antigravity, Codex, Cursor, Gemini, Grok, and OpenCode, clearing `status` once a terminal `is_error` (`true`/`false`) or non-running result is recorded.

### Fixed

- Claude / Qoder / QoderWork: emit `is_error: false` for completed Anthropic `tool_result` blocks that omit `is_error` (preserving explicit `true`/`false` and keeping unpaired `tool_use` calls `null`), and retain pure `tool_result` sibling leaves whose parent `tool_use` is on the active branch so parallel tool batches stay paired instead of being pruned.
- Codex: honor native tool outcome fields and derive missing `is_error` and `"running"` status strictly from Codex's deterministic outer runtime envelopes (closed JSON `exit_code`/active-PTY envelopes, shell `Exit code:` / `Process exited` / `Process running` headers, and `js_repl` `Script completed` / `Script failed` / `Script terminated` / `Script timed out` / `Script running with cell ID` headers).
- Antigravity / Cursor / Gemini: preserve `"status": "running"` on partial or content-less in-progress tool records while preserving explicit empty terminal results (`result: ""`) on completed Antigravity `GENERIC` records.

## [0.6.1] - 2026-12-29

### Fixed

- Antigravity (`antigravity`, `antigravity-2`, `antigravity-ide`): parse `GENERIC` tool execution results and error states (`exit_code`, `error`, `status`) and pair them in FIFO order with `PLANNER_RESPONSE.tool_calls` under `--include-tool-calls` without fabricating `tool_call_id` (matching JSON and Markdown export semantics across all providers).
- WorkBuddy: normalize `callId` to `call_id` on `function_call` / `function_call_result` items so tool calls pair reliably even when an item also carries a separate `id`.

## [0.6.0] - 2026-12-29

### Added

- Added `pi`, `cursor-cli`, and `workbuddy` providers (including Pi tree active-branch replay, Cursor CLI `store.db` compaction chain stitching and `<user_query>`/`<timestamp>` parsing, and WorkBuddy soft-delete filtering and `<system-reminder>` stripping).
- Added unified structured tool metadata fields (`tool_name`, `arguments`, `result`, `is_error`, `tool_call_id`) to `--format json` tool parts across all providers.
- Added consistent `--include-subagents` support across all subagent-aware providers (`antigravity*`, `codex`, `cursor`, `cursor-cli`, `dsh`, `gemini`, `grok`, `opencode`), plus independent `--include-auto-reviews` filtering for Codex automated review rollouts.

### Changed

- Consolidated read-only WAL-aware SQLite opening (`providers/sqlite.rs`), byte-level resilient JSONL reading/probing (`providers/jsonl.rs`), active-branch selection (`select_active_branch_indices`), and shared token/status/tag/protobuf helpers into SSOT modules.
- Simplified Codex parsing to `response_item` SSOT (with `compacted.replacement_history` fallback) and omitted invisible harness scaffolding (`developer` messages and injected `user` wrappers) across Codex, DSH, and WorkBuddy so exports match human-visible conversations.
- Unified Claude/Qoder/Pi tree-structured JSONL transcripts on single active linear branch replay in append-only file order, preserving pure linear histories, post-`active-leaf` appends, and dangling-parent prefixes.

### Fixed

- Cursor: added `_v: 18` chunked `composerConvHeaders` support, avoided wiping bubbles on empty inline headers, added `isSubagent` filtering in `find_session`, and fixed numeric chunk ordering.
- Antigravity: preserved `model` and token usage on `PLANNER_RESPONSE`, resolved workspace paths from `conversation_summaries.db` (`workspace_uris`, protobuf `raw_summary`, `conversations_fts`), and eliminated redundant per-session metadata DB opens.
- Claude / Qoder / QoderWork: deduplicated streaming usage by `message.id`, preserved model/tokens on thinking/tool-only events, supported `CLAUDE_CONFIG_DIR` and `~/.config/claude/projects/`, and fixed single-pass `find_session` with sidechain checks.
- Gemini: completed `$patch` replay for tool statuses/thoughts/tokens/model/displayContent, switched `.jsonl` subagent discovery to lightweight header probing, and simplified `.json`/`.jsonl` selection.
- DSH / Grok / OpenCode: streamed DSH discovery headers instead of full `.zstd` decompression, fixed DSH range surface replacement, coalesced multi-update ACP `tool_call_update` records in Grok, and filtered `parent_id` subagents in OpenCode.
- JSONL / JSON export: tolerated isolated malformed lines and truncated multibyte UTF-8 at EOF with a warning while failing zero-valid-record files, and kept paired empty tool results as `null`.

## [0.5.0] - 2026-10-12

### Removed

- Removed `waylog run`, agent launching, process/signal management and background synchronization. Periodic exports use repeated `waylog pull` invocations from an external scheduler.
- Removed run-only provider interfaces, dependencies, demos and tests.

### Added

- Cursor read-only SQLite import with multiple conversations, native ordering, reasoning and tool exchanges.
- DeepSeek Harness current-generation JSONL and Zstandard import, including compaction; Grok Build streamed histories and rewinds.
- Antigravity 2.0 and IDE histories alongside CLI. All three surfaces discover their complete application-wide brain histories, even without workspace mappings.
- OpenCode can import all conversations from a supplied SQLite database without accessing local history.
- `--session` selects a conversation within a supplied database or history artifact.
- Provider-specific source-directory selection avoids importing auxiliary files or obsolete native generations.
- Codex discovery includes archived sessions as well as active history, with the same project scope and targeted session lookup.
- Codex assistant records carry the model recorded in each turn context. Event-only histories are supported without duplicating their mirrors in modern response-item histories.
- Gemini exports native tool calls and patched results with `--include-tool-calls`, and retains display text and recorded thoughts.

### Fixed

- Optional Antigravity project metadata errors do not block transcript exports.
- Cursor and OpenCode isolate malformed conversations during database imports. Targeted imports select the native ID before parsing unrelated conversations.
- Gemini tool-only messages preserve token usage once per native message; Grok text separated only by omitted media stays in one submission.
- Claude-family source directories exclude subagent recordings, and explicit sidechain imports are rejected, preventing child sessions from overwriting their parent. Native session IDs remain authoritative when metadata follows an initial snapshot record.
- Antigravity imports validate native identity-bearing paths and resolve project metadata from the supplied tree.
- JSONL providers tolerate only an unfinished, unterminated final JSON record. Malformed records and newline-terminated incomplete records still fail, rather than silently dropping evidence.
- Gemini JSONL replay applies message replacements, checkpoints, content/tool patches, removals, ordering and rewinds before export. Timestamps do not reorder messages.
- Gemini discovery selects one recording during JSON-to-JSONL migration, retaining a complete snapshot until the append log catches up while honoring explicit edits and rewinds.
- Missing or invalid Gemini timestamps remain absent, and an opaque project hash is never presented as a working directory. `.project_root` supplies the path when available. Subagent recordings are not attributed to the main conversation.
- Normal pulls refresh changed content or metadata even when record counts stay equal. A previously exported conversation rewound to empty is rewritten as an empty export instead of leaving stale answers behind.

### Upgrading

Run a normal pull in each project you want to refresh, using `--format json` for structured exports. Equal-count exports are now checked against the current rendered content, so these changes do not require a one-time `--force`.

## [0.4.2] - 2026-08-17

### Changed

- A tool call and its result are now one `tool` part in `--format json`, matching what the Markdown has always shown. The call stays in `content` and the result it returned appears in `result`. A result is matched by `tool_call_id`, because providers batch parallel calls; a record with no matching id keeps its own part, in recorded order. `message_count` still counts the records a provider wrote, so a paired exchange counts as two.

### Upgrading

This release changes the structured export only. Markdown output is byte-identical, so Markdown histories need nothing. Because pairing does not change `message_count`, existing JSON exports written with `--include-tool-calls` are not stale and an ordinary pull leaves them on the old shape: run `waylog pull --format json --force` once to convert them.

## [0.4.1] - 2026-08-14

### Fixed

- Every provider now treats one request as one message. Claude, Qoder, QoderWork and OpenCode were splitting a request into several turns; over half of local QoderWork requests were split, each `<system-reminder>` becoming its own user turn.
- Text is only split by a block WayLog also exports, such as reasoning or a tool record. Media that WayLog drops no longer breaks a request in two.

## [0.4.0] - 2026-08-14

### Added

- `--format json` writes each session as one structured document with the same hierarchy the Markdown shows: a `turns` array where an assistant turn carries the `parts` the model produced. Programs no longer have to match Markdown headings, which message text can imitate. Markdown remains the default, and both formats can share an output directory.
- Assistant reasoning is now exported. Readable reasoning steps appear as `Reasoning` records, nested with answers and tool exchanges under one `Assistant` section in the order the provider recorded them.

### Fixed

- Recovered assistant content that was silently dropped: Codex `reasoning` items, Claude, Qoder, and QoderWork `thinking` blocks, and OpenCode reasoning that vanished whenever a message had no text part. Encrypted or unsaved reasoning stays absent rather than being reconstructed.
- Codex session identity now comes from a rollout's own first `session_meta`. A resumed or forked rollout replays the sessions it continues, so WayLog misread it as the replayed session and let it overwrite that session's export.
- Codex requests stay one message instead of splitting every content item into its own message, which previously turned a single injected transcript into hundreds of `User` sections.
- Codex `developer` messages are recorded as `System` instead of being discarded.
- An export is rewritten whenever its recorded message count no longer matches the current parse, not only when the count grew.
- A pull no longer adopts, and therefore no longer overwrites, a file it did not write. Restoring sync state previously treated a missing `provider` as a match, so any file in an `--output-dir` carrying a matching `session_id` could be replaced by an export.
- A session whose provider recorded no project location is reported as `null` instead of an empty value.

### Upgrading

This release changes the export layout. Sessions whose message count changes are rewritten by an ordinary pull; run `waylog pull --force` once to convert histories whose count is unchanged, such as Gemini and Antigravity sessions or Claude sessions without reasoning.

## [0.3.3] - 2026-07-23

- Added `--include-tool-calls` to render tool requests and results in readable grouped Tool sections, with complete native payload fallback when normalization is unsafe.
- Preserved provider-recorded conversation content, represented missing timestamps as `null`, and isolated merged-output sync state by provider and output mode.
- Fixed Codex latest-session discovery so long-running sessions are found regardless of their creation-date directory.

## [0.3.2] - 2026-07-22

- Anchored pull to the current project: output defaults to `.waylog/history/`, recursive recovery adds visible descendants, and repeated writes preserve unrelated files.

## [0.3.1] - 2026-07-21

- Added project-scoped Qoder and application-wide QoderWork history parsing.
- Added direct parsing of provider-native files or downloaded provider directory trees, including OpenCode JSON exports.

## [0.3.0] - 2026-07-20

- Added OpenCode history parsing from its local SQLite database.
- Added targeted session export with `--session` and `--output-dir`.
- Added checksum-verified, pre-built binaries for macOS, Linux, and Windows on x64 and ARM64.
- Added current Gemini JSONL history support and fixed cross-platform builds.

[0.3.3]: https://github.com/soaringk/waylog-cli/releases/tag/v0.3.3
[0.3.2]: https://github.com/soaringk/waylog-cli/releases/tag/v0.3.2
[0.3.1]: https://github.com/soaringk/waylog-cli/releases/tag/v0.3.1
[0.3.0]: https://github.com/soaringk/waylog-cli/releases/tag/v0.3.0

[0.7.0]: https://github.com/soaringk/waylog-cli/releases/tag/v0.7.0
[0.6.3]: https://github.com/soaringk/waylog-cli/releases/tag/v0.6.3
[0.6.2]: https://github.com/soaringk/waylog-cli/releases/tag/v0.6.2
[0.6.1]: https://github.com/soaringk/waylog-cli/releases/tag/v0.6.1
[0.6.0]: https://github.com/soaringk/waylog-cli/releases/tag/v0.6.0
[0.5.0]: https://github.com/soaringk/waylog-cli/releases/tag/v0.5.0
