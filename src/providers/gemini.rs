use super::claude::child_directories;
use super::jsonl::{probe_jsonl, JsonlReader};
use crate::error::{Result, WaylogError};
use crate::providers::base::*;
use crate::utils::path;
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::Value;
use std::collections::HashSet;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use tokio::fs;

pub struct GeminiProvider {
    data_dir: Option<PathBuf>,
    include_subagents: bool,
}

impl GeminiProvider {
    pub fn new() -> Self {
        Self {
            data_dir: None,
            include_subagents: false,
        }
    }

    pub fn with_include_subagents(mut self, include_subagents: bool) -> Self {
        self.include_subagents = include_subagents;
        self
    }

    #[cfg(test)]
    fn with_data_dir(data_dir: PathBuf) -> Self {
        Self {
            data_dir: Some(data_dir),
            include_subagents: false,
        }
    }

    fn data_dir(&self) -> Result<PathBuf> {
        if let Some(data_dir) = &self.data_dir {
            return Ok(data_dir.clone());
        }
        path::get_ai_data_dir("gemini").map(|path| path.join("tmp"))
    }

    async fn session_dir(&self, project_path: &Path) -> Result<PathBuf> {
        let data_dir = self.data_dir()?;
        if data_dir.is_dir() {
            let mut entries = fs::read_dir(&data_dir).await?;
            while let Some(entry) = entries.next_entry().await? {
                let candidate = entry.path();
                let project_root = candidate.join(".project_root");
                if let Ok(value) = fs::read_to_string(project_root).await {
                    let recorded = value.trim();
                    if !recorded.is_empty()
                        && path::paths_equivalent(Path::new(recorded), project_path).await
                    {
                        return Ok(candidate.join("chats"));
                    }
                }
            }
        }

        Ok(data_dir
            .join(path::encode_path_gemini(project_path))
            .join("chats"))
    }
}

#[async_trait]
impl Provider for GeminiProvider {
    fn name(&self) -> &str {
        "gemini"
    }

    async fn get_all_sessions(&self, project_path: &Path) -> Result<Vec<PathBuf>> {
        let session_dir = self.session_dir(project_path).await?;
        self.sessions_in(&session_dir).await
    }

    async fn get_all_local_sessions(&self) -> Result<Vec<PathBuf>> {
        let chat_dirs = child_directories(&self.data_dir()?)
            .await?
            .into_iter()
            .map(|dir| dir.join("chats"))
            .collect::<Vec<_>>();
        self.sessions_in_dirs(&chat_dirs).await
    }

    async fn parse_session(&self, file_path: &Path) -> Result<ChatSession> {
        let data = self.load_session_data(file_path).await?;
        self.conversation(file_path, data)
    }

    async fn parse_sessions(
        &self,
        file_path: &Path,
        session_id: Option<&str>,
    ) -> Result<Vec<Result<ChatSession>>> {
        let data = self.load_session_data(file_path).await?;
        let is_subagent = data.kind.as_deref() == Some("subagent");
        let session = if self.include_subagents || !is_subagent {
            Some(self.conversation(file_path, data)?)
        } else {
            None
        };
        Ok(single_session_result(session, session_id))
    }

    async fn select_source_paths(&self, paths: Vec<PathBuf>) -> Result<Vec<PathBuf>> {
        let jsonl_set: HashSet<&Path> = paths
            .iter()
            .filter(|path| path.extension().and_then(|v| v.to_str()) == Some("jsonl"))
            .map(PathBuf::as_path)
            .collect();
        let mut selected = Vec::new();
        for candidate in &paths {
            let keep = match candidate.extension().and_then(|value| value.to_str()) {
                Some("jsonl") => true,
                Some("json") => {
                    let sibling = candidate.with_extension("jsonl");
                    !jsonl_set.contains(sibling.as_path()) && !sibling.is_file()
                }
                _ => false,
            };
            if !keep {
                continue;
            }
            if !self.include_subagents && self.is_subagent_recording(candidate).await {
                continue;
            }
            selected.push(candidate.clone());
        }
        Ok(selected)
    }

    fn has_history(&self) -> bool {
        // Gemini CLI might not be in PATH, check for data directory instead
        self.data_dir().map(|d| d.exists()).unwrap_or(false)
    }
}

impl GeminiProvider {
    async fn sessions_in(&self, session_dir: &Path) -> Result<Vec<PathBuf>> {
        self.sessions_in_dirs(&[session_dir.to_path_buf()]).await
    }

    async fn sessions_in_dirs(&self, session_dirs: &[PathBuf]) -> Result<Vec<PathBuf>> {
        let mut candidates = Vec::new();

        for session_dir in session_dirs {
            if !session_dir.is_dir() {
                continue;
            }

            let mut entries = fs::read_dir(session_dir).await?;
            while let Some(entry) = entries.next_entry().await? {
                let path = entry.path();
                if !path.is_file() {
                    continue;
                }
                match path.extension().and_then(|s| s.to_str()) {
                    Some("jsonl") => {}
                    Some("json") => {
                        if path.with_extension("jsonl").is_file() {
                            continue;
                        }
                    }
                    _ => continue,
                }
                if !self.include_subagents && self.is_subagent_recording(&path).await {
                    continue;
                }
                let modified = fs::metadata(&path).await?.modified()?;
                candidates.push((path, modified));
            }
        }

        // Sort by modification time, newest first
        candidates.sort_by_key(|candidate| std::cmp::Reverse(candidate.1));

        Ok(candidates.into_iter().map(|(p, _)| p).collect())
    }

    async fn load_session_data(&self, file_path: &Path) -> Result<GeminiSession> {
        if file_path.extension().and_then(|value| value.to_str()) == Some("jsonl") {
            return self.replay_jsonl(file_path).await;
        }
        let content = fs::read_to_string(file_path).await?;
        serde_json::from_str(&content).map_err(WaylogError::Json)
    }

    async fn is_subagent_recording(&self, path: &Path) -> bool {
        if path.extension().and_then(|value| value.to_str()) == Some("jsonl") {
            let mut is_subagent = false;
            let _ = probe_jsonl(path, 5, |line| {
                if let Ok(record) = serde_json::from_str::<Value>(line) {
                    if let Some(kind) = record
                        .get("kind")
                        .or_else(|| record.pointer("/$set/kind"))
                        .and_then(Value::as_str)
                    {
                        is_subagent = kind == "subagent";
                        return ControlFlow::Break(());
                    }
                }
                ControlFlow::Continue(())
            })
            .await;
            return is_subagent;
        }
        self.load_session_data(path)
            .await
            .ok()
            .and_then(|data| data.kind)
            .as_deref()
            == Some("subagent")
    }

    async fn replay_jsonl(&self, file_path: &Path) -> Result<GeminiSession> {
        let mut records = JsonlReader::open(file_path).await?;
        let mut metadata = serde_json::Map::new();
        let mut messages: Vec<Value> = Vec::new();
        while let Some(record) = records.next::<Value>().await? {
            if let Some(target) = record.get("$rewindTo").and_then(Value::as_str) {
                let index = messages
                    .iter()
                    .position(|message| message["id"] == target)
                    .unwrap_or(0);
                messages.truncate(index);
            } else if let Some(patch) = record.get("$patch") {
                apply_message_patch(&mut messages, patch);
            } else if record.get("id").and_then(Value::as_str).is_some()
                && record.get("type").is_some()
            {
                replace_message(&mut messages, record);
            } else if let Some(update) = record.get("$set").unwrap_or(&record).as_object() {
                if let Some(checkpoint) = update.get("messages").and_then(Value::as_array) {
                    if record.get("$set").is_some() {
                        messages.clear();
                    }
                    for message in checkpoint {
                        replace_message(&mut messages, message.clone());
                    }
                }
                metadata.extend(
                    update
                        .iter()
                        .map(|(key, value)| (key.clone(), value.clone())),
                );
            }
        }
        metadata.insert("messages".to_string(), Value::Array(messages));
        Ok(serde_json::from_value(Value::Object(metadata))?)
    }

    fn conversation(&self, file_path: &Path, data: GeminiSession) -> Result<ChatSession> {
        let mut messages = Vec::new();
        if self.include_subagents || data.kind.as_deref() != Some("subagent") {
            for value in data.messages {
                if matches!(
                    value.get("type").and_then(Value::as_str),
                    Some("user" | "gemini")
                ) {
                    messages.extend(self.parse_message(serde_json::from_value(value)?));
                }
            }
        }
        let project_path = file_path
            .parent()
            .and_then(Path::parent)
            .and_then(|directory| std::fs::read_to_string(directory.join(".project_root")).ok())
            .map(|value| PathBuf::from(value.trim()))
            .unwrap_or_default();
        let (first, last) = message_time_range(&messages);
        Ok(ChatSession {
            session_id: data.session_id,
            provider: self.name().to_string(),
            project_path,
            started_at: data.start_time.as_deref().and_then(parse_rfc3339).or(first),
            updated_at: data
                .last_updated
                .as_deref()
                .and_then(parse_rfc3339)
                .or(last),
            messages,
        })
    }

    fn parse_message(&self, msg: GeminiMessage) -> Vec<ChatMessage> {
        let role = if msg.message_type == "user" {
            MessageRole::User
        } else {
            MessageRole::Assistant(AssistantOutput::Message)
        };
        let timestamp = msg.timestamp.as_deref().and_then(parse_rfc3339);
        let display = msg
            .display_content
            .map(GeminiContent::into_text)
            .unwrap_or_default();
        let content = if display.trim().is_empty() {
            msg.content
                .map(GeminiContent::into_text)
                .unwrap_or_default()
        } else {
            display
        };
        let mut records = Vec::new();
        let thoughts = msg
            .thoughts
            .unwrap_or_default()
            .into_iter()
            .filter_map(|thought| {
                let subject = thought.subject.unwrap_or_default();
                let description = thought.description.unwrap_or_default();
                match (subject.trim().is_empty(), description.trim().is_empty()) {
                    (false, false) => Some(format!("{subject}: {description}")),
                    (false, true) => Some(subject),
                    (true, false) => Some(description),
                    (true, true) => None,
                }
            })
            .collect::<Vec<_>>();
        if !content.trim().is_empty() || !thoughts.is_empty() {
            records.push(ChatMessage {
                timestamp,
                role,
                content,
                metadata: MessageMetadata {
                    model: msg.model.clone(),
                    thoughts,
                    ..Default::default()
                },
            });
        }
        if matches!(role, MessageRole::Assistant(_)) {
            for mut call in msg.tool_calls.unwrap_or_default() {
                let id = call.get("id").and_then(Value::as_str).map(str::to_string);
                let status = call
                    .get("status")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let result = call
                    .as_object_mut()
                    .and_then(|object| object.remove("result"));
                let mut tool = ChatMessage::tool(
                    call.get("timestamp")
                        .and_then(Value::as_str)
                        .and_then(parse_rfc3339),
                    call,
                );
                tool.metadata.model = msg.model.clone();
                records.push(tool);
                if let Some(result) = result.filter(|result| !result.is_null()) {
                    let is_error = status.as_deref().and_then(status_is_error);
                    let mut payload = serde_json::json!({"type":"tool_result", "tool_use_id":id, "content":result});
                    if let Some(is_error) = is_error {
                        payload["is_error"] = Value::Bool(is_error);
                    }
                    let mut tool = ChatMessage::tool(None, payload);
                    if is_error.is_none() && status.as_deref().is_some_and(status_is_running) {
                        if let Some(meta) = tool.metadata.tool.as_mut() {
                            meta.status = Some("running");
                        }
                    }
                    tool.metadata.model = msg.model.clone();
                    records.push(tool);
                }
            }
        }
        if let Some(first) = records.first_mut() {
            first.metadata.tokens = msg.tokens.and_then(|tokens| {
                TokenUsage::non_zero(
                    u64::from(tokens.input.unwrap_or(0)),
                    u64::from(tokens.output.unwrap_or(0)),
                    u64::from(tokens.cached.unwrap_or(0)),
                )
            });
        }
        records
    }
}

fn replace_message(messages: &mut Vec<Value>, value: Value) {
    let Some(id) = value.get("id").and_then(Value::as_str) else {
        return;
    };
    if let Some(existing) = messages.iter_mut().find(|message| message["id"] == id) {
        *existing = value;
    } else {
        messages.push(value);
    }
}

fn patch_one(messages: &mut [Value], patch: &Value) {
    let Some(id) = patch.get("id").and_then(Value::as_str) else {
        return;
    };
    let Some(message) = messages.iter_mut().find(|message| message["id"] == id) else {
        return;
    };
    for field in [
        "content",
        "displayContent",
        "thoughts",
        "tokens",
        "model",
        "timestamp",
    ] {
        if let Some(value) = patch.get(field) {
            message[field] = value.clone();
        }
    }
    if let Some(updates) = patch.get("toolCalls").and_then(Value::as_array) {
        if !message.get("toolCalls").is_some_and(Value::is_array) {
            message["toolCalls"] = Value::Array(Vec::new());
        }
        if let Some(calls) = message.get_mut("toolCalls").and_then(Value::as_array_mut) {
            for update in updates {
                let Some(update_obj) = update.as_object() else {
                    continue;
                };
                if let Some(call) = update_obj.get("id").and_then(|uid| {
                    calls
                        .iter_mut()
                        .find(|call| call.get("id") == Some(uid))
                        .and_then(Value::as_object_mut)
                }) {
                    for (key, value) in update_obj {
                        call.insert(key.clone(), value.clone());
                    }
                } else {
                    calls.push(update.clone());
                }
            }
        }
    }
}

fn apply_message_patch(messages: &mut Vec<Value>, patch: &Value) {
    patch_one(messages, patch);
    if let Some(updates) = patch.get("updates").and_then(Value::as_array) {
        for update in updates {
            patch_one(messages, update);
        }
    }
    if let Some(ids) = patch.get("removeIds").and_then(Value::as_array) {
        messages.retain(|message| !ids.contains(&message["id"]));
    }
    if let Some(ids) = patch.get("orderIds").and_then(Value::as_array) {
        let mut ordered = Vec::new();
        for id in ids {
            if let Some(index) = messages.iter().position(|message| message["id"] == *id) {
                ordered.push(messages.remove(index));
            }
        }
        messages.extend(ordered);
    }
}

// Gemini JSON session structures
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GeminiSession {
    session_id: String,
    start_time: Option<String>,
    last_updated: Option<String>,
    #[serde(default)]
    messages: Vec<Value>,
    kind: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GeminiMessage {
    timestamp: Option<String>,
    #[serde(rename = "type")]
    message_type: String,
    content: Option<GeminiContent>,
    display_content: Option<GeminiContent>,
    model: Option<String>,
    thoughts: Option<Vec<GeminiThought>>,
    tokens: Option<GeminiTokens>,
    #[serde(default)]
    tool_calls: Option<Vec<Value>>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum GeminiContent {
    Text(String),
    Parts(Vec<GeminiContent>),
    Part(GeminiContentPart),
}

impl GeminiContent {
    fn into_text(self) -> String {
        match self {
            Self::Text(text) => text,
            Self::Parts(parts) => parts.into_iter().map(Self::into_text).collect::<String>(),
            Self::Part(part) => {
                if part.thought {
                    String::new()
                } else {
                    part.text.unwrap_or_default()
                }
            }
        }
    }
}

#[derive(Debug, Deserialize)]
struct GeminiContentPart {
    text: Option<String>,
    #[serde(default)]
    thought: bool,
}

#[derive(Debug, Deserialize, Default)]
struct GeminiThought {
    #[serde(default)]
    subject: Option<String>,
    #[serde(default)]
    description: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
struct GeminiTokens {
    #[serde(default)]
    input: Option<u32>,
    #[serde(default)]
    output: Option<u32>,
    #[serde(default)]
    cached: Option<u32>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[tokio::test]
    async fn latest_discovery_excludes_newer_subagent_recordings_unless_requested() {
        let dir = TempDir::new().unwrap();
        let main = dir.path().join("session-main.json");
        let child = dir.path().join("session-child.jsonl");
        fs::write(
            &main,
            serde_json::json!({"sessionId":"main","messages":[{"type":"user","content":"main"}]})
                .to_string(),
        )
        .await
        .unwrap();
        fs::write(&child, serde_json::json!({"sessionId":"child","kind":"subagent","messages":[{"type":"user","content":"child"}]}).to_string()).await.unwrap();
        assert_eq!(
            GeminiProvider::new().sessions_in(dir.path()).await.unwrap(),
            vec![main.clone()]
        );
        let with_subagents = GeminiProvider::new()
            .with_include_subagents(true)
            .sessions_in(dir.path())
            .await
            .unwrap();
        assert_eq!(with_subagents.len(), 2);
        assert!(with_subagents.contains(&main));
        assert!(with_subagents.contains(&child));
    }

    async fn parse_records(records: &[Value]) -> ChatSession {
        let dir = TempDir::new().unwrap();
        let file = dir.path().join("session.jsonl");
        let mut lines = vec![serde_json::json!({"sessionId":"test","projectHash":"hash","startTime":"not-a-time","lastUpdated":null}).to_string()];
        lines.extend(records.iter().map(Value::to_string));
        fs::write(&file, lines.join("\n")).await.unwrap();
        GeminiProvider::new().parse_session(&file).await.unwrap()
    }

    #[tokio::test]
    async fn accepts_native_single_parts_and_mixed_part_lists() {
        let session = parse_records(&[
            serde_json::json!({"id":"u","type":"user","content":{"text":"single part  "}}),
            serde_json::json!({"id":"a","type":"gemini","content":["prefix ",{"text":"body"},{"inlineData":{"mimeType":"image/png","data":"fixture"}}," suffix  "]}),
        ]).await;
        assert_eq!(session.messages[0].content, "single part  ");
        assert_eq!(session.messages[1].content, "prefix body suffix  ");
    }

    #[tokio::test]
    async fn preserves_message_usage_once_with_or_without_text_before_tools_and_handles_partial_fields(
    ) {
        for content in ["", "Reading the file"] {
            let session = parse_records(&[serde_json::json!({
                "id":"a","type":"gemini","content":content,"model":"gemini-model",
                "tokens":{"input":12,"output":6},
                "thoughts":[{"description":"description only"}],
                "toolCalls":[
                    {"id":"first","name":"read_file","args":{"path":"a"},"result":[{"text":"contents"}]},
                    {"id":"second","name":"read_file","args":{"path":"b"}}
                ]
            })]).await;
            let usage: Vec<_> = session
                .messages
                .iter()
                .filter_map(|message| message.metadata.tokens.as_ref())
                .collect();
            assert_eq!(usage.len(), 1);
            assert_eq!(
                (usage[0].input, usage[0].output, usage[0].cached),
                (12, 6, 0)
            );
            assert!(session.messages[0].metadata.tokens.is_some());
        }

        // Explicit null toolCalls must not fail deserialization.
        let session = parse_records(&[serde_json::json!({
            "id":"a","type":"gemini","content":"ok","toolCalls":null
        })])
        .await;
        assert_eq!(session.messages.len(), 1);
    }

    #[tokio::test]
    async fn prefers_jsonl_over_superseded_json_snapshot() {
        let dir = TempDir::new().unwrap();
        let snapshot = dir.path().join("session.json");
        let log = dir.path().join("session.jsonl");
        let header = serde_json::json!({"sessionId":"migrating","projectHash":"hash"});
        fs::write(&snapshot, header.to_string()).await.unwrap();
        fs::write(&log, header.to_string()).await.unwrap();

        let selected = GeminiProvider::new()
            .select_source_paths(vec![snapshot.clone(), log.clone()])
            .await
            .unwrap();
        assert_eq!(selected, vec![log.clone()]);
        assert_eq!(
            GeminiProvider::new().sessions_in(dir.path()).await.unwrap(),
            vec![log]
        );
    }

    #[tokio::test]
    async fn replays_replacements_checkpoints_patches_and_rewinds_in_native_order() {
        let session = parse_records(&[
            serde_json::json!({"id":"u","type":"user","content":"old"}),
            serde_json::json!({"$set":{"messages":[
                {"id":"u","type":"user","content":"ask","timestamp":"2026-01-01T00:00:05Z"},
                {"id":"a","type":"gemini","content":"draft","timestamp":"2026-01-01T00:00:01Z"},
                {"id":"cut","type":"gemini","content":"discard"}
            ]}}),
            serde_json::json!({"id":"a","type":"gemini","content":"replacement","timestamp":"2026-01-01T00:00:01Z"}),
            serde_json::json!({"$patch":{"updates":[{"id":"a","content":"patched"}]}}),
            serde_json::json!({"$rewindTo":"cut"}),
            serde_json::json!({"id":"a2","type":"gemini","content":"later"}),
            serde_json::json!({"$patch":{"removeIds":["a2"],"orderIds":["a"]}}),
        ]).await;
        assert_eq!(
            session
                .messages
                .iter()
                .map(|message| message.content.as_str())
                .collect::<Vec<_>>(),
            vec!["ask", "patched"]
        );
        assert!(session.messages[0].timestamp > session.messages[1].timestamp);
        assert_eq!(session.started_at, session.messages[0].timestamp);
        assert_eq!(session.updated_at, session.messages[1].timestamp);
        assert!(session.project_path.as_os_str().is_empty());
        let cleared = parse_records(&[
            serde_json::json!({"id":"u","type":"user","content":"ask"}),
            serde_json::json!({"$rewindTo":"absent"}),
        ])
        .await;
        assert!(cleared.messages.is_empty());
        assert!(cleared.started_at.is_none());
        assert!(cleared.updated_at.is_none());
    }

    #[tokio::test]
    async fn patch_order_keeps_unmentioned_messages_first() {
        let session = parse_records(&[
            serde_json::json!({"id":"one","type":"user","content":"one"}),
            serde_json::json!({"id":"two","type":"user","content":"two"}),
            serde_json::json!({"id":"three","type":"user","content":"three"}),
            serde_json::json!({"$patch":{"orderIds":["three","one"]}}),
        ])
        .await;
        assert_eq!(
            session
                .messages
                .iter()
                .map(|message| message.content.as_str())
                .collect::<Vec<_>>(),
            vec!["two", "three", "one"]
        );
    }

    #[tokio::test]
    async fn exports_display_text_thoughts_and_patched_tool_status_and_results() {
        let session = parse_records(&[
            serde_json::json!({"id":"u","type":"user","content":"expanded context","displayContent":[{"text":"human "},{"text":"request  "}]}),
            serde_json::json!({"id":"a","type":"gemini","content":"","model":"recorded-model","thoughts":[{"subject":"plan","description":"check"}],"toolCalls":[{"id":"c","name":"read","args":{"path":"x"},"status":"executing"}]}),
            serde_json::json!({"$patch":{"id":"a","toolCalls":[{"id":"c","status":"error","result":[{"text":"permission denied  "}]}]}}),
        ]).await;
        assert_eq!(session.messages[0].content, "human request  ");
        assert_eq!(session.messages[1].metadata.thoughts, vec!["plan: check"]);
        assert_eq!(
            session.messages[2].metadata.model.as_deref(),
            Some("recorded-model")
        );
        assert!(session.messages[2].timestamp.is_none());
        let value: Value =
            serde_json::from_str(&crate::exporter::json::generate(&session, true).unwrap())
                .unwrap();
        assert_eq!(value["turns"][1]["parts"][1]["tool_call_id"], "c");
        assert_eq!(value["turns"][1]["parts"][1]["is_error"], true);
        assert!(value["turns"][1]["parts"][1]["result"]
            .as_str()
            .unwrap()
            .contains("permission denied  "));
        let without_tools: Value =
            serde_json::from_str(&crate::exporter::json::generate(&session, false).unwrap())
                .unwrap();
        assert_eq!(
            without_tools["turns"][1]["parts"].as_array().unwrap().len(),
            1
        );
    }

    #[tokio::test]
    async fn legacy_json_does_not_invent_dates_or_a_project_path() {
        let dir = TempDir::new().unwrap();
        let file = dir.path().join("session.json");
        fs::write(&file, serde_json::json!({"sessionId":"legacy","projectHash":"opaque-hash","startTime":"bad","messages":[
            {"id":"u","type":"user","content":[{"text":"line1\n"},{"text":"line2  "}]},
            {"id":"a","type":"gemini","timestamp":"invalid","content":"answer","displayContent":" "}
        ]}).to_string()).await.unwrap();
        let session = GeminiProvider::new().parse_session(&file).await.unwrap();
        assert!(session.started_at.is_none() && session.updated_at.is_none());
        assert!(session.project_path.as_os_str().is_empty());
        assert_eq!(session.messages[0].content, "line1\nline2  ");
        assert_eq!(session.messages[1].content, "answer");
        assert!(session
            .messages
            .iter()
            .all(|message| message.timestamp.is_none()));
    }

    #[tokio::test]
    async fn subagent_recordings_are_not_attributed_to_the_main_assistant() {
        let session = parse_records(&[
            serde_json::json!({"$set":{"kind":"subagent"}}),
            serde_json::json!({"id":"u","type":"user","content":"child"}),
        ])
        .await;
        assert!(session.messages.is_empty());

        // Running toolCall with streaming partial result preserves status: "running".
        let running = parse_records(&[
            serde_json::json!({"id":"u","type":"user","content":"build"}),
            serde_json::json!({"id":"a","type":"gemini","content":"","toolCalls":[{"id":"c1","name":"run_shell_command","args":{"cmd":"cargo build"},"status":"executing","result":[{"text":"compiling..."}]}]}),
        ])
        .await;
        let doc: Value =
            serde_json::from_str(&crate::exporter::json::generate(&running, true).unwrap())
                .unwrap();
        let tool_part = &doc["turns"][1]["parts"][0];
        assert_eq!(tool_part["result"], "compiling...");
        assert_eq!(tool_part["is_error"], Value::Null);
        assert_eq!(tool_part["status"], "running");
    }

    #[tokio::test]
    async fn parses_current_jsonl_history() {
        let temp_dir = TempDir::new().unwrap();
        let project_path = temp_dir.path().join("project");
        let project_dir = temp_dir.path().join("project-name");
        let chats = project_dir.join("chats");
        std::fs::create_dir_all(&chats).unwrap();
        std::fs::write(
            project_dir.join(".project_root"),
            project_path.to_string_lossy().as_bytes(),
        )
        .unwrap();
        let session_path = chats.join("session-test.jsonl");
        std::fs::write(
            &session_path,
            concat!(
                r#"{"sessionId":"session-test","projectHash":"project-name","startTime":"2026-01-01T00:00:00Z","lastUpdated":"2026-01-01T00:00:01Z","kind":"main"}"#,
                "\n",
                r#"{"id":"user-1","timestamp":"2026-01-01T00:00:00Z","type":"user","content":[{"text":"Hello"}]}"#,
                "\n",
                r#"{"id":"assistant-1","timestamp":"2026-01-01T00:00:01Z","type":"gemini","content":"Hi","model":"gemini-test","tokens":{"input":1,"output":2,"cached":0}}"#,
                "\n"
            ),
        )
        .unwrap();

        let provider = GeminiProvider::new();
        let session = provider.parse_session(&session_path).await.unwrap();

        assert_eq!(session.session_id, "session-test");
        assert_eq!(session.project_path, project_path);
        assert_eq!(session.messages.len(), 2);
        assert_eq!(session.messages[0].content, "Hello");
        assert_eq!(session.messages[1].content, "Hi");
    }

    #[tokio::test]
    async fn discovers_all_local_sessions_across_projects_excluding_subagents() {
        let dir = TempDir::new().unwrap();
        let chats_a = dir.path().join("proj-a/chats");
        let chats_b = dir.path().join("proj-b/chats");
        let non_chat_dir = dir.path().join("bin");
        fs::create_dir_all(&chats_a).await.unwrap();
        fs::create_dir_all(&chats_b).await.unwrap();
        fs::create_dir_all(&non_chat_dir).await.unwrap();

        let main_a = chats_a.join("session-a.json");
        let subagent_a = chats_a.join("session-sub.jsonl");
        let main_b_snapshot = chats_b.join("session-b.json");
        let main_b_log = chats_b.join("session-b.jsonl");
        fs::write(
            &main_a,
            serde_json::json!({"sessionId":"a","messages":[{"type":"user","content":"a"}]})
                .to_string(),
        )
        .await
        .unwrap();
        fs::write(
            &subagent_a,
            serde_json::json!({"sessionId":"sub","kind":"subagent","messages":[{"type":"user","content":"sub"}]}).to_string(),
        )
        .await
        .unwrap();
        fs::write(
            &main_b_snapshot,
            serde_json::json!({"sessionId":"b","messages":[{"type":"user","content":"b1"}]})
                .to_string(),
        )
        .await
        .unwrap();
        fs::write(
            &main_b_log,
            format!(
                "{}\n{}\n",
                serde_json::json!({"sessionId":"b"}),
                serde_json::json!({"id":"u1","type":"user","content":"b1"})
            ),
        )
        .await
        .unwrap();

        let provider = GeminiProvider::with_data_dir(dir.path().to_path_buf());
        let sessions = provider.get_all_local_sessions().await.unwrap();
        assert_eq!(sessions.len(), 2);
        assert!(sessions.contains(&main_a));
        assert!(sessions.contains(&main_b_log));
        assert!(!sessions.contains(&subagent_a));
        assert!(!sessions.contains(&main_b_snapshot));
    }
}
