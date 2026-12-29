use super::jsonl::{probe_jsonl, JsonlReader};
use crate::error::Result;
use crate::providers::base::*;
use crate::utils::path;
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::Value;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use tokio::fs;

pub struct CodexProvider {
    data_dirs: Option<Vec<PathBuf>>,
    include_subagents: bool,
    include_auto_reviews: bool,
}

impl CodexProvider {
    pub fn new() -> Self {
        Self {
            data_dirs: None,
            include_subagents: false,
            include_auto_reviews: false,
        }
    }

    pub fn with_include_subagents(mut self, include_subagents: bool) -> Self {
        self.include_subagents = include_subagents;
        self
    }

    pub fn with_include_auto_reviews(mut self, include_auto_reviews: bool) -> Self {
        self.include_auto_reviews = include_auto_reviews;
        self
    }

    #[cfg(test)]
    fn with_data_dir(data_dir: PathBuf) -> Self {
        Self {
            data_dirs: Some(vec![data_dir]),
            include_subagents: false,
            include_auto_reviews: false,
        }
    }

    #[cfg(test)]
    fn with_data_dirs(directories: Vec<PathBuf>) -> Self {
        Self {
            data_dirs: Some(directories),
            include_subagents: false,
            include_auto_reviews: false,
        }
    }

    fn should_skip(&self, flags: SessionMetaFlags) -> bool {
        (!self.include_auto_reviews && flags.is_auto_review)
            || (!self.include_subagents && flags.is_subagent)
    }

    fn data_dirs(&self) -> Result<Vec<PathBuf>> {
        if let Some(directories) = &self.data_dirs {
            return Ok(directories.clone());
        }

        let root = path::home_dir()?.join(".codex");
        Ok(vec![root.join("sessions"), root.join("archived_sessions")])
    }
}

#[async_trait]
impl Provider for CodexProvider {
    fn name(&self) -> &str {
        "codex"
    }

    async fn find_session(&self, project_path: &Path, session_id: &str) -> Result<Option<PathBuf>> {
        for base_session_dir in self.data_dirs()? {
            for entry in walkdir::WalkDir::new(base_session_dir)
                .into_iter()
                .filter_map(|entry| entry.ok())
            {
                let path = entry.path();
                let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
                    continue;
                };
                if path.is_file()
                    && path.extension().and_then(|extension| extension.to_str()) == Some("jsonl")
                    && (stem == session_id || stem.ends_with(&format!("-{session_id}")))
                {
                    let (cwd, flags) = self.probe_session_meta(path).await?;
                    if self.should_skip(flags) {
                        continue;
                    }
                    if let Some(cwd) = cwd {
                        if path::paths_equivalent(&cwd, project_path).await {
                            return Ok(Some(path.to_path_buf()));
                        }
                    }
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

    async fn select_source_paths(&self, paths: Vec<PathBuf>) -> Result<Vec<PathBuf>> {
        let mut selected = Vec::new();
        for path in paths {
            if path.extension().and_then(|s| s.to_str()) != Some("jsonl") {
                continue;
            }
            if !self.include_subagents || !self.include_auto_reviews {
                if let Ok((_, flags)) = self.probe_session_meta(&path).await {
                    if self.should_skip(flags) {
                        continue;
                    }
                }
            }
            selected.push(path);
        }
        Ok(selected)
    }

    async fn parse_session(&self, file_path: &Path) -> Result<ChatSession> {
        let (session, _) = self.parse_rollout(file_path).await?;
        Ok(session)
    }

    async fn parse_sessions(
        &self,
        file_path: &Path,
        session_id: Option<&str>,
    ) -> Result<Vec<Result<ChatSession>>> {
        let (session, flags) = self.parse_rollout(file_path).await?;
        let filtered = (!self.should_skip(flags)).then_some(session);
        Ok(single_session_result(filtered, session_id))
    }

    fn has_history(&self) -> bool {
        self.data_dirs()
            .is_ok_and(|directories| directories.iter().any(|directory| directory.is_dir()))
    }
}

impl CodexProvider {
    async fn parse_rollout(&self, file_path: &Path) -> Result<(ChatSession, SessionMetaFlags)> {
        let mut records = JsonlReader::open(file_path).await?;

        let mut messages = Vec::new();
        let mut session_id = file_path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or("unknown")
            .to_string();
        let mut session_project_path = PathBuf::new();
        // A resumed or forked rollout replays the sessions it continues, so only the
        // first `session_meta` identifies this file.
        let mut identified = false;
        let mut meta_flags = SessionMetaFlags::default();
        let mut current_model: Option<String> = None;
        let mut token_watermark: usize = 0;
        let mut last_total_tokens: Option<u64> = None;

        while let Some(event) = records.next::<CodexEvent>().await? {
            match event.event_type.as_str() {
                "session_meta" if !identified => {
                    identified = true;
                    if let Some(payload) = event.payload {
                        meta_flags = classify_session_meta(&payload);
                        if let Some(id) = payload
                            .get("id")
                            .or_else(|| payload.get("session_id"))
                            .and_then(Value::as_str)
                            .filter(|id| !id.is_empty())
                        {
                            session_id = rollout_session_id(file_path, id);
                        }
                        if let Some(cwd) = payload
                            .get("cwd")
                            .and_then(Value::as_str)
                            .filter(|cwd| !cwd.is_empty())
                        {
                            session_project_path = PathBuf::from(cwd);
                        }
                    }
                }
                "turn_context" => {
                    // A new turn context starts a fresh turn boundary so subsequent token counts
                    // never bleed backwards into an earlier turn that lacked usage events.
                    token_watermark = messages.len();
                    if let Some(payload) = event.payload.as_ref() {
                        if let Some(model_val) = payload.get("model") {
                            current_model = model_val
                                .as_str()
                                .filter(|model| !model.is_empty())
                                .map(str::to_string);
                        }
                        if session_project_path.as_os_str().is_empty() {
                            if let Some(cwd) = payload
                                .get("cwd")
                                .and_then(Value::as_str)
                                .filter(|cwd| !cwd.is_empty())
                            {
                                session_project_path = PathBuf::from(cwd);
                            }
                        }
                    }
                }
                "event_msg" => {
                    if let Some(payload) = event.payload.as_ref() {
                        if payload.get("type").and_then(Value::as_str) == Some("token_count") {
                            let total = payload
                                .pointer("/info/total_token_usage/total_tokens")
                                .and_then(Value::as_u64);
                            if total.is_some() && total == last_total_tokens {
                                continue;
                            }
                            if let Some(usage) =
                                extract_token_usage(payload.pointer("/info/last_token_usage"))
                            {
                                last_total_tokens = total;
                                attach_turn_tokens(&mut messages, token_watermark, usage);
                                token_watermark = messages.len();
                            }
                        }
                    }
                }
                "compacted" if messages.is_empty() => {
                    if let Some(history) = event
                        .payload
                        .as_ref()
                        .and_then(|p| p.get("replacement_history"))
                        .and_then(Value::as_array)
                    {
                        for item in history {
                            for mut msg in
                                self.parse_response_item(item.clone(), event.timestamp.as_deref())?
                            {
                                if matches!(msg.role, MessageRole::Assistant(_)) {
                                    msg.metadata.model = current_model.clone();
                                }
                                messages.push(msg);
                            }
                        }
                        token_watermark = messages.len();
                    }
                }
                "response_item" => {
                    if let Some(payload) = event.payload {
                        for mut msg in
                            self.parse_response_item(payload, event.timestamp.as_deref())?
                        {
                            if matches!(msg.role, MessageRole::Assistant(_)) {
                                msg.metadata.model = current_model.clone();
                            }
                            messages.push(msg);
                        }
                    }
                }
                _ => {}
            }
        }

        let (started_at, updated_at) = message_time_range(&messages);
        Ok((
            ChatSession {
                session_id,
                provider: self.name().to_string(),
                project_path: session_project_path,
                started_at,
                updated_at,
                messages,
            },
            meta_flags,
        ))
    }
    async fn discover_sessions(&self, project_path: Option<&Path>) -> Result<Vec<PathBuf>> {
        let mut candidates = Vec::new();
        for directory in self.data_dirs()? {
            if !directory.is_dir() {
                continue;
            }
            for entry in walkdir::WalkDir::new(directory)
                .into_iter()
                .filter_map(|entry| entry.ok())
            {
                let path = entry.path();
                if !path.is_file() || path.extension().and_then(|s| s.to_str()) != Some("jsonl") {
                    continue;
                }
                if !self.include_subagents || !self.include_auto_reviews || project_path.is_some() {
                    let Ok((cwd, flags)) = self.probe_session_meta(path).await else {
                        continue;
                    };
                    if self.should_skip(flags) {
                        continue;
                    }
                    if let Some(project) = project_path {
                        let Some(cwd) = cwd else {
                            continue;
                        };
                        if !path::paths_equivalent(&cwd, project).await {
                            continue;
                        }
                    }
                }
                if let Ok(modified) = fs::metadata(path)
                    .await
                    .and_then(|metadata| metadata.modified())
                {
                    candidates.push((path.to_path_buf(), modified));
                }
            }
        }

        // Sort by modification time, newest first
        candidates.sort_by_key(|candidate| std::cmp::Reverse(candidate.1));

        Ok(candidates.into_iter().map(|(p, _)| p).collect())
    }

    #[cfg(test)]
    async fn probe_project_path(
        &self,
        file_path: &Path,
        target_project_path: &Path,
    ) -> Result<bool> {
        let (cwd, _) = self.probe_session_meta(file_path).await?;
        match cwd {
            Some(cwd) => Ok(path::paths_equivalent(&cwd, target_project_path).await),
            None => Ok(false),
        }
    }

    async fn probe_session_meta(
        &self,
        file_path: &Path,
    ) -> Result<(Option<PathBuf>, SessionMetaFlags)> {
        let mut meta_cwd: Option<PathBuf> = None;
        let mut turn_cwd: Option<PathBuf> = None;
        let mut flags = SessionMetaFlags::default();
        let mut saw_meta = false;

        probe_jsonl(file_path, 50, |line| {
            if let Ok(event) = serde_json::from_str::<CodexEvent>(line) {
                match event.event_type.as_str() {
                    "session_meta" if !saw_meta => {
                        saw_meta = true;
                        if let Some(payload) = event.payload.as_ref() {
                            flags = classify_session_meta(payload);
                            meta_cwd = payload
                                .get("cwd")
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                                .map(PathBuf::from);
                        }
                    }
                    "turn_context" if turn_cwd.is_none() => {
                        if let Some(payload) = event.payload.as_ref() {
                            turn_cwd = payload
                                .get("cwd")
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                                .map(PathBuf::from);
                        }
                    }
                    _ => {}
                }
                if saw_meta && meta_cwd.is_some() {
                    return ControlFlow::Break(());
                }
            }
            ControlFlow::Continue(())
        })
        .await?;
        Ok((meta_cwd.or(turn_cwd), flags))
    }

    fn parse_response_item(
        &self,
        payload: Value,
        timestamp: Option<&str>,
    ) -> Result<Vec<ChatMessage>> {
        let timestamp = timestamp.and_then(parse_rfc3339);
        if is_tool_payload(&payload) {
            return Ok(vec![ChatMessage::tool(timestamp, payload)]);
        }

        if payload.get("type").and_then(Value::as_str) == Some("reasoning") {
            // Codex stores the verbatim chain of thought encrypted; only the summary is readable.
            let reasoning = payload
                .get("summary")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|item| item.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n\n");
            return Ok(if reasoning.trim().is_empty() {
                Vec::new()
            } else {
                vec![ChatMessage::reasoning(timestamp, reasoning)]
            });
        }

        let role = match payload.get("role").and_then(Value::as_str) {
            Some("user") => MessageRole::User,
            Some("assistant") => MessageRole::Assistant(AssistantOutput::Message),
            // Drop `developer` / `system` instructions: Codex injects prompt scaffolding
            // and `<command_sessions>` polling blocks that users never see in the app.
            _ => return Ok(Vec::new()),
        };

        // Strip harness scaffolding per item before joining text blocks so an inline
        // `<in-app-browser-context>` prefix on any block never merges into surrounding prose.
        let items = payload
            .get("content")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|item| {
                let mut item = item.clone();
                if role == MessageRole::User {
                    let updated = {
                        let raw = item.get("text").and_then(Value::as_str)?;
                        let stripped = strip_codex_harness_user_prefix(raw);
                        if stripped.is_empty() || is_codex_harness_user_block(stripped) {
                            return None;
                        }
                        (stripped.len() != raw.len()).then(|| stripped.to_string())
                    };
                    if let Some(text) = updated {
                        if let Some(obj) = item.as_object_mut() {
                            obj.insert("text".into(), Value::String(text));
                        }
                    }
                    return Some(item);
                }
                item.get("text")
                    .or_else(|| item.get("refusal"))
                    .is_some()
                    .then_some(item)
            })
            .collect();
        Ok(
            join_consecutive_text(items, &["input_text", "output_text", "text"])
                .into_iter()
                .filter_map(|item| {
                    item.get("text")
                        .or_else(|| item.get("refusal"))
                        .and_then(Value::as_str)
                        .filter(|content| !content.is_empty())
                        .map(str::to_string)
                })
                .map(|content| ChatMessage {
                    timestamp,
                    role,
                    content,
                    metadata: MessageMetadata::default(),
                })
                .collect(),
        )
    }
}

/// Strip inline Codex ambient browser context prefix when attached to a user prompt.
fn strip_codex_harness_user_prefix(text: &str) -> &str {
    let mut current = text;
    loop {
        let trimmed = current.trim_start();
        if trimmed.starts_with("<in-app-browser-context") {
            if let Some(end) = trimmed.find("</in-app-browser-context>") {
                current = trimmed[end + "</in-app-browser-context>".len()..]
                    .trim_start_matches(['\r', '\n']);
                continue;
            }
        }
        break;
    }
    current
}

/// Detect Codex CLI/App harness scaffolding injected as `role: "user"` items that
/// are not human-authored prompts in the UI.
fn is_codex_harness_user_block(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return false;
    }
    if trimmed.starts_with("# AGENTS.md instructions") && trimmed.ends_with("</INSTRUCTIONS>") {
        return true;
    }
    const WRAPPED_TAGS: &[(&str, &str)] = &[
        ("<environment_context>", "</environment_context>"),
        ("<permissions instructions>", "</permissions instructions>"),
        ("<collaboration_mode>", "</collaboration_mode>"),
        (
            "<side_conversation_boundary>",
            "</side_conversation_boundary>",
        ),
        (
            "<external_codex_apps_open_page>",
            "</external_codex_apps_open_page>",
        ),
        ("<skill>", "</skill>"),
    ];
    if WRAPPED_TAGS
        .iter()
        .any(|(open, close)| trimmed.starts_with(open) && trimmed.ends_with(close))
    {
        return true;
    }
    trimmed.starts_with("<in-app-browser-context") && trimmed.ends_with("</in-app-browser-context>")
}

// Codex JSONL event structures
#[derive(Debug, Deserialize)]
struct CodexEvent {
    #[serde(rename = "type")]
    event_type: String,
    timestamp: Option<String>,
    payload: Option<Value>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct SessionMetaFlags {
    is_auto_review: bool,
    is_subagent: bool,
}

fn classify_session_meta(payload: &Value) -> SessionMetaFlags {
    let is_guardian_thread = payload
        .get("thread_source")
        .and_then(Value::as_str)
        .is_some_and(|source| source == "guardian_review");
    let is_guardian_source = match payload.get("source") {
        Some(Value::String(source)) => matches!(source.as_str(), "guardian" | "guardian_review"),
        Some(Value::Object(map)) => map
            .get("subagent")
            .and_then(Value::as_object)
            .and_then(|sub| sub.get("other"))
            .and_then(Value::as_str)
            .is_some_and(|other| other == "guardian"),
        _ => false,
    };
    if is_guardian_thread || is_guardian_source {
        return SessionMetaFlags {
            is_auto_review: true,
            is_subagent: false,
        };
    }

    let has_parent_thread = payload
        .get("parent_thread_id")
        .and_then(Value::as_str)
        .is_some_and(|id| !id.trim().is_empty());
    let is_subagent_thread = payload
        .get("thread_source")
        .and_then(Value::as_str)
        .is_some_and(|source| source == "subagent");
    let is_subagent_source = match payload.get("source") {
        Some(Value::String(source)) => source == "subagent",
        Some(Value::Object(map)) => map.contains_key("subagent"),
        _ => false,
    };

    SessionMetaFlags {
        is_auto_review: false,
        is_subagent: has_parent_thread || is_subagent_thread || is_subagent_source,
    }
}

fn extract_token_usage(value: Option<&Value>) -> Option<TokenUsage> {
    let usage = value?.as_object()?;
    TokenUsage::non_zero(
        usage
            .get("input_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        usage
            .get("output_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        usage
            .get("cached_input_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0),
    )
}

fn attach_turn_tokens(messages: &mut [ChatMessage], watermark: usize, usage: TokenUsage) {
    let start = watermark.min(messages.len());
    let slice = &mut messages[start..];
    if let Some(target) = slice.iter_mut().find(|msg| {
        matches!(
            msg.role,
            MessageRole::Assistant(AssistantOutput::Message | AssistantOutput::Reasoning)
        ) && msg.metadata.tokens.is_none()
    }) {
        target.metadata.tokens = Some(usage);
        return;
    }
    if let Some(target) = slice
        .iter_mut()
        .find(|msg| matches!(msg.role, MessageRole::Assistant(_)) && msg.metadata.tokens.is_none())
    {
        target.metadata.tokens = Some(usage);
    }
}

fn rollout_session_id(file_path: &Path, meta_id: &str) -> String {
    if let Some(stem) = file_path.file_stem().and_then(|stem| stem.to_str()) {
        if let Some((prefix, suffix)) = stem.split_once(&format!("{meta_id}_")) {
            if !suffix.is_empty() && (prefix.is_empty() || prefix.ends_with('-')) {
                return format!("{meta_id}_{suffix}");
            }
        }
    }
    meta_id.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn session_meta_line(session_id: &str, cwd: &Path) -> String {
        serde_json::json!({
            "type": "session_meta",
            "timestamp": "2026-04-01T00:00:00Z",
            "payload": { "id": session_id, "cwd": cwd.to_string_lossy() }
        })
        .to_string()
    }

    #[tokio::test]
    async fn parses_response_items_with_token_counts_and_preserves_session_meta_cwd() {
        let dir = TempDir::new().unwrap();
        let file = dir.path().join("modern.jsonl");
        let lines = [
            serde_json::json!({"type":"session_meta","payload":{"session_id":"own","cwd":"/original/project"}}),
            serde_json::json!({"type":"turn_context","payload":{"model":"native-model","cwd":""}}),
            serde_json::json!({"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"request  "}]}}),
            serde_json::json!({"type":"response_item","payload":{"type":"reasoning","summary":[{"text":"thinking"}]}}),
            serde_json::json!({"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"answer"}]}}),
            serde_json::json!({"type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":100,"cached_input_tokens":40,"output_tokens":20},"total_token_usage":{"total_tokens":120}}}}),
            // Duplicate total_token_usage snapshot must not attach twice.
            serde_json::json!({"type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":100,"cached_input_tokens":40,"output_tokens":20},"total_token_usage":{"total_tokens":120}}}}),
        ];
        let content = lines
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(&file, &content).await.unwrap();
        let session = CodexProvider::new().parse_session(&file).await.unwrap();
        assert_eq!(session.session_id, "own");
        assert_eq!(session.project_path, PathBuf::from("/original/project"));
        assert_eq!(session.messages.len(), 3);
        assert_eq!(session.messages[0].content, "request  ");
        let tokens = session.messages[1].metadata.tokens.as_ref().unwrap();
        assert_eq!((tokens.input, tokens.output, tokens.cached), (100, 20, 40));
        assert!(session.messages[2].metadata.tokens.is_none());
        assert_eq!(
            session.messages[2].metadata.model.as_deref(),
            Some("native-model")
        );
    }

    #[tokio::test]
    async fn discovers_archived_sessions_when_active_history_is_missing() {
        let dir = TempDir::new().unwrap();
        let project = dir.path().join("project");
        fs::create_dir(&project).await.unwrap();
        let active = dir.path().join("sessions");
        let archive = dir.path().join("archived_sessions");
        fs::create_dir(&archive).await.unwrap();
        let rollout = archive.join("rollout-archived-id.jsonl");
        fs::write(&rollout, session_meta_line("archived-id", &project))
            .await
            .unwrap();
        fs::write(
            archive.join("rollout-other-id.jsonl"),
            session_meta_line("other-id", &dir.path().join("other-project")),
        )
        .await
        .unwrap();
        let provider = CodexProvider::with_data_dirs(vec![active, archive]);
        assert!(provider.has_history());
        assert_eq!(
            provider.get_all_sessions(&project).await.unwrap(),
            vec![rollout.clone()]
        );
        assert_eq!(
            provider
                .find_session(&project, "archived-id")
                .await
                .unwrap(),
            Some(rollout.clone())
        );
        assert_eq!(
            provider
                .get_all_sessions(&project)
                .await
                .unwrap()
                .into_iter()
                .next(),
            Some(rollout)
        );
    }

    #[tokio::test]
    async fn discovers_all_local_sessions_across_projects_and_archives() {
        let dir = TempDir::new().unwrap();
        let active = dir.path().join("sessions");
        let archive = dir.path().join("archived_sessions");
        let missing = dir.path().join("missing_sessions");
        let nested_active = active.join("2026/04/01");
        fs::create_dir_all(&nested_active).await.unwrap();
        fs::create_dir_all(&archive).await.unwrap();

        let older = nested_active.join("rollout-project-a.jsonl");
        let newer = archive.join("rollout-project-b.jsonl");
        let auxiliary = archive.join("notes.json");
        fs::write(&older, session_meta_line("a", Path::new("/project-a")))
            .await
            .unwrap();
        fs::write(&newer, session_meta_line("b", Path::new("/project-b")))
            .await
            .unwrap();
        fs::write(&auxiliary, "{}").await.unwrap();

        let base = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        std::fs::File::options()
            .write(true)
            .open(&older)
            .unwrap()
            .set_modified(base)
            .unwrap();
        std::fs::File::options()
            .write(true)
            .open(&newer)
            .unwrap()
            .set_modified(base + std::time::Duration::from_secs(60))
            .unwrap();

        let provider = CodexProvider::with_data_dirs(vec![missing, active, archive]);
        assert_eq!(
            provider.get_all_local_sessions().await.unwrap(),
            vec![newer, older]
        );
    }

    #[tokio::test]
    async fn forked_rollouts_keep_unique_session_ids_and_stable_repeat_pulls() {
        let dir = TempDir::new().unwrap();
        let project = dir.path().join("project");
        let sessions_dir = dir.path().join("sessions/2026/12/25");
        let history_dir = dir.path().join("out");
        fs::create_dir_all(&project).await.unwrap();
        fs::create_dir_all(&sessions_dir).await.unwrap();

        let root_id = "01a27772-773a-7e80-b905-409eb38fd26e";
        let fork_a_id = "01a29762-d3c7-74d2-8df5-c7d2ad163110";
        let fork_b_id = "01a2ab49-c0f9-7c63-9f8a-cdad0dd02c1e";

        let write_rollout = |name: &str, text: &str| {
            let path = sessions_dir.join(name);
            let lines = [
                session_meta_line(root_id, &project),
                serde_json::json!({
                    "type": "response_item",
                    "timestamp": "2026-12-25T00:00:00Z",
                    "payload": {
                        "type": "message",
                        "role": "user",
                        "content": [{"type": "input_text", "text": text}]
                    }
                })
                .to_string(),
            ]
            .join("\n");
            std::fs::write(&path, lines).unwrap();
            path
        };

        let parent = write_rollout(
            &format!("rollout-2026-12-15T10-05-20-{root_id}.jsonl"),
            "parent conversation",
        );
        let fork_a = write_rollout(
            &format!("rollout-2026-12-21T14-56-06-{root_id}_{fork_a_id}.jsonl"),
            "first continuation",
        );
        let fork_b = write_rollout(
            &format!("rollout-2026-12-25T11-41-07-{root_id}_{fork_b_id}.jsonl"),
            "second continuation",
        );

        let provider =
            std::sync::Arc::new(CodexProvider::with_data_dir(dir.path().join("sessions")));
        assert_eq!(
            provider.parse_session(&parent).await.unwrap().session_id,
            root_id
        );
        assert_eq!(
            provider.parse_session(&fork_a).await.unwrap().session_id,
            format!("{root_id}_{fork_a_id}")
        );
        assert_eq!(
            provider.parse_session(&fork_b).await.unwrap().session_id,
            format!("{root_id}_{fork_b_id}")
        );
        assert_eq!(
            provider.find_session(&project, root_id).await.unwrap(),
            Some(parent.clone())
        );
        assert_eq!(
            provider
                .find_session(&project, &format!("{root_id}_{fork_a_id}"))
                .await
                .unwrap(),
            Some(fork_a.clone())
        );

        // First sync exports 3 distinct files; second sync reports UpToDate for all 3.
        let all_paths = provider.get_all_local_sessions().await.unwrap();
        assert_eq!(all_paths.len(), 3);
        let options = crate::exporter::ExportOptions::default();
        let tracker = std::sync::Arc::new(
            crate::session::SessionTracker::new(&history_dir, provider.name(), options.format)
                .await
                .unwrap(),
        );
        let first = crate::synchronizer::Synchronizer::new(
            provider.clone(),
            history_dir.clone(),
            tracker,
            options,
        )
        .sync_selected_paths(all_paths.clone(), false, None, None)
        .await;
        assert_eq!(first.len(), 3);
        assert!(first
            .iter()
            .all(|(_, status)| matches!(status, crate::synchronizer::SyncStatus::Synced { .. })));
        assert_eq!(std::fs::read_dir(&history_dir).unwrap().count(), 3);

        let tracker = std::sync::Arc::new(
            crate::session::SessionTracker::new(&history_dir, provider.name(), options.format)
                .await
                .unwrap(),
        );
        let second =
            crate::synchronizer::Synchronizer::new(provider, history_dir, tracker, options)
                .sync_selected_paths(all_paths, false, None, None)
                .await;
        assert_eq!(second.len(), 3);
        assert!(second
            .iter()
            .all(|(_, status)| *status == crate::synchronizer::SyncStatus::UpToDate));
    }

    #[tokio::test]
    async fn records_model_changes_without_borrowing_a_future_turn_model() {
        let dir = TempDir::new().unwrap();
        let file = dir.path().join("models.jsonl");
        let mut lines = vec![session_meta_line("own-id", dir.path())];
        for model in [None, Some("model-one"), Some("model-two"), None] {
            lines.push(
                serde_json::json!({"type":"turn_context","payload":{"model":model}}).to_string(),
            );
            lines.push(serde_json::json!({"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"answer"}]}}).to_string());
            lines.push(serde_json::json!({"type":"response_item","payload":{"type":"reasoning","summary":[{"text":"summary"}]}}).to_string());
        }
        fs::write(&file, lines.join("\n") + "\n{\"type\":")
            .await
            .unwrap();
        let session = CodexProvider::new().parse_session(&file).await.unwrap();
        let models = session
            .messages
            .iter()
            .map(|message| message.metadata.model.as_deref())
            .collect::<Vec<_>>();
        assert_eq!(
            models,
            vec![
                None,
                None,
                Some("model-one"),
                Some("model-one"),
                Some("model-two"),
                Some("model-two"),
                None,
                None
            ]
        );
        assert_eq!(session.session_id, "own-id");
    }

    #[tokio::test]
    async fn discovers_session_outside_recent_date_directories() {
        let temp_dir = TempDir::new().unwrap();
        let project_path = temp_dir.path().join("project");
        let session_path = temp_dir
            .path()
            .join("2020")
            .join("01")
            .join("01")
            .join("session.jsonl");
        tokio::fs::create_dir_all(session_path.parent().unwrap())
            .await
            .unwrap();
        tokio::fs::create_dir(&project_path).await.unwrap();
        tokio::fs::write(
            &session_path,
            session_meta_line("long-running-session", &project_path),
        )
        .await
        .unwrap();

        let found = CodexProvider::with_data_dir(temp_dir.path().to_path_buf())
            .get_all_sessions(&project_path)
            .await
            .unwrap();

        assert_eq!(found, vec![session_path]);
    }

    #[tokio::test]
    async fn parses_canonical_session_id_and_requires_same_project() {
        let temp_dir = TempDir::new().unwrap();
        let file_path = temp_dir.path().join("rollout-with-prefix.jsonl");
        let project_path = temp_dir.path().join("project");
        tokio::fs::create_dir(&project_path).await.unwrap();
        tokio::fs::write(
            &file_path,
            session_meta_line("canonical-session-id", &project_path),
        )
        .await
        .unwrap();

        let provider = CodexProvider::new();

        assert!(provider
            .probe_project_path(&file_path, &project_path)
            .await
            .unwrap());
        assert!(!provider
            .probe_project_path(&file_path, &project_path.join("nested"))
            .await
            .unwrap());
        assert_eq!(
            provider.parse_session(&file_path).await.unwrap().session_id,
            "canonical-session-id"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn probe_project_path_accepts_symlink_equivalent_cwd() {
        use std::os::unix::fs::symlink;

        let temp_dir = TempDir::new().unwrap();
        let real_project = temp_dir.path().join("real-project");
        let linked_project = temp_dir.path().join("linked-project");
        let file_path = temp_dir.path().join("session.jsonl");
        tokio::fs::create_dir(&real_project).await.unwrap();
        symlink(&real_project, &linked_project).unwrap();
        tokio::fs::write(&file_path, session_meta_line("session-id", &linked_project))
            .await
            .unwrap();

        assert!(CodexProvider::new()
            .probe_project_path(&file_path, &real_project)
            .await
            .unwrap());
    }

    #[tokio::test]
    async fn detects_and_normalizes_tool_payloads_without_a_type_allowlist() {
        let temp_dir = TempDir::new().unwrap();
        let file_path = temp_dir.path().join("session.jsonl");
        let payloads = [
            serde_json::json!({
                "type": "function_call",
                "name": "read_file",
                "arguments": "{\"path\":\"src/main.rs\"}",
                "call_id": "call-1",
                "provider_extension": {
                    "content": [{"type": "input_file", "file_id": "file-1"}]
                }
            }),
            serde_json::json!({
                "type": "function_call_output",
                "call_id": "call-1",
                "output": [{"type": "input_text", "text": "file contents", "extra": true}]
            }),
            serde_json::json!({
                "type": "tool_search_call",
                "call_id": "call-2",
                "arguments": {"query": "read"}
            }),
            serde_json::json!({
                "type": "tool_search_output",
                "call_id": "call-2",
                "tools": [{"name": "read_file", "defer_loading": true}]
            }),
            serde_json::json!({
                "type": "future_tool_action",
                "call_id": "call-3",
                "provider_payload": {"kept": true}
            }),
        ];
        let expected = [
            serde_json::json!({
                "name": "read_file",
                "arguments": {"path": "src/main.rs"},
                "provider_extension": {
                    "content": [{"type": "input_file", "file_id": "file-1"}]
                }
            }),
            serde_json::json!({
                "output": [{"type": "input_text", "text": "file contents", "extra": true}]
            }),
            serde_json::json!({"arguments": {"query": "read"}}),
            serde_json::json!({
                "tools": [{"name": "read_file", "defer_loading": true}]
            }),
            serde_json::json!({"provider_payload": {"kept": true}}),
        ];
        let lines = payloads.iter().enumerate().map(|(index, payload)| {
            serde_json::json!({
                "type": "response_item",
                "timestamp": format!("2026-07-22T00:00:0{index}Z"),
                "payload": payload
            })
        });
        tokio::fs::write(
            &file_path,
            lines
                .map(|line| line.to_string())
                .collect::<Vec<_>>()
                .join("\n"),
        )
        .await
        .unwrap();

        let session = CodexProvider::new()
            .parse_session(&file_path)
            .await
            .unwrap();

        assert_eq!(session.messages.len(), payloads.len());
        assert!(session
            .messages
            .iter()
            .all(|message| message.role == MessageRole::Assistant(AssistantOutput::Tool)));
        for (message, expected) in session.messages.iter().zip(expected) {
            assert_eq!(
                serde_json::from_str::<Value>(&message.content).unwrap(),
                expected
            );
        }
    }

    #[tokio::test]
    async fn joins_user_text_blocks_while_dropping_harness_scaffolding() {
        let temp_dir = TempDir::new().unwrap();
        let file_path = temp_dir.path().join("session.jsonl");
        let event = serde_json::json!({
            "type": "response_item",
            "timestamp": "invalid",
            "payload": {
                "type": "message",
                "id": "message-1",
                "role": "user",
                "content": [
                    {"type": "input_text", "text": "<environment_context><cwd>/tmp</cwd></environment_context>"},
                    {"type": "input_text", "text": "first block"},
                    {"type": "input_text", "text": "second block"}
                ]
            }
        });
        tokio::fs::write(&file_path, event.to_string())
            .await
            .unwrap();

        let session = CodexProvider::new()
            .parse_session(&file_path)
            .await
            .unwrap();

        assert_eq!(session.messages.len(), 1);
        assert_eq!(session.started_at, None);
        assert_eq!(session.updated_at, None);
        assert!(session
            .messages
            .iter()
            .all(|message| message.timestamp.is_none()));
        assert_eq!(session.messages[0].content, "first block\n\nsecond block");
    }

    #[tokio::test]
    async fn dropped_media_does_not_split_one_request() {
        let temp_dir = TempDir::new().unwrap();
        let file_path = temp_dir.path().join("session.jsonl");
        let event = serde_json::json!({
            "type": "response_item",
            "timestamp": "2026-08-14T00:00:00Z",
            "payload": {
                "type": "message",
                "role": "user",
                "content": [
                    {"type": "input_text", "text": "before the screenshot"},
                    {"type": "input_image", "image_url": "data:..."},
                    {"type": "input_text", "text": "after the screenshot"}
                ]
            }
        });
        tokio::fs::write(&file_path, event.to_string())
            .await
            .unwrap();

        let session = CodexProvider::new()
            .parse_session(&file_path)
            .await
            .unwrap();

        // The image is not exported, so it cannot split what the user sent at once.
        assert_eq!(
            session
                .messages
                .iter()
                .map(|message| message.content.as_str())
                .collect::<Vec<_>>(),
            ["before the screenshot\n\nafter the screenshot"]
        );
    }

    #[tokio::test]
    async fn identity_comes_from_the_rollouts_own_session_meta() {
        let temp_dir = TempDir::new().unwrap();
        let file_path = temp_dir.path().join("resumed.jsonl");
        let project_path = temp_dir.path().join("project");
        tokio::fs::create_dir(&project_path).await.unwrap();
        // A resumed rollout replays the session it continues, including its metadata.
        tokio::fs::write(
            &file_path,
            format!(
                "{}\n{}",
                session_meta_line("resumed-session", &project_path),
                session_meta_line("replayed-earlier-session", &project_path),
            ),
        )
        .await
        .unwrap();

        let session = CodexProvider::new()
            .parse_session(&file_path)
            .await
            .unwrap();

        assert_eq!(session.session_id, "resumed-session");
    }

    #[tokio::test]
    async fn records_readable_reasoning_and_skips_encrypted_only_reasoning() {
        let temp_dir = TempDir::new().unwrap();
        let file_path = temp_dir.path().join("session.jsonl");
        let payloads = [
            serde_json::json!({
                "type": "reasoning",
                "id": "reasoning-1",
                "summary": [
                    {"type": "summary_text", "text": "**Planning the search**"},
                    {"type": "summary_text", "text": "Checking the submodule"}
                ],
                "encrypted_content": "opaque"
            }),
            serde_json::json!({
                "type": "reasoning",
                "id": "reasoning-2",
                "summary": [],
                "encrypted_content": "opaque"
            }),
            serde_json::json!({
                "type": "message",
                "id": "message-1",
                "role": "assistant",
                "content": [{"type": "output_text", "text": "Found it"}]
            }),
            serde_json::json!({
                "type": "message",
                "id": "message-2",
                "role": "developer",
                "content": [{"type": "input_text", "text": "<command_sessions>none</command_sessions>"}]
            }),
            serde_json::json!({
                "type": "message",
                "id": "message-3",
                "role": "user",
                "content": [
                    {"type": "input_text", "text": "# AGENTS.md instructions for /repo\n\n<INSTRUCTIONS>\nrules\n</INSTRUCTIONS>"},
                    {"type": "input_text", "text": "<environment_context>\n  <cwd>/repo</cwd>\n</environment_context>"},
                    {"type": "input_text", "text": "<in-app-browser-context source=\"ambient-ui-state\">ctx</in-app-browser-context>\n\nFix the bug in parser"}
                ]
            }),
        ];
        let lines = payloads
            .iter()
            .map(|payload| {
                serde_json::json!({
                    "type": "response_item",
                    "timestamp": "2026-08-13T00:00:00Z",
                    "payload": payload
                })
                .to_string()
            })
            .collect::<Vec<_>>()
            .join("\n");
        tokio::fs::write(&file_path, lines).await.unwrap();

        let session = CodexProvider::new()
            .parse_session(&file_path)
            .await
            .unwrap();

        let recorded = session
            .messages
            .iter()
            .map(|message| (message.role, message.content.as_str()))
            .collect::<Vec<_>>();
        assert_eq!(
            recorded,
            vec![
                (
                    MessageRole::Assistant(AssistantOutput::Reasoning),
                    "**Planning the search**\n\nChecking the submodule"
                ),
                (MessageRole::Assistant(AssistantOutput::Message), "Found it"),
                (MessageRole::User, "Fix the bug in parser"),
            ]
        );
    }

    #[tokio::test]
    async fn filters_auto_reviews_and_subagents_independently() {
        let dir = TempDir::new().unwrap();
        let project = dir.path().join("workspace");
        std::fs::create_dir_all(&project).unwrap();

        let write_rollout = |name: &str, meta_payload: Value| {
            let path = dir.path().join(name);
            let lines = [
                serde_json::json!({
                    "type": "session_meta",
                    "timestamp": "2026-12-28T00:00:00Z",
                    "payload": meta_payload,
                }),
                serde_json::json!({
                    "type": "response_item",
                    "timestamp": "2026-12-28T00:00:01Z",
                    "payload": {
                        "type": "message",
                        "role": "user",
                        "content": [{"type": "input_text", "text": "hello"}]
                    }
                }),
            ];
            std::fs::write(
                &path,
                lines
                    .iter()
                    .map(Value::to_string)
                    .collect::<Vec<_>>()
                    .join("\n"),
            )
            .unwrap();
            path
        };

        let user_main = write_rollout(
            "user-main.jsonl",
            serde_json::json!({
                "id": "main-1",
                "cwd": project,
                "source": "vscode",
                "thread_source": "user",
            }),
        );
        let user_side = write_rollout(
            "user-side.jsonl",
            serde_json::json!({
                "id": "side-1",
                "cwd": project,
                "forked_from_id": "main-1",
                "source": "vscode",
                "thread_source": "user",
            }),
        );
        let guardian_subagent = write_rollout(
            "guardian-sub.jsonl",
            serde_json::json!({
                "id": "guard-1",
                "cwd": project,
                "parent_thread_id": "main-1",
                "source": {"subagent": {"other": "guardian"}},
                "thread_source": "guardian_review",
            }),
        );
        let guardian_standalone = write_rollout(
            "guardian-standalone.jsonl",
            serde_json::json!({
                "id": "guard-2",
                "cwd": project,
                "source": "cli",
                "thread_source": "guardian_review",
            }),
        );
        let worker_subagent = write_rollout(
            "worker-subagent.jsonl",
            serde_json::json!({
                "id": "sub-1",
                "cwd": project,
                "parent_thread_id": "main-1",
                "source": {"subagent": "review"},
            }),
        );

        let all_inputs = vec![
            user_main.clone(),
            user_side.clone(),
            guardian_subagent.clone(),
            guardian_standalone.clone(),
            worker_subagent.clone(),
        ];

        // Default: both auto-reviews and subagents are skipped.
        let default_provider = CodexProvider::with_data_dir(dir.path().to_path_buf());
        let local_default = default_provider.get_all_local_sessions().await.unwrap();
        assert_eq!(local_default.len(), 2);
        assert!(local_default.contains(&user_main));
        assert!(local_default.contains(&user_side));
        assert_eq!(
            default_provider
                .select_source_paths(all_inputs.clone())
                .await
                .unwrap(),
            vec![user_main.clone(), user_side.clone()]
        );

        // --include-subagents only: includes worker subagent, STILL skips both guardian rollouts.
        let subagents_only =
            CodexProvider::with_data_dir(dir.path().to_path_buf()).with_include_subagents(true);
        let local_sub = subagents_only.get_all_local_sessions().await.unwrap();
        assert_eq!(local_sub.len(), 3);
        assert!(local_sub.contains(&worker_subagent));
        assert!(!local_sub.contains(&guardian_subagent));
        assert!(!local_sub.contains(&guardian_standalone));

        // --include-auto-reviews only: includes both guardian rollouts, STILL skips worker subagent.
        let reviews_only =
            CodexProvider::with_data_dir(dir.path().to_path_buf()).with_include_auto_reviews(true);
        let local_rev = reviews_only.get_all_local_sessions().await.unwrap();
        assert_eq!(local_rev.len(), 4);
        assert!(local_rev.contains(&guardian_subagent));
        assert!(local_rev.contains(&guardian_standalone));
        assert!(!local_rev.contains(&worker_subagent));

        // Both enabled: includes all 5.
        let both_on = CodexProvider::with_data_dir(dir.path().to_path_buf())
            .with_include_subagents(true)
            .with_include_auto_reviews(true);
        assert_eq!(both_on.get_all_local_sessions().await.unwrap().len(), 5);
        assert_eq!(
            both_on.select_source_paths(all_inputs).await.unwrap().len(),
            5
        );
    }

    #[tokio::test]
    async fn excludes_developer_tool_declarations_and_populates_structured_tool_fields() {
        let dir = TempDir::new().unwrap();
        let file = dir.path().join("tools.jsonl");
        let lines = [
            serde_json::json!({
                "type": "session_meta",
                "timestamp": "2026-12-20T00:00:00Z",
                "payload": {"id": "codex-tools", "cwd": dir.path().to_string_lossy()}
            }),
            serde_json::json!({"type":"turn_context","payload":{"model":"gpt-5.4"}}),
            serde_json::json!({
                "type": "response_item",
                "timestamp": "2026-12-20T00:00:00Z",
                "payload": {
                    "type": "additional_tools",
                    "id": "at_1",
                    "role": "developer",
                    "tools": [{"type": "namespace", "name": "functions", "tools": [{"type": "custom", "name": "exec"}]}]
                }
            }),
            serde_json::json!({
                "type": "response_item",
                "timestamp": "2026-12-20T00:00:01Z",
                "payload": {
                    "type": "message",
                    "role": "user",
                    "content": [{"type": "input_text", "text": "run checks"}]
                }
            }),
            serde_json::json!({
                "type": "response_item",
                "timestamp": "2026-12-20T00:00:02Z",
                "payload": {
                    "type": "custom_tool_call",
                    "id": "ctc_1",
                    "status": "completed",
                    "call_id": "call_exec",
                    "name": "exec",
                    "input": "text('ok');"
                }
            }),
            serde_json::json!({
                "type": "response_item",
                "timestamp": "2026-12-20T00:00:03Z",
                "payload": {
                    "type": "custom_tool_call_output",
                    "id": "ctco_1",
                    "call_id": "call_exec",
                    "output": [
                        {"type": "input_text", "text": "Script completed\nOutput:\n"},
                        {"type": "input_text", "text": "ok"}
                    ]
                }
            }),
            serde_json::json!({
                "type": "response_item",
                "timestamp": "2026-12-20T00:00:04Z",
                "payload": {
                    "type": "function_call",
                    "id": "fc_1",
                    "status": "completed",
                    "call_id": "call_wait",
                    "name": "wait",
                    "arguments": "{\"yield_time_ms\":1000}"
                }
            }),
            serde_json::json!({
                "type": "response_item",
                "timestamp": "2026-12-20T00:00:05Z",
                "payload": {
                    "type": "function_call_output",
                    "id": "fco_1",
                    "call_id": "call_wait",
                    "output": "done"
                }
            }),
        ];
        fs::write(
            &file,
            lines
                .iter()
                .map(Value::to_string)
                .collect::<Vec<_>>()
                .join("\n"),
        )
        .await
        .unwrap();

        let session = CodexProvider::new().parse_session(&file).await.unwrap();
        let exported: Value =
            serde_json::from_str(&crate::exporter::json::generate(&session, true).unwrap())
                .unwrap();

        let turns = exported["turns"].as_array().unwrap();
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[0]["role"], "user");
        let parts = turns[1]["parts"].as_array().unwrap();
        assert_eq!(parts.len(), 2);

        assert_eq!(parts[0]["kind"], "tool");
        assert_eq!(parts[0]["tool_name"], "exec");
        assert_eq!(parts[0]["arguments"], "text('ok');");
        assert_eq!(parts[0]["result"], "Script completed\nOutput:\nok");
        assert_eq!(parts[0]["is_error"], Value::Null);
        assert_eq!(parts[0]["tool_call_id"], "call_exec");
        assert_eq!(parts[0]["model"], "gpt-5.4");

        assert_eq!(parts[1]["kind"], "tool");
        assert_eq!(parts[1]["tool_name"], "wait");
        assert_eq!(
            parts[1]["arguments"],
            serde_json::json!({"yield_time_ms": 1000})
        );
        assert_eq!(parts[1]["result"], "done");
        assert_eq!(parts[1]["is_error"], Value::Null);
        assert_eq!(parts[1]["tool_call_id"], "call_wait");
    }

    #[tokio::test]
    async fn token_watermark_advances_per_turn_and_filtered_subagent_returns_zero_sessions() {
        let dir = TempDir::new().unwrap();

        // Turn 1 has no token_count; turn 2's token_count must attach to turn 2, not turn 1.
        let file = dir.path().join("turn-tokens.jsonl");
        let lines = [
            serde_json::json!({"type": "session_meta", "payload": {"id": "s-tok", "cwd": dir.path()}}),
            serde_json::json!({"type": "turn_context", "payload": {"model": "gpt-5.4"}}),
            serde_json::json!({"type": "response_item", "payload": {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "q1"}]}}),
            serde_json::json!({"type": "response_item", "payload": {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "a1"}]}}),
            serde_json::json!({"type": "turn_context", "payload": {"model": "gpt-5.4"}}),
            serde_json::json!({"type": "response_item", "payload": {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "q2"}]}}),
            serde_json::json!({"type": "response_item", "payload": {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "a2"}]}}),
            serde_json::json!({"type": "event_msg", "payload": {"type": "token_count", "info": {"total_token_usage": {"total_tokens": 50}, "last_token_usage": {"input_tokens": 30, "output_tokens": 20, "cached_input_tokens": 5}}}}),
        ];
        fs::write(
            &file,
            lines
                .iter()
                .map(Value::to_string)
                .collect::<Vec<_>>()
                .join("\n"),
        )
        .await
        .unwrap();

        let session = CodexProvider::new().parse_session(&file).await.unwrap();
        assert_eq!(session.messages.len(), 4);
        assert!(session.messages[1].metadata.tokens.is_none());
        assert_eq!(
            session.messages[3].metadata.tokens,
            Some(TokenUsage {
                input: 30,
                output: 20,
                cached: 5,
            })
        );

        let subagent = dir.path().join("sub.jsonl");
        fs::write(
            &subagent,
            serde_json::json!({
                "type": "session_meta",
                "payload": {"id": "sub-1", "cwd": dir.path(), "source": {"subagent": "review"}}
            })
            .to_string(),
        )
        .await
        .unwrap();
        assert!(CodexProvider::new()
            .parse_sessions(&subagent, None)
            .await
            .unwrap()
            .is_empty());
    }
}
