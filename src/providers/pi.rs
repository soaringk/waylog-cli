use super::jsonl::{probe_jsonl, JsonlReader};
use crate::error::Result;
use crate::providers::base::*;
use crate::utils::path;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::Value;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use tokio::fs;

pub struct PiProvider {
    data_dir: Option<PathBuf>,
}

impl PiProvider {
    pub fn new() -> Self {
        Self { data_dir: None }
    }

    #[cfg(test)]
    fn with_data_dir(data_dir: PathBuf) -> Self {
        Self {
            data_dir: Some(data_dir),
        }
    }

    fn data_dir(&self) -> Result<PathBuf> {
        if let Some(data_dir) = &self.data_dir {
            return Ok(data_dir.clone());
        }
        Ok(path::home_dir()?.join(".pi").join("agent").join("sessions"))
    }

    async fn discover_sessions(&self, project_path: Option<&Path>) -> Result<Vec<PathBuf>> {
        let data_dir = self.data_dir()?;
        if !data_dir.is_dir() {
            return Ok(Vec::new());
        }

        let mut candidates = Vec::new();
        for entry in walkdir::WalkDir::new(&data_dir)
            .into_iter()
            .filter_map(|entry| entry.ok())
        {
            let file_path = entry.path();
            if !file_path.is_file()
                || file_path.extension().and_then(|ext| ext.to_str()) != Some("jsonl")
            {
                continue;
            }

            if let Some(target_project) = project_path {
                let header = match probe_session_header(file_path).await {
                    Ok(header) => header,
                    Err(error) => {
                        tracing::warn!(
                            path = %file_path.display(),
                            %error,
                            "Skipping unreadable Pi discovery candidate"
                        );
                        continue;
                    }
                };
                let Some(cwd) = header.cwd else {
                    continue;
                };
                if !path::paths_equivalent(&cwd, target_project).await {
                    continue;
                }
            }

            if let Ok(modified) = fs::metadata(file_path)
                .await
                .and_then(|metadata| metadata.modified())
            {
                candidates.push((file_path.to_path_buf(), modified));
            }
        }

        candidates.sort_by_key(|candidate| std::cmp::Reverse(candidate.1));
        Ok(candidates.into_iter().map(|(path, _)| path).collect())
    }
}

#[async_trait]
impl Provider for PiProvider {
    fn name(&self) -> &str {
        "pi"
    }

    async fn find_session(&self, project_path: &Path, session_id: &str) -> Result<Option<PathBuf>> {
        for session_path in self.get_all_sessions(project_path).await? {
            if let Ok(header) = probe_session_header(&session_path).await {
                if header.id.as_deref() == Some(session_id) {
                    return Ok(Some(session_path));
                }
                if header.id.is_none()
                    && session_path
                        .file_stem()
                        .and_then(|stem| stem.to_str())
                        .is_some_and(|stem| {
                            stem == session_id || stem.ends_with(&format!("_{session_id}"))
                        })
                {
                    return Ok(Some(session_path));
                }
            }
        }
        Ok(None)
    }

    async fn get_all_sessions(&self, project_path: &Path) -> Result<Vec<PathBuf>> {
        self.discover_sessions(Some(project_path)).await
    }

    async fn get_all_local_sessions(&self) -> Result<Vec<PathBuf>> {
        self.discover_sessions(None).await
    }

    async fn parse_session(&self, file_path: &Path) -> Result<ChatSession> {
        let mut records = JsonlReader::open(file_path).await?;

        let mut session_id = String::new();
        let mut project_path = PathBuf::new();
        let mut header_started_at: Option<DateTime<Utc>> = None;
        let mut identified = false;
        let mut entries = Vec::new();

        while let Some(event) = records.next::<PiEvent>().await? {
            if event.event_type == "session" {
                if !identified {
                    identified = true;
                    if let Some(id) = event.id.as_deref().filter(|id| !id.is_empty()) {
                        session_id = id.to_string();
                    }
                    if let Some(cwd) = event.cwd.as_deref().filter(|cwd| !cwd.is_empty()) {
                        project_path = PathBuf::from(cwd);
                    }
                    header_started_at = parse_timestamp_value(event.timestamp.as_ref());
                }
                continue;
            }
            entries.push(event);
        }

        let active_entries = select_active_branch(entries);
        let mut messages = Vec::new();
        let mut current_model: Option<String> = None;

        for event in active_entries {
            match event.event_type.as_str() {
                "model_change" => {
                    if let Some(model_id) = event.model_id.filter(|model| !model.is_empty()) {
                        current_model = Some(model_id);
                    }
                }
                "message" => {
                    let Some(message) = event.message else {
                        continue;
                    };
                    let timestamp = parse_timestamp_value(event.timestamp.as_ref())
                        .or_else(|| parse_timestamp_value(message.timestamp.as_ref()));
                    messages.extend(parse_pi_message(
                        message,
                        timestamp,
                        current_model.as_deref(),
                    ));
                }
                _ => {}
            }
        }

        if session_id.is_empty() {
            session_id = file_path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .unwrap_or("unknown")
                .to_string();
        }

        let (first, updated_at) = message_time_range(&messages);
        Ok(ChatSession {
            session_id,
            provider: self.name().to_string(),
            project_path,
            started_at: first.or(header_started_at),
            updated_at,
            messages,
        })
    }

    fn has_history(&self) -> bool {
        self.data_dir().is_ok_and(|dir| dir.is_dir())
    }
}

fn select_active_branch(entries: Vec<PiEvent>) -> Vec<PiEvent> {
    let nodes: Vec<BranchNode<'_>> = entries
        .iter()
        .map(|event| {
            let id = event.id.as_deref().filter(|id| !id.is_empty());
            let parent = event
                .parent_id
                .as_ref()
                .and_then(Option::as_deref)
                .filter(|id| !id.is_empty());
            BranchNode {
                id,
                parent,
                active_leaf: None,
                is_leaf_candidate: id.is_some() && event.parent_id.is_some(),
                bridges_to_prev: false,
            }
        })
        .collect();

    let Some(active) = select_active_branch_indices(&nodes) else {
        return entries;
    };

    entries
        .into_iter()
        .enumerate()
        .filter_map(|(index, event)| {
            let is_tree_node =
                event.id.as_deref().is_some_and(|id| !id.is_empty()) && event.parent_id.is_some();
            (active.contains(&index) || !is_tree_node).then_some(event)
        })
        .collect()
}

struct SessionHeaderProbe {
    id: Option<String>,
    cwd: Option<PathBuf>,
}

async fn probe_session_header(file_path: &Path) -> Result<SessionHeaderProbe> {
    let mut probe = SessionHeaderProbe {
        id: None,
        cwd: None,
    };
    probe_jsonl(file_path, 20, |line| {
        if let Ok(event) = serde_json::from_str::<PiEvent>(line) {
            if event.event_type == "session" {
                probe.id = event.id.filter(|id| !id.is_empty());
                probe.cwd = event.cwd.filter(|cwd| !cwd.is_empty()).map(PathBuf::from);
                return ControlFlow::Break(());
            }
        }
        ControlFlow::Continue(())
    })
    .await?;
    Ok(probe)
}

fn parse_pi_message(
    message: PiMessage,
    timestamp: Option<DateTime<Utc>>,
    fallback_model: Option<&str>,
) -> Vec<ChatMessage> {
    match message.role.as_deref() {
        Some("system") => parse_text_message(message.content, MessageRole::System, timestamp),
        Some("user") => parse_text_message(message.content, MessageRole::User, timestamp),
        Some("assistant") => parse_assistant_message(message, timestamp, fallback_model),
        Some("toolResult") => parse_tool_result_message(message, timestamp),
        _ => Vec::new(),
    }
}

fn parse_text_message(
    content: Option<Value>,
    role: MessageRole,
    timestamp: Option<DateTime<Utc>>,
) -> Vec<ChatMessage> {
    let items = content_blocks(content)
        .into_iter()
        .filter(|item| item.get("type").and_then(Value::as_str) == Some("text"))
        .collect();

    join_consecutive_text(items, &["text"])
        .into_iter()
        .filter_map(|item| {
            item.get("text")
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())
                .map(|text| ChatMessage {
                    timestamp,
                    role,
                    content: text.to_string(),
                    metadata: MessageMetadata::default(),
                })
        })
        .collect()
}

fn parse_assistant_message(
    message: PiMessage,
    timestamp: Option<DateTime<Utc>>,
    fallback_model: Option<&str>,
) -> Vec<ChatMessage> {
    let model = message
        .model
        .filter(|model| !model.is_empty())
        .or_else(|| fallback_model.map(str::to_string));
    let mut tokens = message.usage.and_then(|usage| {
        TokenUsage::non_zero(
            u64::from(usage.input.unwrap_or(0)),
            u64::from(usage.output.unwrap_or(0)),
            u64::from(usage.cache_read.unwrap_or(0)),
        )
    });

    let exported: Vec<Value> = content_blocks(message.content)
        .into_iter()
        .filter(|item| {
            matches!(
                item.get("type").and_then(Value::as_str),
                Some("text" | "thinking" | "toolCall")
            ) || is_tool_payload(item)
        })
        .collect();
    let items = join_consecutive_text(exported, &["text"]);

    let tool_calls: Vec<String> = items
        .iter()
        .filter(|item| {
            item.get("type").and_then(Value::as_str) == Some("toolCall") || is_tool_payload(item)
        })
        .filter_map(|item| {
            item.get("name")
                .or_else(|| item.get("tool"))
                .and_then(Value::as_str)
                .filter(|name| !name.is_empty())
                .map(str::to_string)
        })
        .collect();

    let mut messages = Vec::new();
    let mut text_index = 0;

    for item in items {
        match item.get("type").and_then(Value::as_str) {
            Some("thinking") => {
                let Some(thinking) = item
                    .get("thinking")
                    .and_then(Value::as_str)
                    .filter(|text| !text.is_empty())
                else {
                    continue;
                };
                let mut record = ChatMessage::reasoning(timestamp, thinking.to_string());
                record.metadata.model = model.clone();
                record.metadata.tokens = tokens.take();
                messages.push(record);
            }
            Some("text") => {
                let Some(text) = item
                    .get("text")
                    .and_then(Value::as_str)
                    .filter(|text| !text.is_empty())
                else {
                    continue;
                };
                messages.push(ChatMessage {
                    timestamp,
                    role: MessageRole::Assistant(AssistantOutput::Message),
                    content: text.to_string(),
                    metadata: MessageMetadata {
                        model: model.clone(),
                        tokens: tokens.take(),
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
            Some("toolCall") => {
                let mut record = ChatMessage::tool(timestamp, item);
                record.metadata.model = model.clone();
                record.metadata.tokens = tokens.take();
                messages.push(record);
            }
            _ if is_tool_payload(&item) => {
                let mut record = ChatMessage::tool(timestamp, item);
                record.metadata.model = model.clone();
                record.metadata.tokens = tokens.take();
                messages.push(record);
            }
            _ => {}
        }
    }

    messages
}

fn parse_tool_result_message(
    message: PiMessage,
    timestamp: Option<DateTime<Utc>>,
) -> Vec<ChatMessage> {
    let mut payload = serde_json::Map::new();
    payload.insert("type".to_string(), Value::String("tool_result".to_string()));
    if let Some(call_id) = message.tool_call_id.filter(|id| !id.is_empty()) {
        payload.insert("toolCallId".to_string(), Value::String(call_id));
    }
    if let Some(content) = message
        .content
        .as_ref()
        .and_then(normalize_tool_result_value)
    {
        payload.insert("content".to_string(), content);
    }
    if let Some(is_error) = message.is_error {
        payload.insert("isError".to_string(), Value::Bool(is_error));
    }

    let mut record = ChatMessage::tool(timestamp, Value::Object(payload));
    if let (Some(tool_name), Some(meta)) = (
        message.tool_name.filter(|name| !name.is_empty()),
        record.metadata.tool.as_mut(),
    ) {
        meta.tool_name = Some(tool_name);
    }
    vec![record]
}

fn content_blocks(content: Option<Value>) -> Vec<Value> {
    match content {
        Some(Value::String(text)) => vec![serde_json::json!({"type": "text", "text": text})],
        Some(Value::Array(items)) => items,
        _ => Vec::new(),
    }
}

fn deserialize_optional_nullable<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<Option<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Some(Option::<String>::deserialize(deserializer)?))
}

#[derive(Debug, Deserialize)]
struct PiEvent {
    #[serde(rename = "type")]
    event_type: String,
    id: Option<String>,
    #[serde(
        rename = "parentId",
        default,
        deserialize_with = "deserialize_optional_nullable"
    )]
    parent_id: Option<Option<String>>,
    timestamp: Option<Value>,
    cwd: Option<String>,
    #[serde(rename = "modelId")]
    model_id: Option<String>,
    message: Option<PiMessage>,
}

#[derive(Debug, Deserialize)]
struct PiMessage {
    role: Option<String>,
    content: Option<Value>,
    model: Option<String>,
    usage: Option<PiUsage>,
    timestamp: Option<Value>,
    #[serde(rename = "toolCallId")]
    tool_call_id: Option<String>,
    #[serde(rename = "toolName")]
    tool_name: Option<String>,
    #[serde(rename = "isError")]
    is_error: Option<bool>,
}

#[derive(Debug, Deserialize)]
struct PiUsage {
    input: Option<u32>,
    output: Option<u32>,
    #[serde(rename = "cacheRead")]
    cache_read: Option<u32>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tempfile::TempDir;

    fn write_pi_session(path: &Path, session_id: &str, cwd: &Path, extra_lines: &[Value]) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut lines = vec![
            json!({
                "type": "session",
                "version": 3,
                "id": session_id,
                "timestamp": "2026-12-14T12:50:35.513Z",
                "cwd": cwd.to_string_lossy()
            }),
            json!({
                "type": "model_change",
                "id": "mc-1",
                "parentId": null,
                "timestamp": "2026-12-14T12:50:35.520Z",
                "provider": "idealab",
                "modelId": "deepseek-v4"
            }),
            json!({
                "type": "thinking_level_change",
                "id": "tl-1",
                "parentId": "mc-1",
                "timestamp": "2026-12-14T12:50:35.521Z",
                "thinkingLevel": "max"
            }),
        ];
        lines.extend(extra_lines.iter().cloned());
        std::fs::write(
            path,
            lines
                .iter()
                .map(Value::to_string)
                .collect::<Vec<_>>()
                .join("\n"),
        )
        .unwrap();
    }

    #[tokio::test]
    async fn parses_pi_session_with_thinking_tool_calls_results_and_errors() {
        let dir = TempDir::new().unwrap();
        let cwd = PathBuf::from("/Users/alice/.raft/agents/b5e55dce-2441-4abe-8e64-93afbe86ac12");
        let file = dir.path().join(
            "--Users-alice-.raft-agents-b5e55dce-2441-4abe-8e64-93afbe86ac12--/2026-12-14T12-50-35-513Z_01a2749a.jsonl",
        );

        write_pi_session(
            &file,
            "01a2749a-db78-7138-9b5b-d72ecc4fb8b2",
            &cwd,
            &[
                json!({
                    "type": "message",
                    "id": "sys-empty",
                    "timestamp": "2026-12-14T12:50:35.530Z",
                    "message": {"role": "system", "content": "", "sections": {"preamble": "ignored"}}
                }),
                json!({
                    "type": "message",
                    "id": "sys-real",
                    "timestamp": "2026-12-14T12:50:35.535Z",
                    "message": {"role": "system", "content": "Custom system note"}
                }),
                json!({
                    "type": "message",
                    "id": "u-1",
                    "timestamp": "2026-12-14T12:50:35.540Z",
                    "message": {
                        "role": "user",
                        "content": [{"type": "text", "text": "Inspect the repo  "}],
                        "timestamp": 1797252635540_i64
                    }
                }),
                json!({
                    "type": "message",
                    "id": "a-1",
                    "timestamp": "2026-12-14T12:50:36.000Z",
                    "message": {
                        "role": "assistant",
                        "provider": "idealab",
                        "model": "bailian/deepseek-v4.1-flash-1017",
                        "usage": {"input": 100, "output": 25, "cacheRead": 10},
                        "content": [
                            {"type": "thinking", "thinking": "Checking files first"},
                            {"type": "toolCall", "id": "toolu_1", "name": "bash", "arguments": {"command": "ls -la"}},
                            {"type": "toolCall", "id": "toolu_2", "name": "read", "arguments": {"path": "missing.txt"}}
                        ]
                    }
                }),
                json!({
                    "type": "message",
                    "id": "tr-1",
                    "timestamp": "2026-12-14T12:50:37.000Z",
                    "message": {
                        "role": "toolResult",
                        "toolCallId": "toolu_1",
                        "toolName": "bash",
                        "content": [{"type": "text", "text": "README.md\nCargo.toml"}],
                        "isError": false,
                        "durationMs": 42,
                        "timestamp": 1797252637000_i64
                    }
                }),
                json!({
                    "type": "message",
                    "id": "tr-2",
                    "timestamp": "2026-12-14T12:50:37.500Z",
                    "message": {
                        "role": "toolResult",
                        "toolCallId": "toolu_2",
                        "toolName": "read",
                        "content": [{"type": "text", "text": "File not found"}],
                        "isError": true,
                        "durationMs": 5,
                        "timestamp": 1797252637500_i64
                    }
                }),
                json!({
                    "type": "message",
                    "id": "a-2",
                    "timestamp": "2026-12-14T12:50:38.000Z",
                    "message": {
                        "role": "assistant",
                        "model": "bailian/deepseek-v4.1-flash-1017",
                        "content": [{"type": "text", "text": "Done checking."}]
                    }
                }),
            ],
        );

        let provider = PiProvider::with_data_dir(dir.path().to_path_buf());
        let session = provider.parse_session(&file).await.unwrap();

        assert_eq!(session.provider, "pi");
        assert_eq!(session.session_id, "01a2749a-db78-7138-9b5b-d72ecc4fb8b2");
        assert_eq!(session.project_path, cwd);
        assert_eq!(session.messages.len(), 8);
        assert_eq!(session.messages[0].role, MessageRole::System);
        assert_eq!(session.messages[0].content, "Custom system note");
        assert_eq!(session.messages[1].role, MessageRole::User);
        assert_eq!(session.messages[1].content, "Inspect the repo  ");
        assert_eq!(
            session.messages[2].role,
            MessageRole::Assistant(AssistantOutput::Reasoning)
        );
        assert_eq!(session.messages[2].content, "Checking files first");
        let tokens = session.messages[2].metadata.tokens.as_ref().unwrap();
        assert_eq!((tokens.input, tokens.output, tokens.cached), (100, 25, 10));

        // Verify structured JSON export pairs parallel tool calls with their toolResult records.
        let exported: Value =
            serde_json::from_str(&crate::exporter::json::generate(&session, true).unwrap())
                .unwrap();
        assert_eq!(exported["provider"], "pi");
        assert_eq!(exported["project"], cwd.to_string_lossy().as_ref());
        let parts = exported["turns"][2]["parts"].as_array().unwrap();
        assert_eq!(parts.len(), 4); // reasoning, tool(bash), tool(read), message

        assert_eq!(parts[1]["kind"], "tool");
        assert_eq!(parts[1]["tool_name"], "bash");
        assert_eq!(parts[1]["arguments"], json!({"command": "ls -la"}));
        assert_eq!(parts[1]["result"], "README.md\nCargo.toml");
        assert_eq!(parts[1]["is_error"], false);
        assert_eq!(parts[1]["tool_call_id"], "toolu_1");
        assert_eq!(parts[1]["model"], "bailian/deepseek-v4.1-flash-1017");

        assert_eq!(parts[2]["kind"], "tool");
        assert_eq!(parts[2]["tool_name"], "read");
        assert_eq!(parts[2]["arguments"], json!({"path": "missing.txt"}));
        assert_eq!(parts[2]["result"], "File not found");
        assert_eq!(parts[2]["is_error"], true);
        assert_eq!(parts[2]["tool_call_id"], "toolu_2");
    }

    #[tokio::test]
    async fn replays_active_tree_branch_dropping_abandoned_branches_and_applying_model_change() {
        let dir = TempDir::new().unwrap();
        let cwd = PathBuf::from("/workspace/tree");
        let file = dir.path().join("tree.jsonl");

        write_pi_session(
            &file,
            "tree-session",
            &cwd,
            &[
                json!({
                    "type": "message",
                    "id": "u1",
                    "parentId": "tl-1",
                    "timestamp": "2026-12-14T12:51:00.000Z",
                    "message": {"role": "user", "content": [{"type": "text", "text": "initial prompt"}]}
                }),
                json!({
                    "type": "message",
                    "id": "a1",
                    "parentId": "u1",
                    "timestamp": "2026-12-14T12:51:05.000Z",
                    "message": {"role": "assistant", "content": [{"type": "text", "text": "initial answer"}]}
                }),
                // Abandoned branch off a1
                json!({
                    "type": "message",
                    "id": "u2-dead",
                    "parentId": "a1",
                    "timestamp": "2026-12-14T12:52:00.000Z",
                    "message": {"role": "user", "content": [{"type": "text", "text": "abandoned turn"}]}
                }),
                json!({
                    "type": "message",
                    "id": "a2-dead",
                    "parentId": "u2-dead",
                    "timestamp": "2026-12-14T12:52:05.000Z",
                    "message": {"role": "assistant", "content": [{"type": "text", "text": "abandoned reply"}]}
                }),
                // User switched back to a1 via /tree and changed model
                json!({
                    "type": "model_change",
                    "id": "mc-2",
                    "parentId": "a1",
                    "timestamp": "2026-12-14T12:53:00.000Z",
                    "modelId": "claude-sonnet"
                }),
                json!({
                    "type": "message",
                    "id": "u2-live",
                    "parentId": "mc-2",
                    "timestamp": "2026-12-14T12:53:01.000Z",
                    "message": {"role": "user", "content": [{"type": "text", "text": "chosen branch"}]}
                }),
                json!({
                    "type": "message",
                    "id": "a2-live",
                    "parentId": "u2-live",
                    "timestamp": "2026-12-14T12:53:02.000Z",
                    "message": {"role": "assistant", "content": [{"type": "text", "text": "chosen reply"}]}
                }),
            ],
        );

        let session = PiProvider::new().parse_session(&file).await.unwrap();
        let contents: Vec<&str> = session
            .messages
            .iter()
            .map(|msg| msg.content.as_str())
            .collect();
        assert_eq!(
            contents,
            vec![
                "initial prompt",
                "initial answer",
                "chosen branch",
                "chosen reply"
            ]
        );
        assert_eq!(
            session.messages[1].metadata.model.as_deref(),
            Some("deepseek-v4")
        );
        assert_eq!(
            session.messages[3].metadata.model.as_deref(),
            Some("claude-sonnet")
        );
    }

    #[tokio::test]
    async fn discovers_sessions_by_header_cwd_rather_than_encoded_dir_name() {
        let dir = TempDir::new().unwrap();
        let target_project = dir.path().join(".raft/agents/b5e55dce");
        let other_project = dir.path().join("other");
        std::fs::create_dir_all(&target_project).unwrap();
        std::fs::create_dir_all(&other_project).unwrap();

        let sessions_root = dir.path().join("sessions");
        // Intentionally put the file under an unrelated encoded directory name to prove
        // discovery relies on the session header's `cwd`.
        let match_file = sessions_root.join("--unrelated-name--/2026-12-14_match-id.jsonl");
        let other_file = sessions_root.join("--other--/2026-12-14_other-id.jsonl");
        write_pi_session(&match_file, "match-id", &target_project, &[]);
        write_pi_session(&other_file, "other-id", &other_project, &[]);

        let provider = PiProvider::with_data_dir(sessions_root);
        assert!(provider.has_history());
        assert_eq!(
            provider.get_all_sessions(&target_project).await.unwrap(),
            vec![match_file.clone()]
        );
        assert_eq!(
            provider
                .find_session(&target_project, "match-id")
                .await
                .unwrap(),
            Some(match_file.clone())
        );
        assert_eq!(
            provider
                .find_session(&target_project, "other-id")
                .await
                .unwrap(),
            None
        );

        let all = provider.get_all_local_sessions().await.unwrap();
        assert_eq!(all.len(), 2);
        assert!(all.contains(&match_file));
        assert!(all.contains(&other_file));
    }

    #[tokio::test]
    async fn linear_pi_log_with_gap_or_new_root_is_not_pruned() {
        let dir = TempDir::new().unwrap();
        let file = dir.path().join("linear-gap.jsonl");
        write_pi_session(
            &file,
            "pi-linear-gap",
            dir.path(),
            &[
                json!({
                    "type": "message",
                    "id": "u1",
                    "parentId": null,
                    "timestamp": "2026-12-14T12:50:00.000Z",
                    "message": {"role": "user", "content": [{"type": "text", "text": "turn 1"}]}
                }),
                json!({
                    "type": "message",
                    "id": "a1",
                    "parentId": "u1",
                    "timestamp": "2026-12-14T12:50:05.000Z",
                    "message": {"role": "assistant", "content": [{"type": "text", "text": "reply 1"}]}
                }),
                json!({
                    "type": "message",
                    "id": "a2",
                    "parentId": "missing-u2",
                    "timestamp": "2026-12-14T12:51:00.000Z",
                    "message": {"role": "assistant", "content": [{"type": "text", "text": "reply 2"}]}
                }),
                json!({
                    "type": "message",
                    "id": "u3",
                    "parentId": null,
                    "timestamp": "2026-12-14T12:52:00.000Z",
                    "message": {"role": "user", "content": [{"type": "text", "text": "turn 3"}]}
                }),
            ],
        );

        let session = PiProvider::new().parse_session(&file).await.unwrap();
        let contents: Vec<&str> = session
            .messages
            .iter()
            .map(|m| m.content.as_str())
            .collect();
        assert_eq!(contents, vec!["turn 1", "reply 1", "reply 2", "turn 3"]);
    }

    #[tokio::test]
    async fn forked_pi_log_skips_isolated_tail_and_bridges_dangling_parent() {
        let dir = TempDir::new().unwrap();

        // Case 1: trailing isolated entry cannot prune the active branch down to one message.
        let orphan_file = dir.path().join("fork-orphan.jsonl");
        write_pi_session(
            &orphan_file,
            "pi-fork-orphan",
            dir.path(),
            &[
                json!({
                    "type": "message",
                    "id": "u1",
                    "parentId": null,
                    "message": {"role": "user", "content": [{"type": "text", "text": "start"}]}
                }),
                json!({
                    "type": "message",
                    "id": "a1",
                    "parentId": "u1",
                    "message": {"role": "assistant", "content": [{"type": "text", "text": "abandoned"}]}
                }),
                json!({
                    "type": "message",
                    "id": "a2",
                    "parentId": "u1",
                    "message": {"role": "assistant", "content": [{"type": "text", "text": "active"}]}
                }),
                json!({
                    "type": "message",
                    "id": "orphan-null",
                    "parentId": null,
                    "message": {"role": "user", "content": [{"type": "text", "text": "isolated root"}]}
                }),
                json!({
                    "type": "message",
                    "id": "orphan-missing",
                    "parentId": "nonexistent",
                    "message": {"role": "user", "content": [{"type": "text", "text": "isolated dangling"}]}
                }),
            ],
        );
        let orphan_session = PiProvider::new().parse_session(&orphan_file).await.unwrap();
        let orphan_contents: Vec<&str> = orphan_session
            .messages
            .iter()
            .map(|m| m.content.as_str())
            .collect();
        assert_eq!(orphan_contents, vec!["start", "active"]);

        // Case 2: mid-branch dangling parentId bridges to predecessor rather than losing prefix.
        let gap_file = dir.path().join("fork-gap.jsonl");
        write_pi_session(
            &gap_file,
            "pi-fork-gap",
            dir.path(),
            &[
                json!({
                    "type": "message",
                    "id": "u1",
                    "parentId": null,
                    "message": {"role": "user", "content": [{"type": "text", "text": "start"}]}
                }),
                json!({
                    "type": "message",
                    "id": "a1",
                    "parentId": "u1",
                    "message": {"role": "assistant", "content": [{"type": "text", "text": "abandoned"}]}
                }),
                json!({
                    "type": "message",
                    "id": "a2",
                    "parentId": "u1",
                    "message": {"role": "assistant", "content": [{"type": "text", "text": "active 1"}]}
                }),
                json!({
                    "type": "message",
                    "id": "a3",
                    "parentId": "missing-u2",
                    "message": {"role": "assistant", "content": [{"type": "text", "text": "active 2"}]}
                }),
                json!({
                    "type": "message",
                    "id": "u3",
                    "parentId": "a3",
                    "message": {"role": "user", "content": [{"type": "text", "text": "follow-up"}]}
                }),
            ],
        );
        let gap_session = PiProvider::new().parse_session(&gap_file).await.unwrap();
        let gap_contents: Vec<&str> = gap_session
            .messages
            .iter()
            .map(|m| m.content.as_str())
            .collect();
        assert_eq!(
            gap_contents,
            vec!["start", "active 1", "active 2", "follow-up"]
        );
    }
}
