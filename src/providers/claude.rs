use super::jsonl::{probe_jsonl, JsonlReader};
use crate::error::{Result, WaylogError};
use crate::providers::base::*;
use crate::utils::path;
use async_trait::async_trait;
use serde::Deserialize;
use std::collections::HashMap;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use tokio::fs;

pub struct ClaudeProvider {
    data_dir: Option<PathBuf>,
}

impl ClaudeProvider {
    pub fn new() -> Self {
        Self { data_dir: None }
    }

    #[cfg(test)]
    fn with_data_dir(data_dir: PathBuf) -> Self {
        Self {
            data_dir: Some(data_dir),
        }
    }

    fn data_dirs(&self) -> Result<Vec<PathBuf>> {
        if let Some(data_dir) = &self.data_dir {
            return Ok(vec![data_dir.clone()]);
        }
        if let Some(config_dir) = std::env::var_os("CLAUDE_CONFIG_DIR").filter(|v| !v.is_empty()) {
            return Ok(vec![PathBuf::from(config_dir).join("projects")]);
        }

        let primary = path::get_ai_data_dir("claude")?.join("projects");
        let alt = path::home_dir()?.join(".config/claude/projects");
        let mut dirs = Vec::new();
        if primary.is_dir() {
            dirs.push(primary.clone());
        }
        if alt.is_dir() && alt != primary {
            dirs.push(alt);
        }
        if dirs.is_empty() {
            dirs.push(primary);
        }
        Ok(dirs)
    }

    async fn session_dirs(&self, project_path: &Path) -> Result<Vec<PathBuf>> {
        let mut encoded = vec![path::encode_path_claude(project_path)];
        if let Ok(canonical) = fs::canonicalize(project_path).await {
            let canonical_encoded = path::encode_path_claude(&canonical);
            if canonical_encoded != encoded[0] {
                encoded.push(canonical_encoded);
            }
        }
        let mut dirs = Vec::new();
        for root in self.data_dirs()? {
            for key in &encoded {
                dirs.push(root.join(key));
            }
        }
        Ok(dirs)
    }
}

pub(super) async fn child_directories(root: &Path) -> Result<Vec<PathBuf>> {
    if !root.is_dir() {
        return Ok(Vec::new());
    }

    let mut directories = Vec::new();
    let mut entries = fs::read_dir(root).await?;
    while let Some(entry) = entries.next_entry().await? {
        if entry.file_type().await?.is_dir() {
            directories.push(entry.path());
        }
    }
    Ok(directories)
}

pub(super) async fn main_session_files(directories: &[PathBuf]) -> Result<Vec<PathBuf>> {
    let mut candidates = Vec::new();

    for directory in directories {
        if !directory.is_dir() {
            continue;
        }

        let mut entries = fs::read_dir(directory).await?;
        while let Some(entry) = entries.next_entry().await? {
            let session_path = entry.path();
            if session_path.is_file()
                && session_path.extension().and_then(|value| value.to_str()) == Some("jsonl")
            {
                match is_main_session(&session_path).await {
                    Ok(true) => {
                        let modified = fs::metadata(&session_path).await?.modified()?;
                        candidates.push((session_path, modified));
                    }
                    Ok(false) => {}
                    Err(error) => {
                        tracing::warn!(
                            path = %session_path.display(),
                            %error,
                            "Skipping unreadable session candidate during discovery"
                        );
                    }
                }
            }
        }
    }

    candidates.sort_by_key(|candidate| std::cmp::Reverse(candidate.1));
    Ok(candidates
        .into_iter()
        .map(|candidate| candidate.0)
        .collect())
}

pub(super) async fn select_main_source_paths(paths: Vec<PathBuf>) -> Result<Vec<PathBuf>> {
    let mut selected = Vec::new();
    for path in paths {
        if path
            .extension()
            .is_some_and(|extension| extension == "jsonl")
            && !is_subagent_path(&path)
            && is_main_session(&path).await?
        {
            selected.push(path);
        }
    }
    Ok(selected)
}

fn is_subagent_path(path: &Path) -> bool {
    path.components()
        .any(|component| component.as_os_str() == "subagents")
}

fn sidechain_identity_error(path: &Path) -> WaylogError {
    WaylogError::PathError(format!(
        "Cannot export sidechain transcript {} without an independent session identity",
        path.display()
    ))
}

pub(super) async fn parse_jsonl_session(
    file_path: &Path,
    provider_name: &str,
) -> Result<ChatSession> {
    if is_subagent_path(file_path) {
        return Err(sidechain_identity_error(file_path));
    }
    let mut records = JsonlReader::open(file_path).await?;

    let mut events = Vec::new();
    let mut session_id = String::new();
    let mut project_path = PathBuf::new();
    let mut workspace_dir = PathBuf::new();

    while let Some(event) = records.next::<ClaudeEvent>().await? {
        if event.is_sidechain == Some(true) {
            return Err(sidechain_identity_error(file_path));
        }
        if session_id.is_empty() {
            if let Some(id) = event.session_id.as_ref().filter(|id| !id.is_empty()) {
                session_id = id.clone();
            }
        }
        if project_path.as_os_str().is_empty() {
            if let Some(cwd) = event.cwd.as_deref().filter(|cwd| !cwd.is_empty()) {
                project_path = PathBuf::from(cwd);
            }
        }
        if workspace_dir.as_os_str().is_empty() && event.event_type == "workspace-directories" {
            if let Some(dir) = event
                .directories
                .as_ref()
                .and_then(|dirs| dirs.first())
                .filter(|dir| !dir.is_empty())
            {
                workspace_dir = PathBuf::from(dir);
            }
        }
        events.push(event);
    }

    let active_events = select_active_branch(events);

    let mut messages = Vec::new();
    let mut usage_target_by_message_id: HashMap<String, usize> = HashMap::new();
    let mut runtime_model: Option<String> = None;

    for event in active_events {
        if event.event_type == "runtime-config" {
            if let Some(model) = event.model.as_deref().filter(|model| !model.is_empty()) {
                runtime_model = Some(model.to_string());
            }
            continue;
        }
        if matches!(event.event_type.as_str(), "user" | "assistant") {
            let parsed = parse_messages(event, runtime_model.as_deref())?;
            if parsed.messages.is_empty() {
                continue;
            }
            let first_index = messages.len();
            messages.extend(parsed.messages);

            if let Some(tokens) = parsed.tokens {
                if let Some(message_id) = parsed.message_id {
                    if let Some(&existing_index) = usage_target_by_message_id.get(&message_id) {
                        messages[existing_index].metadata.tokens = Some(tokens);
                    } else {
                        messages[first_index].metadata.tokens = Some(tokens);
                        usage_target_by_message_id.insert(message_id, first_index);
                    }
                } else {
                    messages[first_index].metadata.tokens = Some(tokens);
                }
            }
        }
    }

    if project_path.as_os_str().is_empty() {
        project_path = workspace_dir;
    }

    if session_id.is_empty() {
        session_id = file_path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or("unknown")
            .to_string();
    }

    let (started_at, updated_at) = message_time_range(&messages);
    Ok(ChatSession {
        session_id,
        provider: provider_name.to_string(),
        project_path,
        started_at,
        updated_at,
        messages,
    })
}

fn select_active_branch(events: Vec<ClaudeEvent>) -> Vec<ClaudeEvent> {
    let nodes: Vec<BranchNode<'_>> = events
        .iter()
        .map(|event| {
            let id = event.uuid.as_deref().filter(|u| !u.is_empty());
            let parent = event
                .parent_uuid
                .as_deref()
                .filter(|p| !p.is_empty())
                .or_else(|| {
                    event
                        .logical_parent_uuid
                        .as_deref()
                        .filter(|p| !p.is_empty())
                });
            let active_leaf = (event.event_type == "active-leaf")
                .then(|| event.leaf_uuid.as_deref().filter(|u| !u.is_empty()))
                .flatten();
            BranchNode {
                id,
                parent,
                active_leaf,
                is_leaf_candidate: matches!(event.event_type.as_str(), "user" | "assistant")
                    && id.is_some(),
                bridges_to_prev: event.event_type == "system"
                    && event.subtype.as_deref() == Some("compact_boundary"),
            }
        })
        .collect();

    let Some(mut active) = select_active_branch_indices(&nodes) else {
        return events;
    };

    // Parallel tool batches in Qoder/Claude JSONL chain `tool_use` events (`u1 -> u2 -> u3`)
    // while each `tool_result` sets `parentUuid` directly to its matching `tool_use`
    // (`r1 -> u1`, `r2 -> u2`, `r3 -> u3`) and the next turn continues from the last result.
    // Keep pure `tool_result` sibling leaves whose parent `tool_use` is on the active branch.
    let active_tool_uses_by_uuid: HashMap<&str, Vec<&str>> = active
        .iter()
        .filter_map(|&index| {
            let event = &events[index];
            let uuid = event.uuid.as_deref().filter(|u| !u.is_empty())?;
            let ids = tool_use_ids(event);
            (!ids.is_empty()).then_some((uuid, ids))
        })
        .collect();
    if !active_tool_uses_by_uuid.is_empty() {
        for (index, event) in events.iter().enumerate() {
            if active.contains(&index) {
                continue;
            }
            let Some(parent_uuid) = nodes[index].parent else {
                continue;
            };
            let Some(parent_tool_uses) = active_tool_uses_by_uuid.get(parent_uuid) else {
                continue;
            };
            if is_pure_tool_result_for(event, parent_tool_uses) {
                active.insert(index);
            }
        }
    }

    events
        .into_iter()
        .enumerate()
        .filter_map(|(index, event)| {
            let keep = event.uuid.as_deref().is_none_or(str::is_empty) || active.contains(&index);
            keep.then_some(event)
        })
        .collect()
}

fn tool_use_ids(event: &ClaudeEvent) -> Vec<&str> {
    if event.event_type != "assistant" {
        return Vec::new();
    }
    let Some(ClaudeContent::Array(items)) = event.message.as_ref().map(|m| &m.content) else {
        return Vec::new();
    };
    items
        .iter()
        .filter(|item| item.get("type").and_then(serde_json::Value::as_str) == Some("tool_use"))
        .filter_map(|item| item.get("id").and_then(serde_json::Value::as_str))
        .filter(|id| !id.is_empty())
        .collect()
}

fn is_pure_tool_result_for(event: &ClaudeEvent, parent_tool_uses: &[&str]) -> bool {
    if event.event_type != "user" {
        return false;
    }
    let Some(ClaudeContent::Array(items)) = event.message.as_ref().map(|m| &m.content) else {
        return false;
    };
    !items.is_empty()
        && items.iter().all(|item| {
            item.get("type").and_then(serde_json::Value::as_str) == Some("tool_result")
                && item
                    .get("tool_use_id")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|id| parent_tool_uses.contains(&id))
        })
}

#[async_trait]
impl Provider for ClaudeProvider {
    fn name(&self) -> &str {
        "claude"
    }

    async fn find_session(&self, project_path: &Path, session_id: &str) -> Result<Option<PathBuf>> {
        for directory in self.session_dirs(project_path).await? {
            let session_path = directory.join(format!("{session_id}.jsonl"));
            if session_path.is_file() && is_main_session(&session_path).await.unwrap_or(false) {
                return Ok(Some(session_path));
            }
        }
        Ok(None)
    }

    async fn get_all_sessions(&self, project_path: &Path) -> Result<Vec<PathBuf>> {
        let dirs = self.session_dirs(project_path).await?;
        main_session_files(&dirs).await
    }

    async fn get_all_local_sessions(&self) -> Result<Vec<PathBuf>> {
        let mut project_dirs = Vec::new();
        for root in self.data_dirs()? {
            project_dirs.extend(child_directories(&root).await?);
        }
        main_session_files(&project_dirs).await
    }

    async fn parse_session(&self, file_path: &Path) -> Result<ChatSession> {
        parse_jsonl_session(file_path, self.name()).await
    }

    async fn select_source_paths(&self, paths: Vec<PathBuf>) -> Result<Vec<PathBuf>> {
        select_main_source_paths(paths).await
    }

    fn has_history(&self) -> bool {
        self.data_dirs()
            .is_ok_and(|dirs| dirs.iter().any(|directory| directory.exists()))
    }
}

struct ParsedEventMessages {
    messages: Vec<ChatMessage>,
    message_id: Option<String>,
    tokens: Option<TokenUsage>,
}

fn parse_messages(event: ClaudeEvent, fallback_model: Option<&str>) -> Result<ParsedEventMessages> {
    let role = match event.event_type.as_str() {
        "user" => MessageRole::User,
        "assistant" => MessageRole::Assistant(AssistantOutput::Message),
        _ => {
            return Ok(ParsedEventMessages {
                messages: Vec::new(),
                message_id: None,
                tokens: None,
            })
        }
    };
    let Some(message) = event.message else {
        return Ok(ParsedEventMessages {
            messages: Vec::new(),
            message_id: None,
            tokens: None,
        });
    };
    let timestamp = parse_timestamp_value(event.timestamp.as_ref());
    let is_assistant = matches!(role, MessageRole::Assistant(_));
    let model = message.model.filter(|m| !m.is_empty()).or_else(|| {
        is_assistant
            .then(|| fallback_model.map(str::to_string))
            .flatten()
    });
    let message_id = message.id.filter(|id| !id.is_empty());
    let tokens = message.usage.as_ref().and_then(|usage| {
        TokenUsage::non_zero(
            u64::from(usage.input_tokens),
            u64::from(usage.output_tokens),
            u64::from(usage.cache_read_input_tokens.unwrap_or(0)),
        )
    });
    let exported = |item: &serde_json::Value| {
        matches!(
            item.get("type").and_then(serde_json::Value::as_str),
            Some("text" | "thinking")
        ) || is_tool_payload(item)
    };
    let items = join_consecutive_text(
        match message.content {
            ClaudeContent::Text(text) => vec![serde_json::json!({"type": "text", "text": text})],
            ClaudeContent::Array(items) => items,
        }
        .into_iter()
        .filter(exported)
        .collect(),
        &["text"],
    );
    let tool_calls = items
        .iter()
        .filter(|item| is_tool_payload(item))
        .filter_map(|item| {
            item.get("name")
                .or_else(|| item.get("tool"))
                .and_then(serde_json::Value::as_str)
        })
        .map(str::to_string)
        .collect::<Vec<_>>();
    let mut messages = Vec::new();
    let mut text_index = 0;

    for item in items {
        match item.get("type").and_then(serde_json::Value::as_str) {
            // `redacted_thinking` carries no readable text and stays absent.
            Some("thinking") => {
                let Some(thinking) = item.get("thinking").and_then(serde_json::Value::as_str)
                else {
                    continue;
                };
                let mut record = ChatMessage::reasoning(timestamp, thinking.to_string());
                if is_assistant {
                    record.metadata.model = model.clone();
                }
                messages.push(record);
            }
            Some("text") => {
                let Some(text) = item.get("text").and_then(serde_json::Value::as_str) else {
                    continue;
                };
                messages.push(ChatMessage {
                    timestamp,
                    role,
                    content: text.to_string(),
                    metadata: MessageMetadata {
                        model: model.clone(),
                        tool_calls: if text_index == 0 {
                            tool_calls.clone()
                        } else {
                            Vec::new()
                        },
                        ..Default::default()
                    },
                });
                text_index += 1;
            }
            _ if is_tool_payload(&item) => {
                // Anthropic Messages API `tool_result` blocks omit `is_error` on success
                // and set `is_error: true` only on error.
                let is_anthropic_tool_result =
                    item.get("type").and_then(serde_json::Value::as_str) == Some("tool_result");
                let mut tool = ChatMessage::tool(timestamp, item);
                if is_anthropic_tool_result {
                    if let Some(meta) = tool.metadata.tool.as_mut() {
                        if meta.is_error.is_none() && meta.status.is_none() {
                            meta.is_error = Some(false);
                        }
                    }
                }
                if is_assistant {
                    tool.metadata.model = model.clone();
                }
                messages.push(tool);
            }
            _ => {}
        }
    }

    Ok(ParsedEventMessages {
        messages,
        message_id,
        tokens,
    })
}

pub(super) struct JsonlSessionProbe {
    pub is_main: bool,
    pub session_id: Option<String>,
    pub cwd: Option<PathBuf>,
    pub workspace_dir: Option<PathBuf>,
}

pub(super) async fn probe_jsonl_session(path: &Path) -> Result<JsonlSessionProbe> {
    let mut is_sidechain: Option<bool> = None;
    let mut session_id: Option<String> = None;
    let mut cwd: Option<PathBuf> = None;
    let mut workspace_dir: Option<PathBuf> = None;

    probe_jsonl(path, 50, |line| {
        if let Ok(event) = serde_json::from_str::<ClaudeEvent>(line) {
            if is_sidechain.is_none() {
                if let Some(sidechain) = event.is_sidechain {
                    is_sidechain = Some(sidechain);
                    if sidechain {
                        return ControlFlow::Break(());
                    }
                }
            }
            if session_id.is_none() {
                session_id = event.session_id.filter(|id| !id.is_empty());
            }
            if cwd.is_none() {
                cwd = event.cwd.filter(|dir| !dir.is_empty()).map(PathBuf::from);
            }
            if workspace_dir.is_none() && event.event_type == "workspace-directories" {
                workspace_dir = event
                    .directories
                    .and_then(|mut dirs| dirs.drain(..).next())
                    .filter(|dir| !dir.is_empty())
                    .map(PathBuf::from);
            }
            if is_sidechain.is_some() && session_id.is_some() && cwd.is_some() {
                return ControlFlow::Break(());
            }
        }
        ControlFlow::Continue(())
    })
    .await?;

    Ok(JsonlSessionProbe {
        is_main: !is_sidechain.unwrap_or(false),
        session_id,
        cwd,
        workspace_dir,
    })
}

pub(super) async fn is_main_session(path: &Path) -> Result<bool> {
    Ok(probe_jsonl_session(path).await?.is_main)
}

#[derive(Debug, Deserialize)]
struct ClaudeEvent {
    #[serde(rename = "type")]
    event_type: String,
    subtype: Option<String>,
    uuid: Option<String>,
    #[serde(rename = "leafUuid")]
    leaf_uuid: Option<String>,
    #[serde(rename = "parentUuid")]
    parent_uuid: Option<String>,
    #[serde(rename = "logicalParentUuid")]
    logical_parent_uuid: Option<String>,

    #[serde(rename = "sessionId")]
    session_id: Option<String>,

    cwd: Option<String>,
    directories: Option<Vec<String>>,
    model: Option<String>,
    timestamp: Option<serde_json::Value>,

    #[serde(rename = "isSidechain")]
    is_sidechain: Option<bool>,

    message: Option<ClaudeMessage>,
}

#[derive(Debug, Deserialize)]
struct ClaudeMessage {
    id: Option<String>,
    content: ClaudeContent,
    model: Option<String>,
    usage: Option<ClaudeUsage>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum ClaudeContent {
    Text(String),
    Array(Vec<serde_json::Value>),
}

#[derive(Debug, Deserialize)]
struct ClaudeUsage {
    #[serde(default)]
    input_tokens: u32,
    #[serde(default)]
    output_tokens: u32,
    cache_read_input_tokens: Option<u32>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn create_user_event(content: &str) -> ClaudeEvent {
        ClaudeEvent {
            event_type: "user".to_string(),
            subtype: None,
            uuid: None,
            leaf_uuid: None,
            parent_uuid: None,
            logical_parent_uuid: None,
            session_id: Some("test-session".to_string()),
            cwd: None,
            directories: None,
            model: None,
            timestamp: None,
            is_sidechain: None,
            message: Some(ClaudeMessage {
                id: None,
                content: ClaudeContent::Text(content.to_string()),
                model: None,
                usage: None,
            }),
        }
    }

    #[test]
    fn preserves_user_text_without_rewriting_provider_markup() {
        let content = "<ide_opened_file>some/path/file.txt</ide_opened_file>";
        let event = create_user_event(content);
        let result = parse_messages(event, None).unwrap().messages;
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].content, content);
    }

    #[test]
    fn records_thinking_blocks_in_order_and_skips_redacted_thinking() {
        let event = ClaudeEvent {
            event_type: "assistant".to_string(),
            subtype: None,
            uuid: None,
            leaf_uuid: None,
            parent_uuid: None,
            logical_parent_uuid: None,
            session_id: Some("test-session".to_string()),
            cwd: None,
            directories: None,
            model: None,
            timestamp: Some(serde_json::json!("2026-07-22T00:00:00Z")),
            is_sidechain: None,
            message: Some(ClaudeMessage {
                id: Some("msg_1".to_string()),
                content: ClaudeContent::Array(vec![
                    serde_json::json!({"type": "text", "text": "Let me think"}),
                    serde_json::json!({"type": "thinking", "thinking": "Weighing two designs"}),
                    serde_json::json!({"type": "redacted_thinking", "data": "opaque"}),
                    serde_json::json!({"type": "text", "text": "Here is the plan"}),
                ]),
                model: Some("claude-sonnet".to_string()),
                usage: None,
            }),
        };

        let messages = parse_messages(event, None).unwrap().messages;

        assert_eq!(
            messages
                .iter()
                .map(|message| (message.role, message.content.as_str()))
                .collect::<Vec<_>>(),
            vec![
                (
                    MessageRole::Assistant(AssistantOutput::Message),
                    "Let me think"
                ),
                (
                    MessageRole::Assistant(AssistantOutput::Reasoning),
                    "Weighing two designs"
                ),
                (
                    MessageRole::Assistant(AssistantOutput::Message),
                    "Here is the plan"
                ),
            ]
        );
        assert_eq!(messages[1].metadata.model.as_deref(), Some("claude-sonnet"));
    }

    #[test]
    fn parses_tool_use_and_result_as_tool_messages() {
        let event = ClaudeEvent {
            event_type: "assistant".to_string(),
            subtype: None,
            uuid: None,
            leaf_uuid: None,
            parent_uuid: None,
            logical_parent_uuid: None,
            session_id: Some("test-session".to_string()),
            cwd: None,
            directories: None,
            model: None,
            timestamp: Some(serde_json::json!("2026-07-22T00:00:00Z")),
            is_sidechain: None,
            message: Some(ClaudeMessage {
                id: None,
                content: ClaudeContent::Array(vec![
                    serde_json::json!({"type": "text", "text": "Checking the file"}),
                    serde_json::json!({"type": "tool_use", "id": "tool-1", "name": "Read", "input": {"file_path": "src/main.rs"}}),
                    serde_json::json!({"type": "tool_result", "tool_use_id": "tool-1", "content": "file contents"}),
                ]),
                model: Some("test-model".to_string()),
                usage: None,
            }),
        };

        let messages = parse_messages(event, None).unwrap().messages;

        assert_eq!(messages.len(), 3);
        assert_eq!(
            messages[0].role,
            MessageRole::Assistant(AssistantOutput::Message)
        );
        assert_eq!(
            messages[1].role,
            MessageRole::Assistant(AssistantOutput::Tool)
        );
        assert_eq!(messages[1].metadata.tool_call_id.as_deref(), Some("tool-1"));
        assert_eq!(messages[1].metadata.tool.as_ref().unwrap().is_error, None);
        assert!(messages[1].content.contains("src/main.rs"));
        assert_eq!(
            messages[2].role,
            MessageRole::Assistant(AssistantOutput::Tool)
        );
        assert_eq!(messages[2].metadata.tool_call_id.as_deref(), Some("tool-1"));
        assert_eq!(
            messages[2].metadata.tool.as_ref().unwrap().is_error,
            Some(false)
        );
        assert!(messages[2].content.contains("file contents"));
    }

    #[tokio::test]
    async fn anthropic_tool_result_omitted_is_error_defaults_to_false_while_preserving_explicit_and_unpaired(
    ) {
        let dir = tempfile::TempDir::new().unwrap();
        let file = dir.path().join("tool-errors.jsonl");
        let events = [
            serde_json::json!({
                "type": "user",
                "sessionId": "s-err",
                "message": {"role": "user", "content": "run checks"}
            }),
            serde_json::json!({
                "type": "assistant",
                "sessionId": "s-err",
                "message": {
                    "role": "assistant",
                    "model": "claude-sonnet",
                    "content": [
                        {"type": "tool_use", "id": "t-ok-omitted", "name": "Read", "input": {"path": "a.rs"}},
                        {"type": "tool_use", "id": "t-ok-explicit", "name": "Read", "input": {"path": "b.rs"}},
                        {"type": "tool_use", "id": "t-fail", "name": "Bash", "input": {"command": "false"}},
                        {"type": "tool_use", "id": "t-unpaired", "name": "Bash", "input": {"command": "sleep 99"}}
                    ]
                }
            }),
            serde_json::json!({
                "type": "user",
                "sessionId": "s-err",
                "message": {
                    "role": "user",
                    "content": [
                        {"type": "tool_result", "tool_use_id": "t-ok-omitted", "content": "fn a() {}"},
                        {"type": "tool_result", "tool_use_id": "t-ok-explicit", "content": "fn b() {}", "is_error": false},
                        {"type": "tool_result", "tool_use_id": "t-fail", "content": "Exit code 1", "is_error": true}
                    ]
                }
            }),
        ];
        fs::write(
            &file,
            events
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("\n"),
        )
        .await
        .unwrap();

        for provider in ["claude", "qoder", "qoderwork"] {
            let session = parse_jsonl_session(&file, provider).await.unwrap();
            let exported: serde_json::Value =
                serde_json::from_str(&crate::exporter::json::generate(&session, true).unwrap())
                    .unwrap();
            let parts = exported["turns"][1]["parts"].as_array().unwrap();
            assert_eq!(parts.len(), 4);

            assert_eq!(parts[0]["tool_call_id"], "t-ok-omitted");
            assert_eq!(parts[0]["result"], "fn a() {}");
            assert_eq!(parts[0]["is_error"], false);
            assert!(parts[0].get("status").is_none());

            assert_eq!(parts[1]["tool_call_id"], "t-ok-explicit");
            assert_eq!(parts[1]["result"], "fn b() {}");
            assert_eq!(parts[1]["is_error"], false);
            assert!(parts[1].get("status").is_none());

            assert_eq!(parts[2]["tool_call_id"], "t-fail");
            assert_eq!(parts[2]["result"], "Exit code 1");
            assert_eq!(parts[2]["is_error"], true);
            assert!(parts[2].get("status").is_none());

            // Unpaired tool_use has no tool_result and must stay is_error: null.
            assert_eq!(parts[3]["tool_call_id"], "t-unpaired");
            assert_eq!(parts[3]["result"], serde_json::Value::Null);
            assert_eq!(parts[3]["is_error"], serde_json::Value::Null);
            assert!(parts[3].get("status").is_none());
        }
    }

    #[tokio::test]
    async fn active_branch_retains_parallel_tool_result_siblings_while_pruning_abandoned_branches()
    {
        let dir = tempfile::TempDir::new().unwrap();
        let file = dir.path().join("parallel-tool-results.jsonl");
        let events = [
            serde_json::json!({
                "type": "user",
                "uuid": "u0",
                "parentUuid": null,
                "sessionId": "s-par",
                "message": {"role": "user", "content": "check files"}
            }),
            // Abandoned branch off u0 with its own tool_use + tool_result must stay pruned.
            serde_json::json!({
                "type": "assistant",
                "uuid": "dead-tu",
                "parentUuid": "u0",
                "sessionId": "s-par",
                "message": {"role": "assistant", "content": [{"type": "tool_use", "id": "fc_dead", "name": "Read", "input": {"path": "dead"}}]}
            }),
            serde_json::json!({
                "type": "user",
                "uuid": "dead-tr",
                "parentUuid": "dead-tu",
                "sessionId": "s-par",
                "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "fc_dead", "content": "dead output"}]}
            }),
            // Active parallel tool batch: tu1 -> tu2 -> tu3, with each tool_result pointing
            // directly to its own tool_use and the next turn continuing from tr3.
            serde_json::json!({
                "type": "assistant",
                "uuid": "tu1",
                "parentUuid": "u0",
                "sessionId": "s-par",
                "message": {"role": "assistant", "content": [{"type": "tool_use", "id": "fc_1", "name": "Bash", "input": {"cmd": "ok1"}}]}
            }),
            serde_json::json!({
                "type": "assistant",
                "uuid": "tu2",
                "parentUuid": "tu1",
                "sessionId": "s-par",
                "message": {"role": "assistant", "content": [{"type": "tool_use", "id": "fc_2", "name": "Bash", "input": {"cmd": "fail2"}}]}
            }),
            serde_json::json!({
                "type": "assistant",
                "uuid": "tu3",
                "parentUuid": "tu2",
                "sessionId": "s-par",
                "message": {"role": "assistant", "content": [{"type": "tool_use", "id": "fc_3", "name": "Read", "input": {"path": "ok3"}}]}
            }),
            serde_json::json!({
                "type": "user",
                "uuid": "tr1",
                "parentUuid": "tu1",
                "sessionId": "s-par",
                "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "fc_1", "content": "out1"}]}
            }),
            serde_json::json!({
                "type": "user",
                "uuid": "tr2",
                "parentUuid": "tu2",
                "sessionId": "s-par",
                "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "fc_2", "content": "Exit code 1", "is_error": true}]}
            }),
            serde_json::json!({
                "type": "user",
                "uuid": "tr3",
                "parentUuid": "tu3",
                "sessionId": "s-par",
                "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "fc_3", "content": "out3"}]}
            }),
            serde_json::json!({
                "type": "assistant",
                "uuid": "final",
                "parentUuid": "tr3",
                "sessionId": "s-par",
                "message": {"role": "assistant", "content": [{"type": "text", "text": "all done"}]}
            }),
            serde_json::json!({
                "type": "active-leaf",
                "leafUuid": "final",
                "sessionId": "s-par"
            }),
        ];
        fs::write(
            &file,
            events
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("\n"),
        )
        .await
        .unwrap();

        let session = parse_jsonl_session(&file, "qoder").await.unwrap();
        let exported: serde_json::Value =
            serde_json::from_str(&crate::exporter::json::generate(&session, true).unwrap())
                .unwrap();
        let parts = exported["turns"][1]["parts"].as_array().unwrap();
        assert_eq!(parts.len(), 4);

        assert_eq!(parts[0]["tool_call_id"], "fc_1");
        assert_eq!(parts[0]["result"], "out1");
        assert_eq!(parts[0]["is_error"], false);

        assert_eq!(parts[1]["tool_call_id"], "fc_2");
        assert_eq!(parts[1]["result"], "Exit code 1");
        assert_eq!(parts[1]["is_error"], true);

        assert_eq!(parts[2]["tool_call_id"], "fc_3");
        assert_eq!(parts[2]["result"], "out3");
        assert_eq!(parts[2]["is_error"], false);

        assert_eq!(parts[3]["kind"], "message");
        assert_eq!(parts[3]["content"], "all done");
    }

    #[tokio::test]
    async fn deduplicates_usage_by_message_id_and_preserves_tokens_on_thinking_and_tool_lines() {
        let dir = tempfile::TempDir::new().unwrap();
        let file = dir.path().join("split-blocks.jsonl");
        let events = [
            serde_json::json!({
                "type": "user",
                "sessionId": "s1",
                "message": {"content": "inspect"}
            }),
            // Block 1: thinking only (initial usage)
            serde_json::json!({
                "type": "assistant",
                "sessionId": "s1",
                "message": {
                    "id": "msg_abc",
                    "model": "claude-opus",
                    "usage": {"input_tokens": 100, "output_tokens": 5, "cache_read_input_tokens": 20},
                    "content": [{"type": "thinking", "thinking": "planning"}]
                }
            }),
            // Block 2: tool_use only (updated usage for same message.id)
            serde_json::json!({
                "type": "assistant",
                "sessionId": "s1",
                "message": {
                    "id": "msg_abc",
                    "model": "claude-opus",
                    "usage": {"input_tokens": 100, "output_tokens": 42, "cache_read_input_tokens": 20},
                    "content": [{"type": "tool_use", "id": "t1", "name": "Read", "input": {"path": "a"}}]
                }
            }),
        ];
        fs::write(
            &file,
            events
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("\n"),
        )
        .await
        .unwrap();

        let session = parse_jsonl_session(&file, "claude").await.unwrap();
        assert_eq!(session.messages.len(), 3);
        assert_eq!(
            session.messages[1].role,
            MessageRole::Assistant(AssistantOutput::Reasoning)
        );
        assert_eq!(
            session.messages[1].metadata.model.as_deref(),
            Some("claude-opus")
        );
        let tokens = session.messages[1].metadata.tokens.as_ref().unwrap();
        assert_eq!((tokens.input, tokens.output, tokens.cached), (100, 42, 20));
        // Second line sharing message.id must not duplicate tokens.
        assert!(session.messages[2].metadata.tokens.is_none());
        assert_eq!(
            session.messages[2].metadata.model.as_deref(),
            Some("claude-opus")
        );
    }

    #[tokio::test]
    async fn replays_parent_uuid_dag_across_compaction_and_drops_rewound_branch() {
        let dir = tempfile::TempDir::new().unwrap();
        let file = dir.path().join("rewound.jsonl");
        let events = [
            serde_json::json!({"type":"user","uuid":"u1","parentUuid":null,"sessionId":"s1","message":{"content":"first"}}),
            serde_json::json!({"type":"assistant","uuid":"a1","parentUuid":"u1","sessionId":"s1","message":{"content":"reply1"}}),
            serde_json::json!({"type":"system","subtype":"compact_boundary","uuid":"cb1","parentUuid":null,"logicalParentUuid":"a1","sessionId":"s1"}),
            // Abandoned branch after compaction
            serde_json::json!({"type":"user","uuid":"u2-dead","parentUuid":"cb1","sessionId":"s1","message":{"content":"wrong turn"}}),
            serde_json::json!({"type":"assistant","uuid":"a2-dead","parentUuid":"u2-dead","sessionId":"s1","message":{"content":"wrong reply"}}),
            // Active branch after /rewind to cb1
            serde_json::json!({"type":"user","uuid":"u2-live","parentUuid":"cb1","sessionId":"s1","message":{"content":"revised turn"}}),
            serde_json::json!({"type":"assistant","uuid":"a2-live","parentUuid":"u2-live","sessionId":"s1","message":{"content":"revised reply"}}),
        ];
        fs::write(
            &file,
            events
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("\n"),
        )
        .await
        .unwrap();

        let session = parse_jsonl_session(&file, "claude").await.unwrap();
        let texts: Vec<&str> = session
            .messages
            .iter()
            .map(|msg| msg.content.as_str())
            .collect();
        assert_eq!(
            texts,
            vec!["first", "reply1", "revised turn", "revised reply"]
        );
    }

    #[tokio::test]
    async fn uploaded_histories_use_first_native_identity_after_metadata() {
        let directory = tempfile::TempDir::new().unwrap();
        let file = directory.path().join("renamed-upload.jsonl");
        let events = [
            serde_json::json!({"type":"file-history-snapshot","snapshot":{}}),
            serde_json::json!({"type":"user","sessionId":"native-id","message":{"content":"request"}}),
            serde_json::json!({"type":"assistant","sessionId":"replayed-id","message":{"content":"answer"}}),
        ];
        fs::write(
            &file,
            events
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("\n"),
        )
        .await
        .unwrap();
        for provider in ["claude", "qoder", "qoderwork"] {
            let session = parse_jsonl_session(&file, provider).await.unwrap();
            assert_eq!(session.session_id, "native-id");
            assert_eq!(session.messages.len(), 2);
        }
        fs::write(
            &file,
            "{\"type\":\"user\",\"message\":{\"content\":\"request\"}}",
        )
        .await
        .unwrap();
        assert_eq!(
            parse_jsonl_session(&file, "claude")
                .await
                .unwrap()
                .session_id,
            "renamed-upload"
        );
    }

    #[tokio::test]
    async fn directory_imports_exclude_children_without_hiding_corrupt_main_sessions() {
        let directory = tempfile::TempDir::new().unwrap();
        let nested = directory.path().join("subagents/child.jsonl");
        fs::create_dir_all(nested.parent().unwrap()).await.unwrap();
        let main = directory.path().join("parent.jsonl");
        let child = directory.path().join("child.jsonl");
        let corrupt = directory.path().join("corrupt.jsonl");
        fs::write(&main, "{\"type\":\"user\",\"isSidechain\":false,\"sessionId\":\"parent\",\"message\":{\"content\":\"parent\"}}")
            .await.unwrap();
        fs::write(&child, "{\"type\":\"user\",\"isSidechain\":true,\"sessionId\":\"parent\",\"message\":{\"content\":\"child\"}}")
            .await.unwrap();
        fs::write(
            &nested,
            "{\"type\":\"user\",\"sessionId\":\"parent\",\"message\":{\"content\":\"child\"}}",
        )
        .await
        .unwrap();
        fs::write(&corrupt, "invalid json\n").await.unwrap();
        for provider in ["claude", "qoder", "qoderwork"] {
            let adapter = crate::providers::get_provider(provider).unwrap();
            let selected = adapter
                .select_source_paths(vec![
                    main.clone(),
                    child.clone(),
                    nested.clone(),
                    corrupt.clone(),
                ])
                .await
                .unwrap();
            assert_eq!(selected, vec![main.clone(), corrupt.clone()]);
            assert!(adapter.parse_session(&corrupt).await.is_err());
            assert!(adapter.parse_session(&child).await.is_err());
            assert!(adapter.parse_session(&nested).await.is_err());
        }
    }

    #[tokio::test]
    async fn discovers_all_local_main_sessions_across_projects_excluding_subagents() {
        let directory = tempfile::TempDir::new().unwrap();
        let project_a = directory.path().join("-workspace-a");
        let project_b = directory.path().join("-workspace-b");
        fs::create_dir_all(project_a.join("session-a/subagents"))
            .await
            .unwrap();
        fs::create_dir_all(&project_b).await.unwrap();

        let main_a = project_a.join("main-a.jsonl");
        let sidechain_a = project_a.join("sidechain-a.jsonl");
        let nested_subagent = project_a.join("session-a/subagents/agent.jsonl");
        let main_b = project_b.join("main-b.jsonl");
        let auxiliary = project_b.join("metadata.json");
        fs::write(&main_a, "{\"type\":\"user\",\"isSidechain\":false,\"sessionId\":\"a\",\"message\":{\"content\":\"a\"}}")
            .await
            .unwrap();
        fs::write(&sidechain_a, "{\"type\":\"user\",\"isSidechain\":true,\"sessionId\":\"a\",\"message\":{\"content\":\"side\"}}")
            .await
            .unwrap();
        fs::write(
            &nested_subagent,
            "{\"type\":\"user\",\"sessionId\":\"a\",\"message\":{\"content\":\"sub\"}}",
        )
        .await
        .unwrap();
        fs::write(
            &main_b,
            "{\"type\":\"user\",\"sessionId\":\"b\",\"message\":{\"content\":\"b\"}}",
        )
        .await
        .unwrap();
        fs::write(&auxiliary, "{}").await.unwrap();

        let provider = ClaudeProvider::with_data_dir(directory.path().to_path_buf());
        let sessions = provider.get_all_local_sessions().await.unwrap();
        assert_eq!(sessions.len(), 2);
        assert!(sessions.contains(&main_a));
        assert!(sessions.contains(&main_b));
        assert!(!sessions.contains(&sidechain_a));
        assert!(!sessions.contains(&nested_subagent));

        let missing = ClaudeProvider::with_data_dir(directory.path().join("missing"));
        assert!(missing.get_all_local_sessions().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn active_leaf_event_selects_explicit_branch_over_later_abandoned_records() {
        let directory = tempfile::TempDir::new().unwrap();
        let file = directory.path().join("qoder-branch.jsonl");
        let events = [
            serde_json::json!({
                "type": "user",
                "uuid": "u1",
                "parentUuid": null,
                "sessionId": "s1",
                "message": {"content": "start"}
            }),
            serde_json::json!({
                "type": "assistant",
                "uuid": "a1",
                "parentUuid": "u1",
                "sessionId": "s1",
                "message": {"content": "branch A"}
            }),
            serde_json::json!({
                "type": "assistant",
                "uuid": "a2",
                "parentUuid": "u1",
                "sessionId": "s1",
                "message": {"content": "abandoned branch B"}
            }),
            serde_json::json!({
                "type": "active-leaf",
                "leafUuid": "a1",
                "explicit": true,
                "sessionId": "s1"
            }),
        ];
        fs::write(
            &file,
            events
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("\n"),
        )
        .await
        .unwrap();

        let session = parse_jsonl_session(&file, "qoder").await.unwrap();
        let contents: Vec<&str> = session
            .messages
            .iter()
            .map(|m| m.content.as_str())
            .collect();
        assert_eq!(contents, vec!["start", "branch A"]);
    }

    #[tokio::test]
    async fn linear_log_with_mid_file_gap_or_new_root_is_not_pruned() {
        let directory = tempfile::TempDir::new().unwrap();
        let file = directory.path().join("linear-gap.jsonl");
        let events = [
            serde_json::json!({
                "type": "user",
                "uuid": "u1",
                "parentUuid": null,
                "sessionId": "s1",
                "message": {"content": "turn 1"}
            }),
            serde_json::json!({
                "type": "assistant",
                "uuid": "a1",
                "parentUuid": "u1",
                "sessionId": "s1",
                "message": {"content": "reply 1"}
            }),
            // Simulated dropped/corrupt u2 leaves a2 pointing to a missing parent.
            serde_json::json!({
                "type": "assistant",
                "uuid": "a2",
                "parentUuid": "missing-u2",
                "sessionId": "s1",
                "message": {"content": "reply 2"}
            }),
            // Non-compact_boundary new root later in a linear log.
            serde_json::json!({
                "type": "user",
                "uuid": "u3",
                "parentUuid": null,
                "sessionId": "s1",
                "message": {"content": "turn 3"}
            }),
            serde_json::json!({
                "type": "assistant",
                "uuid": "a3",
                "parentUuid": "u3",
                "sessionId": "s1",
                "message": {"content": "reply 3"}
            }),
        ];
        fs::write(
            &file,
            events
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("\n"),
        )
        .await
        .unwrap();

        let session = parse_jsonl_session(&file, "claude").await.unwrap();
        let contents: Vec<&str> = session
            .messages
            .iter()
            .map(|m| m.content.as_str())
            .collect();
        assert_eq!(
            contents,
            vec!["turn 1", "reply 1", "reply 2", "turn 3", "reply 3"]
        );
    }

    #[tokio::test]
    async fn file_order_leaf_follows_messages_appended_after_active_leaf_and_ignores_tail_orphan() {
        let directory = tempfile::TempDir::new().unwrap();
        let file = directory.path().join("active-leaf-file-order.jsonl");
        let events = [
            serde_json::json!({
                "type": "user",
                "uuid": "u1",
                "parentUuid": null,
                "sessionId": "s1",
                "message": {"content": "start"}
            }),
            serde_json::json!({
                "type": "assistant",
                "uuid": "a1",
                "parentUuid": "u1",
                "sessionId": "s1",
                "message": {"content": "branch A"}
            }),
            serde_json::json!({
                "type": "assistant",
                "uuid": "a2",
                "parentUuid": "u1",
                "sessionId": "s1",
                "message": {"content": "abandoned branch B"}
            }),
            serde_json::json!({
                "type": "active-leaf",
                "leafUuid": "a1",
                "sessionId": "s1"
            }),
            // Newer connected turns appended on branch A after active-leaf.
            serde_json::json!({
                "type": "user",
                "uuid": "u2",
                "parentUuid": "a1",
                "sessionId": "s1",
                "message": {"content": "follow-up on A"}
            }),
            serde_json::json!({
                "type": "assistant",
                "uuid": "a3",
                "parentUuid": "u2",
                "sessionId": "s1",
                "message": {"content": "reply on A"}
            }),
            // Isolated trailing record without a valid parent in index must not hijack leaf.
            serde_json::json!({
                "type": "user",
                "uuid": "u-orphan",
                "parentUuid": "missing-parent",
                "sessionId": "s1",
                "message": {"content": "isolated tail"}
            }),
        ];
        fs::write(
            &file,
            events
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("\n"),
        )
        .await
        .unwrap();

        let session = parse_jsonl_session(&file, "qoder").await.unwrap();
        let contents: Vec<&str> = session
            .messages
            .iter()
            .map(|m| m.content.as_str())
            .collect();
        assert_eq!(
            contents,
            vec!["start", "branch A", "follow-up on A", "reply on A"]
        );
    }

    #[tokio::test]
    async fn forked_log_skips_isolated_tail_node_and_bridges_dangling_parent() {
        let directory = tempfile::TempDir::new().unwrap();

        // Case 1: trailing isolated node (null or unknown parent) cannot prune conversation to 1.
        let orphan_file = directory.path().join("fork-orphan.jsonl");
        let orphan_events = [
            serde_json::json!({
                "type": "user",
                "uuid": "u1",
                "parentUuid": null,
                "sessionId": "s1",
                "message": {"content": "start"}
            }),
            serde_json::json!({
                "type": "assistant",
                "uuid": "a1",
                "parentUuid": "u1",
                "sessionId": "s1",
                "message": {"content": "abandoned"}
            }),
            serde_json::json!({
                "type": "assistant",
                "uuid": "a2",
                "parentUuid": "u1",
                "sessionId": "s1",
                "message": {"content": "active"}
            }),
            serde_json::json!({
                "type": "user",
                "uuid": "u-orphan-null",
                "parentUuid": null,
                "sessionId": "s1",
                "message": {"content": "isolated root"}
            }),
            serde_json::json!({
                "type": "user",
                "uuid": "u-orphan-missing",
                "parentUuid": "nonexistent",
                "sessionId": "s1",
                "message": {"content": "isolated dangling"}
            }),
        ];
        fs::write(
            &orphan_file,
            orphan_events
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("\n"),
        )
        .await
        .unwrap();
        let orphan_session = parse_jsonl_session(&orphan_file, "claude").await.unwrap();
        let orphan_contents: Vec<&str> = orphan_session
            .messages
            .iter()
            .map(|m| m.content.as_str())
            .collect();
        assert_eq!(orphan_contents, vec!["start", "active"]);

        // Case 2: mid-branch dangling parent bridges via predecessor instead of dropping prefix.
        let gap_file = directory.path().join("fork-gap.jsonl");
        let gap_events = [
            serde_json::json!({
                "type": "user",
                "uuid": "u1",
                "parentUuid": null,
                "sessionId": "s2",
                "message": {"content": "start"}
            }),
            serde_json::json!({
                "type": "assistant",
                "uuid": "a1",
                "parentUuid": "u1",
                "sessionId": "s2",
                "message": {"content": "abandoned"}
            }),
            serde_json::json!({
                "type": "assistant",
                "uuid": "a2",
                "parentUuid": "u1",
                "sessionId": "s2",
                "message": {"content": "active 1"}
            }),
            serde_json::json!({
                "type": "assistant",
                "uuid": "a3",
                "parentUuid": "missing-u2",
                "sessionId": "s2",
                "message": {"content": "active 2 after gap"}
            }),
            serde_json::json!({
                "type": "user",
                "uuid": "u3",
                "parentUuid": "a3",
                "sessionId": "s2",
                "message": {"content": "follow-up"}
            }),
        ];
        fs::write(
            &gap_file,
            gap_events
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("\n"),
        )
        .await
        .unwrap();
        let gap_session = parse_jsonl_session(&gap_file, "claude").await.unwrap();
        let gap_contents: Vec<&str> = gap_session
            .messages
            .iter()
            .map(|m| m.content.as_str())
            .collect();
        assert_eq!(
            gap_contents,
            vec!["start", "active 1", "active 2 after gap", "follow-up"]
        );
    }

    #[tokio::test]
    async fn runtime_config_model_updates_in_file_order_without_backdating() {
        let directory = tempfile::TempDir::new().unwrap();
        let file = directory.path().join("model-switch.jsonl");
        let events = [
            serde_json::json!({"type": "runtime-config", "model": "model-a", "sessionId": "s1"}),
            serde_json::json!({"type": "assistant", "sessionId": "s1", "message": {"content": "first"}}),
            serde_json::json!({"type": "runtime-config", "model": "model-b", "sessionId": "s1"}),
            serde_json::json!({"type": "assistant", "sessionId": "s1", "message": {"content": "second"}}),
        ];
        fs::write(
            &file,
            events
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("\n"),
        )
        .await
        .unwrap();

        let session = parse_jsonl_session(&file, "qoder").await.unwrap();
        assert_eq!(
            session.messages[0].metadata.model.as_deref(),
            Some("model-a")
        );
        assert_eq!(
            session.messages[1].metadata.model.as_deref(),
            Some("model-b")
        );
    }
}
