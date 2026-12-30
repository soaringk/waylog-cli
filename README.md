# WayLog CLI

[![GitHub license](https://img.shields.io/github/license/soaringk/waylog-cli?style=flat-square)](https://github.com/soaringk/waylog-cli/blob/main/LICENSE)
![Rust](https://img.shields.io/badge/built_with-Rust-dca282.svg?style=flat-square)

**Seamlessly sync, preserve, and version-control your AI coding conversations locally.**

WayLog CLI is a lightweight tool written in Rust that exports supported AI coding histories into clean, searchable local Markdown files. Stop losing your context to session timeouts—WayLog CLI helps you own your AI history locally.

[中文文档](README_zh.md) | [English](README.md)

---

## ✨ Features

- **📦 Project Recovery**: `pull` restores provider sessions associated with the current project.
- **🗂️ Workspace Recovery**: `pull --recursive` includes visible descendant projects and aggregates their sessions into the current project's WayLog history.
- **🌐 Global Local Recovery**: `pull --all` collects all local sessions across every project directly from each provider's native data store.
- **📝 Markdown Native**: All history is saved as high-quality Markdown files with frontmatter metadata.

## 🚀 Installation

### macOS / Linux

```bash
curl -fsSL https://raw.githubusercontent.com/soaringk/waylog-cli/main/scripts/install.sh | sh
```

### Windows PowerShell

```powershell
irm https://raw.githubusercontent.com/soaringk/waylog-cli/main/scripts/install.ps1 | iex
```

The installers select the matching GitHub Release binary for macOS, Linux, or Windows on x64 or ARM64 and verify its SHA-256 checksum. Set `WAYLOG_VERSION` (for example, `0.3.2`) before running the installer to pin a release instead of using the latest version.

## 💡 Usage

### Full Sync / Recover History (`pull`)

`pull` reads the current project and writes to its `.waylog/history/`; ancestors never affect it. `--recursive` (`-r`) discovers local sessions directly from each provider's store and keeps sessions under the current directory tree (plus sessions with no recorded project path), skipping hidden descendants unless `-H` / `--hidden` is passed. `--all` (`-a`) collects all local sessions across all projects directly from each provider's native data store. Use `--output-dir` to replace the destination.

```bash
# Pull all history for the current project
waylog pull

# Recover one workspace, including descendant projects, into one history
waylog pull --recursive

# Pull all local history across all projects directly from provider stores
waylog pull --all
waylog pull --all --output-dir <directory>

# Include tool calls and results as Tool sections
waylog pull --include-tool-calls

# Include subagent sessions (skipped by default)
waylog pull --include-subagents

# Include automated approval/review sessions such as Codex Guardian (skipped by default)
waylog pull --include-auto-reviews

# Write structured JSON for programs instead of Markdown
waylog pull --format json

# Choose the output directory for any pull mode
waylog pull --recursive --output-dir <directory>

# Pull one local session into a caller-managed directory
waylog pull --provider opencode --session <session-id> --output-dir <directory>

# Parse one uploaded artifact or a downloaded provider directory without local history discovery
waylog pull --provider codex --source <conversation/codex> --output-dir <directory>
```

A source directory may contain contributor subdirectories. Run the command once per downloaded provider directory; supplied artifacts use the same incremental content comparison as local pulls, skipping unchanged exports unless `--force` is passed. Repeated pulls to one `--output-dir` update processed sessions without deleting other files.

Tool calls are omitted by default. `--include-tool-calls` groups each recognized request and response into one `Tool` section, removes stable protocol wrappers for readability, and falls back to the complete native payload when normalization is unsafe. Existing Markdown is rewritten when this mode changes.

### Output formats

Markdown is the default because histories are mostly read by people. Programs should use `--format json`, which writes one structured document per session with the same hierarchy the Markdown shows: a `turns` array where a user or system turn carries `content`, and an assistant turn carries the `parts` the model produced — each part a `reasoning`, `message`, or `tool` kind, in recorded order.

```json
{
  "provider": "codex",
  "session_id": "019ffb27-9f2f-7822-a84a-c3f244e5d57f",
  "project": "/path/to/project",
  "started_at": "2026-08-13T12:47:14.819+00:00",
  "updated_at": "2026-08-13T13:10:00.000+00:00",
  "message_count": 78,
  "include_tool_calls": false,
  "turns": [
    { "role": "user", "timestamp": "2026-08-13T12:47:14.819+00:00", "content": "..." },
    {
      "role": "assistant",
      "timestamp": "2026-08-13T12:48:08.449+00:00",
      "parts": [
        { "kind": "reasoning", "timestamp": "2026-08-13T12:48:08.449+00:00", "content": "..." },
        { "kind": "message", "timestamp": "2026-08-13T12:48:11.002+00:00", "content": "...", "model": "..." }
      ]
    }
  ]
}
```

Records stay in the order the provider wrote them, which is causal order: input sent while the assistant is working appears between assistant turns rather than folded into an earlier one. To read what the assistant said, take every `parts` entry whose `kind` is `message`.

A `tool` part is one exchange: the call in `content` and structured fields (`tool_name`, `arguments`, `result`, `is_error`, `tool_call_id`) matched by `tool_call_id`. Providers batch parallel calls, so a result is matched by its id rather than by position. A tool record with no matching id keeps its own part, in recorded order, because nothing links it to a call. `message_count` counts the records a provider wrote, so a paired exchange counts as two.

Do not recover structure by matching Markdown headings: message text can contain lines that look exactly like them, so extraction from Markdown is approximate by nature. `--format json` exists for that reason. Absent values stay `null`; `tool_name`, `arguments`, `result`, `is_error`, and `tool_call_id` appear on every `tool` part (with `null` when absent), while `status` (emitted as `"running"` only for in-progress asynchronous tool calls when `is_error` is `null`), `model`, `tokens`, `tool_calls`, and `thoughts` appear only when applicable.

Both formats hold the same content and use the same filename with a different extension, so one directory can hold both.

### Conversation layout

Each user turn is a `## 👤 User` section. Everything the assistant produced in reply belongs to one `## 🤖 Assistant` section, whose steps are nested in recorded order:

| Subsection | Content |
|------------|---------|
| `### 🧠 Reasoning` | One readable reasoning step, when the provider stored its text. |
| `### 💬 Message` | One answer the assistant addressed to you. |
| `### 🛠️ Tool` | One request and its result, only with `--include-tool-calls`. |

Providers encrypt or omit most verbatim chains of thought. WayLog exports only the reasoning text a provider actually recorded and never reconstructs the rest, so an assistant turn can hold fewer reasoning steps than the model took.

![WayLog Pull Demo](demo/pull.gif)

## 📂 Supported Providers

| Provider | Status | Description |
|----------|--------|-------------|
| **Antigravity** | 🚧 Beta | CLI (`antigravity`), 2.0 (`antigravity-2`) and IDE (`antigravity-ide`); reads conversations in each surface’s brain directory, preserving model and token metadata. |
| **Claude Code** | 🚧 Beta | Reads `CLAUDE_CONFIG_DIR`, `~/.claude/projects/`, or `~/.config/claude/projects/`, replaying the active branch and deduplicating streaming usage. |
| **Gemini CLI** | 🚧 Beta | Reads JSON snapshots and JSONL logs under `~/.gemini/tmp/`, replaying edits, patches, and rewinds. |
| **Codex** | 🚧 Beta | Reads `~/.codex/sessions/` and `archived_sessions/` from `response_item` records with turn models and token usage. |
| **OpenCode** | 🚧 Beta | Reads local SQLite sessions (WAL-safe read-only), supplied SQLite databases, and official JSON session exports. |
| **Pi** | 🚧 Beta | `pi`; reads project-scoped JSONL sessions from `~/.pi/agent/sessions/`, replaying the active tree branch and pairing `toolCall`/`toolResult` records. |
| **Cursor** | 🚧 Beta | Opens application-wide `state.vscdb` read-only (WAL-safe) and expands conversations with native ordering, reasoning, and tools. |
| **Cursor CLI** | 🚧 Beta | `cursor-cli`; reads project-scoped `store.db` blobs under `~/.cursor/chats/`, following compaction chains, reasoning, and tool calls/results. |
| **DeepSeek Harness** | 🚧 Beta | `dsh`; reads the newest project-scoped JSONL generation under `~/.dsh/sessions/`, including Zstandard compression and range surface replacement. |
| **Grok Build** | 🚧 Beta | `grok`; reads project-scoped `updates.jsonl` under `~/.grok/sessions/`, replaying streamed chunks, coalesced tool updates, and rewinds. |
| **Qoder** | 🚧 Beta | Reads project-scoped Qoder CLI/IDE JSONL sessions from `~/.qoder/projects/`, matching by recorded `cwd` (with `workspace-directories` fallback) and `active-leaf` branch selection. |
| **QoderWork** | 🚧 Beta | Reads application-wide QoderWork tasks from `~/.qoderwork/projects/`. |
| **WorkBuddy** | 🚧 Beta | `workbuddy`; reads project-scoped JSONL sessions under `~/.workbuddy-ai/projects/`, skipping soft-deleted tasks from `workbuddy.db` and stripping `<system-reminder>` scaffolding. |

`--include-subagents` opts into subagent sessions across providers that mark them (`antigravity*`, `codex`, `cursor`, `cursor-cli`, `dsh`, `gemini`, `grok`, `opencode`); by default subagents are skipped.

Codex scans both `~/.codex/sessions/` and `~/.codex/archived_sessions/`, limiting project pulls to the requested project and collecting all rollouts under `--all`. Worker subagents and automated approval/review rollouts (such as Guardian reviews) are skipped independently by default, and can be opted into separately with `--include-subagents` and `--include-auto-reviews`. Parsing uses `response_item` as the single source of truth (falling back to `compacted.replacement_history` when no prior records exist), omits internal `developer` messages and harness-injected `user` boilerplate so exports match human-visible turns, honors native tool outcome fields while deriving missing `is_error` and `"running"` status strictly from Codex’s own outer runtime envelopes (closed JSON `exit_code` / active-PTY envelopes, shell `Exit code:` / `Process exited` / `Process running` header blocks, and `js_repl` `Script completed` / `Script failed` / `Script terminated` / `Script timed out` / `Script running with cell ID` header blocks), and attributes model and token usage from `turn_context` and `token_count`.

Gemini reads JSON snapshots and JSONL logs, preferring `.jsonl` when both exist for the same session, and replays replacements, checkpoints, `$patch` updates (including tool status changes), and rewinds in provider order. Explicit `--source` files are always parsed as supplied. It uses nonempty `displayContent` when recorded, retains readable thoughts, and includes tool calls/results with `--include-tool-calls`. A missing or invalid time stays absent. The project path comes from `.project_root` when available; a hash is not a working directory.

JSONL parsers read at the byte level, tolerating isolated malformed lines or an unfinished final record (including truncated multibyte UTF-8 at EOF) with a warning so valid records still export; files with zero valid records and parse errors fail that session and leave its previous export untouched. Pulls compare equal-count exports with freshly rendered content, so message edits and metadata changes also refresh them while unchanged exports stay untouched unless `--force` is passed. If an already exported conversation becomes empty after a rewind, its export is rewritten with no turns; unrelated files are untouched.

Claude-family source directories exclude subagent recordings; explicit subagent/sidechain imports are rejected because they can reuse the parent session identity. Active branch replay follows `uuid`/`parentUuid`/`logicalParentUuid` (and Qoder `active-leaf`), streaming usage is deduplicated by `message.id`, and completed Anthropic `tool_result` blocks that omit `is_error` emit `is_error: false` (while unpaired `tool_use` calls keep `is_error: null`).

DSH omits internal `system/message` and `developer/message` prompts so exports reflect the human-visible conversation.

Qoder follows the current project. QoderWork tasks usually have no working directory, so `waylog pull --provider qoderwork` collects all QoderWork sessions into the current WayLog history.

Antigravity’s surface roots are `~/.gemini/antigravity-cli/` (plus Orca-managed `antigravity-cli` session pools under `<app-data-dir>/orca/agy-sessions/<hash>/`), `~/.gemini/antigravity/` and `~/.gemini/antigravity-ide/`. Discovery is application-wide, deduplicates conversations by ID across pools (preferring the newest transcript), and skips child subagent conversations recorded in each pool’s `conversation_summaries.db` unless `--include-subagents` is set; an unrecorded project path stays absent. Project paths are read from CLI `history.jsonl`, `cache/last_conversations.json`, or `conversation_summaries.db` (preferring a real workspace over `orca/chat-scratch` when multiple URIs are recorded), and missing or unreadable project metadata does not prevent transcript export. Native `model` and token counts on `PLANNER_RESPONSE` events are preserved, and `--include-tool-calls` pairs `PLANNER_RESPONSE` tool calls with their following `GENERIC` execution results and error states.

For collected Antigravity histories, retain `brain/<session-id>/.system_generated/logs/transcript[_full].jsonl` beneath the copied surface root. Keep its `history.jsonl` or cache alongside `brain/` when project metadata is needed. Detached transcripts with an ambiguous identity are rejected. Metadata is read from the supplied tree.

An explicit `--source` file is parsed as supplied. For a directory, the provider selects native history artifacts, excluding auxiliary files and obsolete generations. A database can produce several independent sessions; combine `--session` with `--source` to select one by ID. A missing ID fails. Database imports report malformed conversations separately while exporting the valid ones.

```bash
waylog pull --provider cursor --format json
waylog pull --provider dsh --source /path/to/dsh/sessions --include-tool-calls
waylog pull --provider cursor --source /path/to/state.vscdb --session CONVERSATION_ID
```

### Development build

```bash
git clone https://github.com/soaringk/waylog-cli.git
cd waylog-cli
cargo build --release --locked
```

## 🤝 Contributing

Contributions are welcome! Please feel free to submit a Pull Request.

## 📄 License

Distributed under the Apache License 2.0. See `LICENSE` for more information.
