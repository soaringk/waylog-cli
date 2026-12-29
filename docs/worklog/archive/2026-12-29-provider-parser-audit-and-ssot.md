# Provider parser audit, SSOT consolidation, and new sources

Status: completed

## Goal

Audit and fix all provider parsers against latest upstream formats, simplify redundant legacy compatibility into SSOT helpers, integrate `cursor-cli` and `workbuddy` (referenced from `grapeot/ai_session_export`), and verify rendered exports faithfully represent what humans see in each agent app while honoring all CLI options.

## Scope & Acceptance Criteria

- Shared SSOT layer:
  - `providers/sqlite.rs`: WAL-aware read-only SQLite opening (`mode=ro` when `-wal` exists, else `mode=ro&immutable=1`) and schema probing helpers.
  - `providers/jsonl.rs`: byte-level `read_until(b'\n')`, multibyte UTF-8 EOF tolerance, shared `probe_jsonl`, plus sync `parse_jsonl_bytes` reused by `dsh.rs`.
  - `providers/base.rs`: fix `tool_call_id` & `is_result_payload`, shared `TokenUsage::non_zero`, `status_is_error`, `single_session_result`, `extract_tag_bodies`, `hex_nibble`, `protobuf_bytes_fields`, and unified `select_active_branch_indices`.
  - `providers/mod.rs`: wire `DiscoveryOptions.include_subagents` consistently across all providers that record subagent metadata.
- Provider parser fixes & legacy removal:
  - `pi`: replay active branch via `id`/`parentId` tree; `model_change` fallback.
  - `cursor`: support latest `_v: 18` `composerConvHeaders`, prevent empty `fullConversationHeadersOnly: []` from wiping bubbles, order fallback by `createdAt`, targeted SQL prefix lookup for `--session` + `find_session`, defensive `isSubagent` column probe, `richText` whitespace fallback, remove legacy inline `conversation` fallback.
  - `opencode`: filter `parent_id` subagents by default (honor `--include-subagents`), preserve `model`/`tokens` on reasoning/tool-only messages, `paths_equivalent` matching, graceful missing DB in `find_session`.
  - `claude` / `qoder` / `qoderwork`: deduplicate `message.id` usage and preserve `model`/`tokens` on thinking/tool-only events, `parentUuid`/`logicalParentUuid` active-branch replay on forks/rewinds, unify `is_main_session` into `probe_jsonl_session`, `CLAUDE_CONFIG_DIR` & `~/.config/claude/projects`, drop `encode_project_path_legacy` & decouple Qoder workspace event cleanly, `qoderwork` single-pass `find_session` with `is_main_session` guard.
  - `codex`: SSOT on `response_item` (drop legacy `event_msg` `user_message`/`agent_message`/`item_completed` fallback), preserve `session_meta.cwd` without `turn_context` overwrite, parse `token_count.last_token_usage`, include `"text"` in `join_consecutive_text`, support `session_id` key, honor `should_skip` in `find_session`, handle `compacted.replacement_history` when no prior items exist.
  - `gemini`: complete `$patch` replay (including `toolCalls[].status`, `thoughts`, `tokens`, `displayContent`, `model`, new tool calls), tolerant serde for optional/null token & thought & toolCall fields, fallback session time range, `paths_equivalent` on `.project_root`, simplify `.json`/`.jsonl` selection (drop redundant double-parse migration heuristic), honor `--include-subagents`.
  - `antigravity`: optional `event_type`/`source`, skip empty `thinking`, read `conversations_fts` (`chunk_index = -1`) & `raw_summary` protobuf field 9 for `project_path`, O(1) `find_session`, O(N) `select_source_paths`.
  - `dsh`: reuse `jsonl.rs` byte-level parser, range-based `surfaceOp: replace`, `paths_equivalent`, honor `--include-subagents`, flexible token/content parsing.
  - `grok`: coalesce multiple ACP `tool_call_update` events per `toolCallId`, fix empty `displayText`/`modelId` fallback, `paths_equivalent`, optional `summary.json` fallback for standalone `--source`, honor `--include-subagents`.
- New providers:
  - `cursor-cli`: `~/.cursor/chats/<md5(cwd)>/<session-uuid>/store.db` + `meta.json`, protobuf root snapshot ordering, compaction root-chain stitching, `<user_query>` / `<timestamp>` extraction, reasoning & tool-call/tool-result support, `subagentInfo` filtering.
  - `workbuddy`: `~/.workbuddy-ai/projects/<encoded-cwd>/<uuid>.jsonl` + `workbuddy.db` (`deleted_at` filter), Responses-style message/reasoning/tool parsing, `<system-reminder>` stripping & `<user_query>` extraction.
- Verification:
  - Full synthetic unit & CLI integration tests: 168 unit + 22 CLI tests passing (`cargo test --offline --locked --all-features`).
  - Read-only smoke validation against local histories (`antigravity` 27/27, `antigravity-2` 49/49, `codex` 40/42 [2 empty], `dsh` 30/31 [1 empty], `opencode` 1/1, `pi` 17/17; 0 failures; temp outputs deleted).
  - `cargo fmt --all -- --check`, `cargo clippy --offline --locked --all-features -- -D warnings`, `cargo build --offline --locked --release`, `git diff --check` all passed with 0 errors/warnings.
  - Two-pass independent Codex CLI (`gpt-6.3-astra`) review plus a fresh-context anti-bloat subagent review completed; all confirmed real bugs and performance regressions fixed (`dsh` streaming header read, `antigravity` O(1) subagent check, `gemini` lightweight discovery probe, `cursor` `find_session` subagent filter, `workbuddy` unclosed `<system-reminder>` preservation, `codex` per-item prefix stripping, `json.rs` empty paired tool result), and overly defensive bloat removed (`/tmp` WAL staging copy, NUL stripping, legacy-only error detectors, duplicate helpers).
  - Durable conclusions promoted into `docs/` and `README.md` / `README_zh.md`.
