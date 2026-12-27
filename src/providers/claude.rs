use super::jsonl::JsonlReader;
use crate::error::{Result, WaylogError};
use crate::providers::base::*;
use crate::utils::path;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::Deserialize;
use std::path::{Path, PathBuf};
use tokio::fs;
use tokio::io::{AsyncBufReadExt, BufReader};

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

    fn data_dir(&self) -> Result<PathBuf> {
        if let Some(data_dir) = &self.data_dir {
            return Ok(data_dir.clone());
        }
        path::get_ai_data_dir("claude").map(|path| path.join("projects"))
    }

    fn session_dir(&self, project_path: &Path) -> Result<PathBuf> {
        Ok(self
            .data_dir()?
            .join(path::encode_path_claude(project_path)))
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
                && is_main_session(&session_path).await.unwrap_or(false)
            {
                let modified = fs::metadata(&session_path).await?.modified()?;
                candidates.push((session_path, modified));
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

    let mut messages = Vec::new();
    let mut session_id = String::new();
    let mut project_path = PathBuf::new();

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
            if let Some(cwd) = &event.cwd {
                project_path = PathBuf::from(cwd);
            }
        }

        if matches!(event.event_type.as_str(), "user" | "assistant") {
            let parsed = parse_messages(event)?;
            messages.extend(parsed);
        }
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

#[async_trait]
impl Provider for ClaudeProvider {
    fn name(&self) -> &str {
        "claude"
    }

    async fn find_session(&self, project_path: &Path, session_id: &str) -> Result<Option<PathBuf>> {
        let session_path = self
            .session_dir(project_path)?
            .join(format!("{session_id}.jsonl"));
        Ok(session_path.exists().then_some(session_path))
    }

    async fn get_all_sessions(&self, project_path: &Path) -> Result<Vec<PathBuf>> {
        main_session_files(&[self.session_dir(project_path)?]).await
    }

    async fn get_all_local_sessions(&self) -> Result<Vec<PathBuf>> {
        let project_dirs = child_directories(&self.data_dir()?).await?;
        main_session_files(&project_dirs).await
    }

    async fn parse_session(&self, file_path: &Path) -> Result<ChatSession> {
        parse_jsonl_session(file_path, self.name()).await
    }

    async fn select_source_paths(&self, paths: Vec<PathBuf>) -> Result<Vec<PathBuf>> {
        select_main_source_paths(paths).await
    }

    fn has_history(&self) -> bool {
        self.data_dir().is_ok_and(|directory| directory.exists())
    }
}

fn parse_messages(event: ClaudeEvent) -> Result<Vec<ChatMessage>> {
    let role = match event.event_type.as_str() {
        "user" => MessageRole::User,
        "assistant" => MessageRole::Assistant(AssistantOutput::Message),
        _ => return Ok(Vec::new()),
    };
    let Some(message) = event.message else {
        return Ok(Vec::new());
    };
    let timestamp = parse_timestamp(event.timestamp.as_ref());
    let model = message.model;
    let tokens = message.usage.as_ref().map(|usage| TokenUsage {
        input: usage.input_tokens,
        output: usage.output_tokens,
        cached: usage.cache_read_input_tokens.unwrap_or(0),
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
                messages.push(ChatMessage::reasoning(timestamp, thinking.to_string()));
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
                        tokens: if text_index == 0 {
                            tokens.clone()
                        } else {
                            None
                        },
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
                messages.push(ChatMessage::tool(timestamp, item));
            }
            _ => {}
        }
    }

    Ok(messages)
}

async fn is_main_session(path: &Path) -> Result<bool> {
    let file = fs::File::open(path).await?;
    let reader = BufReader::new(file);
    let mut lines = reader.lines();

    let mut checked_lines = 0;
    while let Some(line) = lines.next_line().await? {
        if line.trim().is_empty() {
            continue;
        }

        if checked_lines >= 10 {
            break;
        }
        checked_lines += 1;

        if let Ok(event) = serde_json::from_str::<ClaudeEvent>(&line) {
            if let Some(is_sidechain) = event.is_sidechain {
                return Ok(!is_sidechain);
            }
        }
    }

    Ok(true)
}

fn parse_timestamp(value: Option<&serde_json::Value>) -> Option<DateTime<Utc>> {
    match value? {
        serde_json::Value::String(value) => DateTime::parse_from_rfc3339(value)
            .ok()
            .map(|timestamp| timestamp.with_timezone(&Utc)),
        serde_json::Value::Number(value) => DateTime::from_timestamp_millis(value.as_i64()?),
        _ => None,
    }
}

#[derive(Debug, Deserialize)]
struct ClaudeEvent {
    #[serde(rename = "type")]
    event_type: String,

    #[serde(rename = "sessionId")]
    session_id: Option<String>,

    cwd: Option<String>,
    timestamp: Option<serde_json::Value>,

    #[serde(rename = "isSidechain")]
    is_sidechain: Option<bool>,

    message: Option<ClaudeMessage>,
}

#[derive(Debug, Deserialize)]
struct ClaudeMessage {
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
    input_tokens: u32,
    output_tokens: u32,
    cache_read_input_tokens: Option<u32>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn create_user_event(content: &str) -> ClaudeEvent {
        ClaudeEvent {
            event_type: "user".to_string(),
            session_id: Some("test-session".to_string()),
            cwd: None,
            timestamp: None,
            is_sidechain: None,
            message: Some(ClaudeMessage {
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
        let result = parse_messages(event).unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].content, content);
    }

    #[test]
    fn records_thinking_blocks_in_order_and_skips_redacted_thinking() {
        let event = ClaudeEvent {
            event_type: "assistant".to_string(),
            session_id: Some("test-session".to_string()),
            cwd: None,
            timestamp: Some(serde_json::json!("2026-07-22T00:00:00Z")),
            is_sidechain: None,
            message: Some(ClaudeMessage {
                content: ClaudeContent::Array(vec![
                    serde_json::json!({"type": "text", "text": "Let me think"}),
                    serde_json::json!({"type": "thinking", "thinking": "Weighing two designs"}),
                    serde_json::json!({"type": "redacted_thinking", "data": "opaque"}),
                    serde_json::json!({"type": "text", "text": "Here is the plan"}),
                ]),
                model: None,
                usage: None,
            }),
        };

        let messages = parse_messages(event).unwrap();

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
    }

    #[test]
    fn parses_tool_use_and_result_as_tool_messages() {
        let event = ClaudeEvent {
            event_type: "assistant".to_string(),
            session_id: Some("test-session".to_string()),
            cwd: None,
            timestamp: Some(serde_json::json!("2026-07-22T00:00:00Z")),
            is_sidechain: None,
            message: Some(ClaudeMessage {
                content: ClaudeContent::Array(vec![
                    serde_json::json!({"type": "text", "text": "Checking the file"}),
                    serde_json::json!({"type": "tool_use", "id": "tool-1", "name": "Read", "input": {"file_path": "src/main.rs"}}),
                    serde_json::json!({"type": "tool_result", "tool_use_id": "tool-1", "content": "file contents"}),
                ]),
                model: Some("test-model".to_string()),
                usage: None,
            }),
        };

        let messages = parse_messages(event).unwrap();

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
        assert!(messages[1].content.contains("src/main.rs"));
        assert_eq!(
            messages[2].role,
            MessageRole::Assistant(AssistantOutput::Tool)
        );
        assert_eq!(messages[2].metadata.tool_call_id.as_deref(), Some("tool-1"));
        assert!(messages[2].content.contains("file contents"));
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
}
