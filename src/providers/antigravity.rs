use super::jsonl::JsonlReader;
use super::sqlite;
use crate::error::{Result, WaylogError};
use crate::providers::base::*;
use crate::utils::path;
use async_trait::async_trait;
use rusqlite::OptionalExtension;
use serde::Deserialize;
use serde_json::Value;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use tokio::fs;
use tokio::io::{AsyncBufReadExt, BufReader};

pub struct AntigravityProvider {
    data_dir: Option<PathBuf>,
    name: &'static str,
    directory: &'static str,
    include_subagents: bool,
}

impl AntigravityProvider {
    pub fn new() -> Self {
        Self::for_surface("antigravity", "antigravity-cli")
    }

    pub fn for_surface(name: &'static str, directory: &'static str) -> Self {
        Self {
            data_dir: None,
            name,
            directory,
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
            name: "antigravity",
            directory: "antigravity-cli",
            include_subagents: false,
        }
    }

    fn data_dir(&self) -> Result<PathBuf> {
        Ok(self
            .data_dir
            .clone()
            .unwrap_or(path::home_dir()?.join(".gemini").join(self.directory)))
    }
}

#[async_trait]
impl Provider for AntigravityProvider {
    fn name(&self) -> &str {
        self.name
    }

    fn is_project_scoped(&self) -> bool {
        false
    }

    async fn find_session(&self, _: &Path, session_id: &str) -> Result<Option<PathBuf>> {
        let data_dir = self.data_dir()?;
        if !data_dir.exists() {
            return Ok(None);
        }
        if !self.include_subagents
            && Self::subagent_conversation_ids(&data_dir).contains(session_id)
        {
            return Ok(None);
        }
        Ok(self.transcript_path_for_conversation(session_id).await)
    }

    async fn get_all_sessions(&self, project_path: &Path) -> Result<Vec<PathBuf>> {
        let data_dir = self.data_dir()?;
        if !data_dir.exists() {
            return Ok(Vec::new());
        }

        let _ = project_path;
        let subagents = if self.include_subagents {
            HashSet::new()
        } else {
            Self::subagent_conversation_ids(&data_dir)
        };
        let mut conversation_ids = HashSet::new();
        let brain = data_dir.join("brain");
        if brain.is_dir() {
            let mut entries = fs::read_dir(brain).await?;
            while let Some(entry) = entries.next_entry().await? {
                if entry.file_type().await?.is_dir() {
                    let id = entry.file_name().to_string_lossy().into_owned();
                    if !subagents.contains(&id) {
                        conversation_ids.insert(id);
                    }
                }
            }
        }
        let mut candidates = Vec::new();

        for conversation_id in conversation_ids {
            let Some(transcript_path) = self
                .transcript_path_for_conversation(&conversation_id)
                .await
            else {
                continue;
            };

            if let Ok(metadata) = fs::metadata(&transcript_path).await {
                if let Ok(modified) = metadata.modified() {
                    candidates.push((transcript_path, modified));
                }
            }
        }

        candidates.sort_by_key(|candidate| std::cmp::Reverse(candidate.1));
        Ok(candidates.into_iter().map(|(p, _)| p).collect())
    }

    async fn get_all_local_sessions(&self) -> Result<Vec<PathBuf>> {
        self.get_all_sessions(Path::new("")).await
    }

    async fn parse_session(&self, file_path: &Path) -> Result<ChatSession> {
        let (session_id, data_dir) = transcript_location(file_path).ok_or_else(|| {
            WaylogError::PathError(format!(
                "Antigravity transcript must retain brain/<session-id>/.system_generated/logs/transcript[_full].jsonl: {}",
                file_path.display()
            ))
        })?;
        let project_path = Self::project_path_for_conversation(data_dir, session_id)
            .await
            .unwrap_or_else(|error| {
                tracing::warn!(%error, session_id, "Could not read optional project metadata");
                None
            })
            .unwrap_or_default();
        let mut records = JsonlReader::open(file_path).await?;

        let mut messages = Vec::new();
        let mut pending_tools = VecDeque::new();
        let mut next_pair_id = 0u64;
        while let Some(event) = records.next::<AntigravityEvent>().await? {
            event.push_chat_messages(&mut messages, &mut pending_tools, &mut next_pair_id);
        }

        let (started_at, updated_at) = message_time_range(&messages);
        Ok(ChatSession {
            session_id: session_id.to_string(),
            provider: self.name().to_string(),
            project_path,
            started_at,
            updated_at,
            messages,
        })
    }

    async fn select_source_paths(&self, paths: Vec<PathBuf>) -> Result<Vec<PathBuf>> {
        let full_transcripts: HashSet<&Path> = paths
            .iter()
            .filter(|path| {
                path.file_name()
                    .is_some_and(|name| name == "transcript_full.jsonl")
            })
            .map(PathBuf::as_path)
            .collect();
        let mut subagent_cache: HashMap<PathBuf, HashSet<String>> = HashMap::new();
        Ok(paths
            .iter()
            .filter(|path| {
                let is_preferred = path
                    .file_name()
                    .is_some_and(|name| name == "transcript_full.jsonl")
                    || (path
                        .file_name()
                        .is_some_and(|name| name == "transcript.jsonl")
                        && !full_transcripts
                            .contains(path.with_file_name("transcript_full.jsonl").as_path()));
                if !is_preferred {
                    return false;
                }
                if !self.include_subagents {
                    if let Some((session_id, data_dir)) = transcript_location(path) {
                        let subagents = subagent_cache
                            .entry(data_dir.to_path_buf())
                            .or_insert_with(|| Self::subagent_conversation_ids(data_dir));
                        if subagents.contains(session_id) {
                            return false;
                        }
                    }
                }
                true
            })
            .cloned()
            .collect())
    }

    fn has_history(&self) -> bool {
        self.data_dir().map(|d| d.exists()).unwrap_or(false)
    }
}

impl AntigravityProvider {
    fn subagent_conversation_ids(data_dir: &Path) -> HashSet<String> {
        let db_path = data_dir.join("conversation_summaries.db");
        if !db_path.is_file() {
            return HashSet::new();
        }
        match Self::read_subagent_conversation_ids(&db_path) {
            Ok(ids) => ids,
            Err(error) => {
                tracing::warn!(
                    %error,
                    path = %db_path.display(),
                    "Could not read Antigravity subagent metadata"
                );
                HashSet::new()
            }
        }
    }

    fn read_subagent_conversation_ids(
        db_path: &Path,
    ) -> std::result::Result<HashSet<String>, rusqlite::Error> {
        let connection = sqlite::open_readonly(db_path)?;

        let mut subagents = HashSet::new();

        if sqlite::table_exists(&connection, "conversation_summaries")? {
            let columns = sqlite::table_columns(&connection, "conversation_summaries")?;
            let predicates = subagent_summary_predicates(&columns);

            if !predicates.is_empty() && columns.contains("conversation_id") {
                let sql = format!(
                    "SELECT conversation_id FROM conversation_summaries WHERE {}",
                    predicates.join(" OR ")
                );
                let mut query = connection.prepare(&sql)?;
                let rows = query.query_map([], |row| row.get::<_, String>(0))?;
                for id in rows {
                    let id = id?;
                    if !id.is_empty() {
                        subagents.insert(id);
                    }
                }
            }
        }

        if sqlite::table_exists(&connection, "conversation_parents")? {
            let columns = sqlite::table_columns(&connection, "conversation_parents")?;
            if columns.contains("conversation_id") && columns.contains("parent_id") {
                let mut query = connection.prepare(
                    "SELECT conversation_id FROM conversation_parents \
                     WHERE parent_id IS NOT NULL AND parent_id != ''",
                )?;
                let rows = query.query_map([], |row| row.get::<_, String>(0))?;
                for id in rows {
                    let id = id?;
                    if !id.is_empty() {
                        subagents.insert(id);
                    }
                }
            }
        }

        Ok(subagents)
    }

    async fn project_path_for_conversation(
        data_dir: &Path,
        conversation_id: &str,
    ) -> Result<Option<PathBuf>> {
        let history_path = data_dir.join("history.jsonl");
        if history_path.exists() {
            let file = fs::File::open(&history_path).await?;
            let reader = BufReader::new(file);
            let mut lines = reader.lines();

            while let Some(line) = lines.next_line().await? {
                if line.trim().is_empty() {
                    continue;
                }

                let Ok(entry) = serde_json::from_str::<HistoryEntry>(&line) else {
                    continue;
                };

                if entry.conversation_id.as_deref() == Some(conversation_id)
                    && !entry.workspace.trim().is_empty()
                {
                    return Ok(Some(PathBuf::from(entry.workspace)));
                }
            }
        }
        let cache_path = data_dir.join("cache/last_conversations.json");
        if cache_path.is_file() {
            match fs::read(&cache_path)
                .await
                .map_err(WaylogError::from)
                .and_then(|bytes| {
                    serde_json::from_slice::<HashMap<String, String>>(&bytes)
                        .map_err(WaylogError::from)
                }) {
                Ok(mapping) => {
                    if let Some((workspace, _)) = mapping.into_iter().find(|(workspace, id)| {
                        id == conversation_id && !workspace.trim().is_empty()
                    }) {
                        return Ok(Some(PathBuf::from(workspace)));
                    }
                }
                Err(error) => {
                    tracing::warn!(
                        %error,
                        path = %cache_path.display(),
                        conversation_id,
                        "Could not read Antigravity last_conversations cache"
                    );
                }
            }
        }

        if let Some(workspace) = Self::workspace_path_from_db(data_dir, conversation_id) {
            return Ok(Some(workspace));
        }

        Ok(None)
    }

    fn workspace_path_from_db(data_dir: &Path, conversation_id: &str) -> Option<PathBuf> {
        let db_path = data_dir.join("conversation_summaries.db");
        if !db_path.is_file() {
            return None;
        }
        match Self::read_workspace_path_from_db(&db_path, conversation_id) {
            Ok(path) => path,
            Err(error) => {
                tracing::warn!(
                    %error,
                    path = %db_path.display(),
                    conversation_id,
                    "Could not read Antigravity workspace metadata from database"
                );
                None
            }
        }
    }

    fn read_workspace_path_from_db(
        db_path: &Path,
        conversation_id: &str,
    ) -> std::result::Result<Option<PathBuf>, rusqlite::Error> {
        let connection = sqlite::open_readonly(db_path)?;

        if sqlite::table_exists(&connection, "conversation_summaries")? {
            let columns = sqlite::table_columns(&connection, "conversation_summaries")?;
            if columns.contains("conversation_id") && columns.contains("workspace_uris") {
                let raw_uris: Option<String> = connection
                    .query_row(
                        "SELECT workspace_uris FROM conversation_summaries WHERE conversation_id = ?1 LIMIT 1",
                        [conversation_id],
                        |row| row.get(0),
                    )
                    .optional()?
                    .flatten();
                if let Some(path) = raw_uris.as_deref().and_then(parse_workspace_uris) {
                    return Ok(Some(path));
                }
            }
            if columns.contains("conversation_id") && columns.contains("raw_summary") {
                let raw_summary: Option<Vec<u8>> = connection
                    .query_row(
                        "SELECT raw_summary FROM conversation_summaries WHERE conversation_id = ?1 LIMIT 1",
                        [conversation_id],
                        |row| row.get(0),
                    )
                    .optional()?
                    .flatten();
                if let Some(path) = raw_summary
                    .as_deref()
                    .and_then(workspace_path_from_raw_summary_proto)
                {
                    return Ok(Some(path));
                }
            }
        }

        if sqlite::table_exists(&connection, "conversations_fts")? {
            let columns = sqlite::table_columns(&connection, "conversations_fts")?;
            if columns.contains("conversation_id")
                && columns.contains("workspace")
                && columns.contains("chunk_index")
            {
                let workspace: Option<String> = connection
                    .query_row(
                        "SELECT workspace FROM conversations_fts \
                         WHERE conversation_id = ?1 AND chunk_index = -1 LIMIT 1",
                        [conversation_id],
                        |row| row.get(0),
                    )
                    .optional()?
                    .flatten();
                if let Some(path) = workspace.as_deref().and_then(workspace_uri_to_path) {
                    return Ok(Some(path));
                }
            }
        }

        Ok(None)
    }

    async fn transcript_path_for_conversation(&self, conversation_id: &str) -> Option<PathBuf> {
        let log_dir = self
            .data_dir()
            .ok()?
            .join("brain")
            .join(conversation_id)
            .join(".system_generated")
            .join("logs");

        let full = log_dir.join("transcript_full.jsonl");
        if full.exists() {
            return Some(full);
        }

        let transcript = log_dir.join("transcript.jsonl");
        transcript.exists().then_some(transcript)
    }
}

fn subagent_summary_predicates(columns: &HashSet<String>) -> Vec<&'static str> {
    let mut predicates = Vec::new();
    if columns.contains("parent_conversation_id") {
        predicates.push("(parent_conversation_id IS NOT NULL AND parent_conversation_id != '')");
    }
    if columns.contains("nesting_depth") {
        predicates.push("(nesting_depth > 0)");
    }
    if columns.contains("non_top_level") {
        predicates.push("(non_top_level != 0)");
    }
    if columns.contains("spawner_conversation_id") {
        predicates.push("(spawner_conversation_id IS NOT NULL AND spawner_conversation_id != '')");
    }
    predicates
}

fn parse_workspace_uris(raw: &str) -> Option<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(value) = serde_json::from_str::<Value>(trimmed) {
        return match value {
            Value::Array(items) => items
                .iter()
                .filter_map(Value::as_str)
                .find_map(workspace_uri_to_path),
            Value::String(uri) => workspace_uri_to_path(&uri),
            _ => None,
        };
    }
    workspace_uri_to_path(trimmed)
}

fn workspace_uri_to_path(raw: &str) -> Option<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix("file://") {
        let path_part = if let Some(local) = rest.strip_prefix("localhost/") {
            format!("/{local}")
        } else if rest.starts_with('/') {
            rest.to_string()
        } else {
            return None;
        };
        let decoded = percent_decode_utf8(&path_part);
        let normalized = if decoded.len() >= 3
            && decoded.as_bytes()[0] == b'/'
            && decoded.as_bytes()[1].is_ascii_alphabetic()
            && decoded.as_bytes()[2] == b':'
        {
            &decoded[1..]
        } else {
            decoded.as_str()
        };
        let normalized = normalized.trim();
        return (!normalized.is_empty()).then(|| PathBuf::from(normalized));
    }
    if trimmed.contains("://") {
        return None;
    }
    Some(PathBuf::from(trimmed))
}

fn percent_decode_utf8(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| input.to_string())
}

fn transcript_location(path: &Path) -> Option<(&str, &Path)> {
    if !matches!(
        path.file_name()?.to_str()?,
        "transcript.jsonl" | "transcript_full.jsonl"
    ) {
        return None;
    }
    let logs = path.parent()?;
    let generated = logs.parent()?;
    let conversation = generated.parent()?;
    let brain = conversation.parent()?;
    if logs.file_name()? != "logs"
        || generated.file_name()? != ".system_generated"
        || brain.file_name()? != "brain"
    {
        return None;
    }
    Some((conversation.file_name()?.to_str()?, brain.parent()?))
}

fn user_request_text(content: String) -> String {
    let requests = extract_tag_bodies(&content, "<USER_REQUEST>", "</USER_REQUEST>", false);
    if requests.is_empty() {
        content
    } else {
        requests.join("\n\n")
    }
}

#[derive(Debug, Deserialize)]
struct HistoryEntry {
    workspace: String,
    #[serde(rename = "conversationId")]
    conversation_id: Option<String>,
}

/// Extract the first workspace URI from `CascadeTrajectorySummary` protobuf field 9
/// (repeated workspace message whose field 1 holds the URI string).
fn workspace_path_from_raw_summary_proto(buf: &[u8]) -> Option<PathBuf> {
    for nested in protobuf_bytes_fields(buf, 9)? {
        for uri_bytes in protobuf_bytes_fields(nested, 1).unwrap_or_default() {
            if let Some(path) = std::str::from_utf8(uri_bytes)
                .ok()
                .and_then(workspace_uri_to_path)
            {
                return Some(path);
            }
        }
    }
    None
}

#[derive(Debug, Deserialize)]
struct AntigravityEvent {
    #[serde(rename = "type", default)]
    event_type: String,
    #[serde(default)]
    source: String,
    status: Option<String>,
    created_at: Option<String>,
    model: Option<String>,
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    cache_read_tokens: Option<u64>,
    exit_code: Option<i64>,
    error: Option<Value>,
    content: Option<String>,
    thinking: Option<String>,
    tool_calls: Option<Vec<Value>>,
}

struct PendingToolCall {
    pair_id: u64,
    call_id: Option<String>,
    model: Option<String>,
}

impl AntigravityEvent {
    #[cfg(test)]
    fn into_chat_messages(self) -> Vec<ChatMessage> {
        let mut messages = Vec::new();
        let mut pending = VecDeque::new();
        let mut next_pair_id = 0;
        self.push_chat_messages(&mut messages, &mut pending, &mut next_pair_id);
        messages
    }

    fn push_chat_messages(
        self,
        out: &mut Vec<ChatMessage>,
        pending_tools: &mut VecDeque<PendingToolCall>,
        next_pair_id: &mut u64,
    ) {
        let timestamp = self.created_at.as_deref().and_then(parse_rfc3339);
        match (self.event_type.as_str(), self.source.as_str()) {
            ("USER_INPUT", "USER_EXPLICIT") => {
                pending_tools.clear();
                let content = user_request_text(self.content.unwrap_or_default());
                if !content.trim().is_empty() {
                    out.push(ChatMessage {
                        timestamp,
                        role: MessageRole::User,
                        content,
                        metadata: MessageMetadata::default(),
                    });
                }
            }
            ("PLANNER_RESPONSE", "MODEL") => {
                pending_tools.clear();
                let model = self.model.filter(|m| !m.is_empty());
                let tokens = TokenUsage::non_zero(
                    self.input_tokens.unwrap_or(0),
                    self.output_tokens.unwrap_or(0),
                    self.cache_read_tokens.unwrap_or(0),
                );
                let content = self.content.unwrap_or_default();
                let thinking = self.thinking.filter(|text| !text.trim().is_empty());
                let tool_calls = self.tool_calls.unwrap_or_default();
                let tool_names = tool_calls
                    .iter()
                    .filter_map(|call| call.get("name").and_then(Value::as_str))
                    .map(str::to_string)
                    .collect();

                let mut emitted = Vec::new();
                if !content.trim().is_empty() {
                    emitted.push(ChatMessage {
                        timestamp,
                        role: MessageRole::Assistant(AssistantOutput::Message),
                        content,
                        metadata: MessageMetadata {
                            tool_calls: tool_names,
                            thoughts: thinking.clone().into_iter().collect(),
                            ..Default::default()
                        },
                    });
                }
                if emitted.is_empty() {
                    if let Some(thinking) = thinking {
                        emitted.push(ChatMessage::reasoning(timestamp, thinking));
                    }
                }
                for call in tool_calls {
                    *next_pair_id += 1;
                    let pair_id = *next_pair_id;
                    let mut tool = ChatMessage::tool(timestamp, call);
                    tool.metadata.tool_pair_id = Some(pair_id);
                    pending_tools.push_back(PendingToolCall {
                        pair_id,
                        call_id: tool.metadata.tool_call_id.clone(),
                        model: model.clone(),
                    });
                    emitted.push(tool);
                }
                if let Some(model) = model {
                    for message in &mut emitted {
                        message.metadata.model = Some(model.clone());
                    }
                }
                if let Some(first) = emitted.first_mut() {
                    first.metadata.tokens = tokens;
                }
                out.extend(emitted);
            }
            ("GENERIC", "MODEL") => {
                let pending = pending_tools.pop_front();
                let error_text = self.error.as_ref().and_then(|value| match value {
                    Value::Null | Value::Bool(false) => None,
                    Value::String(text) if text.trim().is_empty() => None,
                    Value::String(text) => Some(text.clone()),
                    other => Some(other.to_string()),
                });
                let is_error = if self.exit_code.is_some_and(|code| code != 0)
                    || error_text.is_some()
                {
                    Some(true)
                } else if let Some(status_err) = self.status.as_deref().and_then(status_is_error) {
                    Some(status_err)
                } else if self.exit_code == Some(0)
                    && self.status.as_deref().is_none_or(str::is_empty)
                {
                    Some(false)
                } else {
                    None
                };
                let is_running =
                    is_error.is_none() && self.status.as_deref().is_some_and(status_is_running);
                let result_text = match self.content {
                    Some(text) if !text.trim().is_empty() => Some(text),
                    blank_or_none => error_text
                        .or(blank_or_none)
                        .filter(|text| is_error.is_some() || !text.is_empty()),
                };
                if is_error.is_none() && !is_running && result_text.is_none() {
                    return;
                }
                let mut payload = serde_json::Map::new();
                payload.insert("type".into(), Value::String("tool_result".into()));
                if let Some(text) = result_text {
                    payload.insert("content".into(), Value::String(text));
                } else if let Some(status) = self.status.filter(|s| !s.is_empty()) {
                    payload.insert("status".into(), Value::String(status));
                }
                if let Some(is_error) = is_error {
                    payload.insert("is_error".into(), Value::Bool(is_error));
                }
                let mut tool_result = ChatMessage::tool(timestamp, Value::Object(payload));
                if is_running {
                    if let Some(tool) = tool_result.metadata.tool.as_mut() {
                        tool.status = Some("running");
                    }
                }
                if let Some(pending) = pending {
                    tool_result.metadata.tool_pair_id = Some(pending.pair_id);
                    tool_result.metadata.tool_call_id = pending.call_id;
                    tool_result.metadata.model = pending.model;
                }
                out.push(tool_result);
            }
            ("ERROR_MESSAGE", _) => {
                pending_tools.clear();
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;
    use tempfile::TempDir;

    #[tokio::test]
    async fn all_surfaces_discover_unmapped_brain_histories_and_choose_full_transcript() {
        for (name, surface) in [
            ("antigravity", "antigravity-cli"),
            ("antigravity-2", "antigravity"),
            ("antigravity-ide", "antigravity-ide"),
        ] {
            let dir = TempDir::new().unwrap();
            let logs = dir.path().join("brain/session/.system_generated/logs");
            fs::create_dir_all(&logs).await.unwrap();
            fs::write(logs.join("transcript.jsonl"), "").await.unwrap();
            let full = logs.join("transcript_full.jsonl");
            fs::write(&full, "{\"type\":\"USER_INPUT\",\"source\":\"USER_EXPLICIT\",\"content\":\"request  \"}\n").await.unwrap();
            let provider = AntigravityProvider {
                data_dir: Some(dir.path().to_path_buf()),
                name,
                directory: surface,
                include_subagents: false,
            };
            assert!(!provider.is_project_scoped());
            assert_eq!(
                provider
                    .get_all_sessions(Path::new("/unmapped-project"))
                    .await
                    .unwrap(),
                vec![full.clone()]
            );
            let session = provider.parse_session(&full).await.unwrap();
            assert_eq!(session.messages[0].content, "request  ");
            assert!(session.project_path.as_os_str().is_empty());
            assert_eq!(
                provider
                    .select_source_paths(vec![logs.join("transcript.jsonl"), full.clone()])
                    .await
                    .unwrap(),
                vec![full]
            );
        }
    }

    #[test]
    fn conversation_id_is_read_from_brain_path() {
        let path = Path::new(
            "/home/cody/.gemini/antigravity-cli/brain/session-1/.system_generated/logs/transcript_full.jsonl",
        );

        assert_eq!(
            transcript_location(path),
            Some(("session-1", Path::new("/home/cody/.gemini/antigravity-cli")))
        );
    }

    #[tokio::test]
    async fn relocated_native_trees_preserve_identity_and_use_only_adjacent_metadata() {
        let temp = TempDir::new().unwrap();
        let local = temp.path().join("local");
        fs::create_dir_all(&local).await.unwrap();
        fs::write(
            local.join("history.jsonl"),
            r#"{"workspace":"/wrong-local-project","conversationId":"one"}"#,
        )
        .await
        .unwrap();
        let provider = AntigravityProvider::with_data_dir(local);
        for root in ["original", "relocated"] {
            let surface = temp.path().join(root);
            fs::create_dir_all(surface.join("cache")).await.unwrap();
            fs::write(
                surface.join("history.jsonl"),
                r#"{"workspace":"/recorded-project","conversationId":"one"}"#,
            )
            .await
            .unwrap();
            fs::write(
                surface.join("cache/last_conversations.json"),
                r#"{"/cached-project":"two"}"#,
            )
            .await
            .unwrap();
            for (id, project) in [
                ("one", "/recorded-project"),
                ("two", "/cached-project"),
                ("unmapped", ""),
            ] {
                let logs = surface
                    .join("brain")
                    .join(id)
                    .join(".system_generated/logs");
                fs::create_dir_all(&logs).await.unwrap();
                let transcript = logs.join("transcript_full.jsonl");
                fs::write(
                    &transcript,
                    r#"{"type":"USER_INPUT","source":"USER_EXPLICIT","content":"request"}"#,
                )
                .await
                .unwrap();
                let session = provider.parse_session(&transcript).await.unwrap();
                assert_eq!(session.session_id, id);
                assert_eq!(session.project_path, Path::new(project));
            }
            fs::remove_file(surface.join("history.jsonl"))
                .await
                .unwrap();
            fs::remove_file(surface.join("cache/last_conversations.json"))
                .await
                .unwrap();
            let session = provider
                .parse_session(
                    &surface.join("brain/one/.system_generated/logs/transcript_full.jsonl"),
                )
                .await
                .unwrap();
            assert!(session.project_path.as_os_str().is_empty());
        }
    }

    #[tokio::test]
    async fn detached_transcripts_without_native_identity_are_rejected() {
        let temp = TempDir::new().unwrap();
        let provider = AntigravityProvider::with_data_dir(temp.path().join("unused"));
        for relative in [
            "upload/one/transcript_full.jsonl",
            "upload/two/transcript_full.jsonl",
            "other/session/.system_generated/logs/transcript_full.jsonl",
            "brain/session/.system_generated/logs/renamed.jsonl",
        ] {
            let transcript = temp.path().join(relative);
            fs::create_dir_all(transcript.parent().unwrap())
                .await
                .unwrap();
            fs::write(
                &transcript,
                r#"{"type":"USER_INPUT","source":"USER_EXPLICIT","content":"request"}"#,
            )
            .await
            .unwrap();
            let error = provider.parse_session(&transcript).await.unwrap_err();
            assert!(error.to_string().contains("must retain brain/<session-id>"));
        }
    }

    #[test]
    fn extracts_native_user_requests_without_trimming_or_requiring_done_status() {
        let messages = serde_json::from_str::<AntigravityEvent>(
            r#"{"type":"USER_INPUT","source":"USER_EXPLICIT","status":"RUNNING","content":"context<USER_REQUEST> first  </USER_REQUEST>context<USER_REQUEST>second\n</USER_REQUEST>context"}"#,
        ).unwrap().into_chat_messages();
        assert_eq!(messages[0].content, " first  \n\nsecond\n");
        assert_eq!(user_request_text("plain  ".to_string()), "plain  ");
    }

    #[test]
    fn parses_user_and_model_events_only() {
        let user = serde_json::from_str::<AntigravityEvent>(
            r#"{"type":"USER_INPUT","source":"USER_EXPLICIT","status":"DONE","created_at":"2026-05-23T01:02:03Z","content":"hello","step_index":1}"#,
        )
        .unwrap()
        .into_chat_messages();
        let user = &user[0];
        assert_eq!(user.role, MessageRole::User);
        assert_eq!(user.content, "hello");

        let model = serde_json::from_str::<AntigravityEvent>(
            r#"{"type":"PLANNER_RESPONSE","source":"MODEL","status":"DONE","created_at":"2026-05-23T01:02:04Z","content":"hi","thinking":"plan","tool_calls":[{"name":"view_file","arguments":{"path":"src/main.rs"},"provider_extension":{"nested":true}}],"step_index":2}"#,
        )
        .unwrap()
        .into_chat_messages();
        let model_message = &model[0];
        assert_eq!(
            model_message.role,
            MessageRole::Assistant(AssistantOutput::Message)
        );
        assert_eq!(model_message.metadata.thoughts, vec!["plan".to_string()]);
        assert_eq!(model[1].role, MessageRole::Assistant(AssistantOutput::Tool));
        assert_eq!(
            serde_json::from_str::<Value>(&model[1].content).unwrap(),
            serde_json::json!({
                "name": "view_file",
                "arguments": {"path": "src/main.rs"},
                "provider_extension": {"nested": true}
            })
        );

        let system = serde_json::from_str::<AntigravityEvent>(
            r#"{"type":"EPHEMERAL_MESSAGE","source":"SYSTEM","status":"DONE","created_at":"2026-05-23T01:02:05Z","content":"ignored"}"#,
        )
        .unwrap()
        .into_chat_messages();
        assert!(system.is_empty());
    }

    #[tokio::test]
    async fn finds_transcripts_for_project_from_history_and_cache() {
        let temp_dir = TempDir::new().unwrap();
        let data_dir = temp_dir.path();
        let project_path = Path::new("/home/cody/project");
        let provider = AntigravityProvider::with_data_dir(data_dir.to_path_buf());

        tokio::fs::create_dir_all(data_dir.join("cache"))
            .await
            .unwrap();
        tokio::fs::create_dir_all(
            data_dir
                .join("brain")
                .join("from-history")
                .join(".system_generated")
                .join("logs"),
        )
        .await
        .unwrap();
        tokio::fs::create_dir_all(
            data_dir
                .join("brain")
                .join("from-cache")
                .join(".system_generated")
                .join("logs"),
        )
        .await
        .unwrap();

        tokio::fs::write(
            data_dir.join("history.jsonl"),
            r#"{"workspace":"/home/cody/project","conversationId":"from-history","timestamp":1,"display":"x"}"#,
        )
        .await
        .unwrap();
        tokio::fs::write(
            data_dir.join("cache").join("last_conversations.json"),
            r#"{"/home/cody/project":"from-cache"}"#,
        )
        .await
        .unwrap();
        tokio::fs::write(
            data_dir
                .join("brain")
                .join("from-history")
                .join(".system_generated")
                .join("logs")
                .join("transcript.jsonl"),
            "",
        )
        .await
        .unwrap();
        tokio::fs::write(
            data_dir
                .join("brain")
                .join("from-cache")
                .join(".system_generated")
                .join("logs")
                .join("transcript_full.jsonl"),
            "",
        )
        .await
        .unwrap();

        let sessions = provider.get_all_sessions(project_path).await.unwrap();
        assert_eq!(sessions.len(), 2);
        assert!(sessions
            .iter()
            .any(|path| path.ends_with("transcript.jsonl")));
        assert!(sessions
            .iter()
            .any(|path| path.ends_with("transcript_full.jsonl")));
    }

    #[tokio::test]
    async fn skips_child_subagent_conversations_recorded_in_metadata_db() {
        let temp_dir = TempDir::new().unwrap();
        let data_dir = temp_dir.path();
        let create_transcript = |id: &str| {
            let logs = data_dir
                .join("brain")
                .join(id)
                .join(".system_generated/logs");
            std::fs::create_dir_all(&logs).unwrap();
            let path = logs.join("transcript_full.jsonl");
            std::fs::write(
                &path,
                r#"{"type":"USER_INPUT","source":"USER_EXPLICIT","content":"hello"}"#,
            )
            .unwrap();
            path
        };

        let top_level = create_transcript("top-level");
        let child_by_parent = create_transcript("child-by-parent");
        let child_by_depth = create_transcript("child-by-depth");
        let child_by_flag = create_transcript("child-by-flag");
        let child_by_spawner = create_transcript("child-by-spawner");
        let child_in_parents_table = create_transcript("child-in-parents-table");

        let db_path = data_dir.join("conversation_summaries.db");
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE conversation_summaries (
                conversation_id TEXT PRIMARY KEY,
                parent_conversation_id TEXT NOT NULL DEFAULT '',
                nesting_depth INTEGER NOT NULL DEFAULT 0,
                non_top_level NUMERIC NOT NULL DEFAULT 0,
                spawner_conversation_id TEXT NOT NULL DEFAULT ''
            );
            CREATE TABLE conversation_parents (
                conversation_id TEXT PRIMARY KEY,
                parent_id TEXT NOT NULL
            ) WITHOUT ROWID;
            INSERT INTO conversation_summaries VALUES ('top-level', '', 0, 0, '');
            INSERT INTO conversation_summaries VALUES ('child-by-parent', 'top-level', 0, 0, '');
            INSERT INTO conversation_summaries VALUES ('child-by-depth', '', 1, 0, '');
            INSERT INTO conversation_summaries VALUES ('child-by-flag', '', 0, 1, '');
            INSERT INTO conversation_summaries VALUES ('child-by-spawner', '', 0, 0, 'top-level');
            INSERT INTO conversation_parents VALUES ('child-in-parents-table', 'top-level');",
        )
        .unwrap();
        drop(conn);

        let before = std::fs::read(&db_path).unwrap();
        let provider = AntigravityProvider::with_data_dir(data_dir.to_path_buf());
        let discovered = provider.get_all_local_sessions().await.unwrap();
        assert_eq!(discovered, vec![top_level.clone()]);

        let selected = provider
            .select_source_paths(vec![
                top_level.clone(),
                child_by_parent,
                child_by_depth,
                child_by_flag,
                child_by_spawner,
                child_in_parents_table,
            ])
            .await
            .unwrap();
        assert_eq!(selected, vec![top_level]);
        assert_eq!(std::fs::read(&db_path).unwrap(), before);
    }

    #[tokio::test]
    async fn unreadable_metadata_db_does_not_block_discovery() {
        let temp_dir = TempDir::new().unwrap();
        let data_dir = temp_dir.path();
        let logs = data_dir.join("brain/top-level/.system_generated/logs");
        fs::create_dir_all(&logs).await.unwrap();
        let transcript = logs.join("transcript_full.jsonl");
        fs::write(
            &transcript,
            r#"{"type":"USER_INPUT","source":"USER_EXPLICIT","content":"hello"}"#,
        )
        .await
        .unwrap();
        fs::write(data_dir.join("conversation_summaries.db"), "not sqlite")
            .await
            .unwrap();

        let provider = AntigravityProvider::with_data_dir(data_dir.to_path_buf());
        assert_eq!(
            provider.get_all_local_sessions().await.unwrap(),
            vec![transcript]
        );
    }

    #[tokio::test]
    async fn reads_project_path_from_conversation_summaries_workspace_uris() {
        let temp_dir = TempDir::new().unwrap();
        let data_dir = temp_dir.path();
        let make_transcript = |id: &str| {
            let logs = data_dir
                .join("brain")
                .join(id)
                .join(".system_generated/logs");
            std::fs::create_dir_all(&logs).unwrap();
            let path = logs.join("transcript_full.jsonl");
            std::fs::write(
                &path,
                r#"{"type":"USER_INPUT","source":"USER_EXPLICIT","content":"hello"}"#,
            )
            .unwrap();
            path
        };

        let unix_tx = make_transcript("unix-ws");
        let encoded_tx = make_transcript("encoded-ws");
        let empty_tx = make_transcript("empty-ws");

        let db_path = data_dir.join("conversation_summaries.db");
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE conversation_summaries (
                conversation_id TEXT PRIMARY KEY,
                workspace_uris TEXT
            );
            INSERT INTO conversation_summaries VALUES ('unix-ws', '[\"file:///Users/cody/Desktop/code/app\"]');
            INSERT INTO conversation_summaries VALUES ('encoded-ws', '[\"file:///Users/cody/My%20Code/%E9%A1%B9%E7%9B%AE\"]');
            INSERT INTO conversation_summaries VALUES ('empty-ws', '[]');",
        )
        .unwrap();
        drop(conn);

        let before = std::fs::read(&db_path).unwrap();
        let provider = AntigravityProvider::with_data_dir(data_dir.to_path_buf());

        let unix_session = provider.parse_session(&unix_tx).await.unwrap();
        assert_eq!(
            unix_session.project_path,
            PathBuf::from("/Users/cody/Desktop/code/app")
        );

        let encoded_session = provider.parse_session(&encoded_tx).await.unwrap();
        assert_eq!(
            encoded_session.project_path,
            PathBuf::from("/Users/cody/My Code/项目")
        );

        let empty_session = provider.parse_session(&empty_tx).await.unwrap();
        assert!(empty_session.project_path.as_os_str().is_empty());

        // Metadata DB must never be modified.
        assert_eq!(std::fs::read(&db_path).unwrap(), before);
    }

    #[test]
    fn workspace_uri_parsing_handles_file_uris_windows_and_ignores_remote() {
        assert_eq!(
            parse_workspace_uris(r#"["file:///Users/cody/.raft/agents/123"]"#),
            Some(PathBuf::from("/Users/cody/.raft/agents/123"))
        );
        assert_eq!(
            parse_workspace_uris(r#"["file://localhost/tmp/demo%20dir"]"#),
            Some(PathBuf::from("/tmp/demo dir"))
        );
        assert_eq!(
            parse_workspace_uris(r#"["file:///C%3A/Users/cody/repo"]"#),
            Some(PathBuf::from("C:/Users/cody/repo"))
        );
        assert_eq!(
            parse_workspace_uris(r#"["vscode-remote://ssh-remote+box/home/cody/repo"]"#),
            None
        );
        assert_eq!(parse_workspace_uris("[]"), None);
    }

    #[tokio::test]
    async fn resolves_workspace_from_raw_summary_proto_and_conversations_fts_and_finds_session_directly(
    ) {
        let temp_dir = TempDir::new().unwrap();
        let data_dir = temp_dir.path();
        let make_transcript = |id: &str| {
            let logs = data_dir
                .join("brain")
                .join(id)
                .join(".system_generated/logs");
            std::fs::create_dir_all(&logs).unwrap();
            let path = logs.join("transcript_full.jsonl");
            std::fs::write(
                &path,
                concat!(
                    r#"{"type":"METADATA_ONLY"}"#,
                    "\n",
                    r#"{"type":"USER_INPUT","source":"USER_EXPLICIT","content":"hi"}"#,
                    "\n",
                    r#"{"type":"PLANNER_RESPONSE","source":"MODEL","model":"gemini-4-neon-xhigh","input_tokens":1200,"output_tokens":340,"cache_read_tokens":500,"content":"hello","thinking":"   ","tool_calls":[{"id":"c1","name":"read_file","arguments":{}}]}"#,
                    "\n"
                ),
            )
            .unwrap();
            path
        };

        let proto_tx = make_transcript("from-proto");
        let fts_tx = make_transcript("from-fts");

        // Build CascadeTrajectorySummary field 9 -> nested message field 1 = "file:///Users/cody/proto-repo"
        let uri_bytes = b"file:///Users/cody/proto-repo";
        let mut ws_msg = vec![(1 << 3) | 2, uri_bytes.len() as u8];
        ws_msg.extend_from_slice(uri_bytes);
        let mut raw_summary = vec![(9 << 3) | 2, ws_msg.len() as u8];
        raw_summary.extend_from_slice(&ws_msg);

        let db_path = data_dir.join("conversation_summaries.db");
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE conversation_summaries (
                conversation_id TEXT PRIMARY KEY,
                workspace_uris TEXT,
                raw_summary BLOB
            );
            CREATE TABLE conversations_fts (
                conversation_id TEXT,
                chunk_index INTEGER,
                workspace TEXT
            );",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO conversation_summaries VALUES ('from-proto', '[]', ?1)",
            [raw_summary],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO conversations_fts VALUES ('from-fts', -1, 'file:///Users/cody/fts-repo')",
            [],
        )
        .unwrap();
        drop(conn);

        let provider = AntigravityProvider::with_data_dir(data_dir.to_path_buf());
        assert_eq!(
            provider
                .find_session(Path::new("/unused"), "from-proto")
                .await
                .unwrap(),
            Some(proto_tx.clone())
        );

        let proto_session = provider.parse_session(&proto_tx).await.unwrap();
        assert_eq!(
            proto_session.project_path,
            PathBuf::from("/Users/cody/proto-repo")
        );
        assert_eq!(proto_session.messages.len(), 3);
        // Blank thinking must not emit empty thought entries.
        assert!(proto_session.messages[1].metadata.thoughts.is_empty());
        assert_eq!(
            proto_session.messages[1].metadata.model.as_deref(),
            Some("gemini-4-neon-xhigh")
        );
        assert_eq!(
            proto_session.messages[1].metadata.tokens,
            Some(TokenUsage {
                input: 1200,
                output: 340,
                cached: 500,
            })
        );
        // Tool call inherits model without duplicating step tokens.
        assert_eq!(
            proto_session.messages[2].metadata.model.as_deref(),
            Some("gemini-4-neon-xhigh")
        );
        assert!(proto_session.messages[2].metadata.tokens.is_none());

        let fts_session = provider.parse_session(&fts_tx).await.unwrap();
        assert_eq!(
            fts_session.project_path,
            PathBuf::from("/Users/cody/fts-repo")
        );
    }

    #[tokio::test]
    async fn pairs_generic_tool_results_and_error_states_in_json_and_markdown() {
        let temp_dir = TempDir::new().unwrap();
        let data_dir = temp_dir.path();
        let logs = data_dir.join("brain/tools-session/.system_generated/logs");
        std::fs::create_dir_all(&logs).unwrap();
        let transcript = logs.join("transcript_full.jsonl");
        let events = [
            serde_json::json!({
                "type": "USER_INPUT",
                "source": "USER_EXPLICIT",
                "created_at": "2026-12-20T01:00:00Z",
                "content": "run checks"
            }),
            // Parallel batch: run_command (exit 0) + read_file (ERROR)
            serde_json::json!({
                "type": "PLANNER_RESPONSE",
                "source": "MODEL",
                "created_at": "2026-12-20T01:00:01Z",
                "model": "gemini-4",
                "tool_calls": [
                    {"name": "run_command", "args": {"CommandLine": "echo ok"}},
                    {"name": "read_file", "args": {"Path": "missing.rs"}}
                ]
            }),
            serde_json::json!({
                "type": "GENERIC",
                "source": "MODEL",
                "status": "DONE",
                "exit_code": 0,
                "created_at": "2026-12-20T01:00:02Z",
                "content": "Command exited with code 0.\nok"
            }),
            serde_json::json!({
                "type": "GENERIC",
                "source": "MODEL",
                "status": "ERROR",
                "error": "file does not exist",
                "created_at": "2026-12-20T01:00:03Z",
                "content": "Encountered error in step execution: file does not exist"
            }),
            // DONE with non-zero exit_code + RUNNING + CANCELED + INVALID (empty content -> error fallback)
            serde_json::json!({
                "type": "PLANNER_RESPONSE",
                "source": "MODEL",
                "created_at": "2026-12-20T01:00:04Z",
                "model": "gemini-4",
                "tool_calls": [
                    {"name": "run_command", "args": {"CommandLine": "false"}},
                    {"name": "run_command", "args": {"CommandLine": "sleep 60"}},
                    {"name": "run_command", "args": {"CommandLine": "canceled"}},
                    {"name": "bad_tool", "args": {}}
                ]
            }),
            serde_json::json!({
                "type": "GENERIC",
                "source": "MODEL",
                "status": "DONE",
                "exit_code": 1,
                "created_at": "2026-12-20T01:00:05Z",
                "content": "Command exited with code 1."
            }),
            serde_json::json!({
                "type": "GENERIC",
                "source": "MODEL",
                "status": "RUNNING",
                "created_at": "2026-12-20T01:00:06Z",
                "content": "Tool is running as a background task with task id: t-1"
            }),
            serde_json::json!({
                "type": "GENERIC",
                "source": "MODEL",
                "status": "CANCELED",
                "created_at": "2026-12-20T01:00:07Z",
                "content": "Step was canceled"
            }),
            serde_json::json!({
                "type": "GENERIC",
                "source": "MODEL",
                "status": "INVALID",
                "error": "unknown tool: bad_tool",
                "created_at": "2026-12-20T01:00:08Z",
                "content": "  \n"
            }),
            // ERROR_MESSAGE clears pending_tools even when a stray GENERIC follows directly
            // without an intervening PLANNER_RESPONSE.
            serde_json::json!({
                "type": "PLANNER_RESPONSE",
                "source": "MODEL",
                "created_at": "2026-12-20T01:00:09Z",
                "tool_calls": [{"name": "interrupted_call", "args": {}}]
            }),
            serde_json::json!({
                "type": "ERROR_MESSAGE",
                "source": "SYSTEM",
                "created_at": "2026-12-20T01:00:10Z",
                "content": "retry"
            }),
            serde_json::json!({
                "type": "GENERIC",
                "source": "MODEL",
                "status": "DONE",
                "created_at": "2026-12-20T01:00:10Z",
                "content": "orphan output"
            }),
            // Edge cases: native id preserved, error: false is not an error, RUNNING with
            // empty content + proto3 exit_code: 0 keeps result/is_error null with status: "running",
            // content-less DONE avoids leaking synthetic wrapper keys into Markdown, and
            // DONE with explicit empty content preserves result: "".
            serde_json::json!({
                "type": "PLANNER_RESPONSE",
                "source": "MODEL",
                "created_at": "2026-12-20T01:00:11Z",
                "content": "Final check",
                "tool_calls": [
                    {"id": "native-1", "name": "final_tool", "args": {"k": 1}},
                    {"name": "bg_noop", "args": {}},
                    {"name": "done_no_content", "args": {}},
                    {"name": "done_empty_content", "args": {}}
                ]
            }),
            serde_json::json!({
                "type": "GENERIC",
                "source": "MODEL",
                "status": "DONE",
                "error": false,
                "exit_code": 0,
                "created_at": "2026-12-20T01:00:12Z",
                "content": "final result"
            }),
            serde_json::json!({
                "type": "GENERIC",
                "source": "MODEL",
                "status": "RUNNING",
                "exit_code": 0,
                "created_at": "2026-12-20T01:00:13Z",
                "content": ""
            }),
            serde_json::json!({
                "type": "GENERIC",
                "source": "MODEL",
                "status": "DONE",
                "created_at": "2026-12-20T01:00:14Z"
            }),
            serde_json::json!({
                "type": "GENERIC",
                "source": "MODEL",
                "status": "DONE",
                "exit_code": 0,
                "created_at": "2026-12-20T01:00:14Z",
                "content": ""
            }),
        ];
        std::fs::write(
            &transcript,
            events
                .iter()
                .map(Value::to_string)
                .collect::<Vec<_>>()
                .join("\n"),
        )
        .unwrap();

        let provider = AntigravityProvider::with_data_dir(data_dir.to_path_buf());
        let session = provider.parse_session(&transcript).await.unwrap();

        // JSON with --include-tool-calls pairs every GENERIC with its corresponding tool call
        // without fabricating tool_call_id.
        let json_doc: Value =
            serde_json::from_str(&crate::exporter::json::generate(&session, true).unwrap())
                .unwrap();
        let parts = json_doc["turns"][1]["parts"].as_array().unwrap();
        let tools: Vec<&Value> = parts.iter().filter(|p| p["kind"] == "tool").collect();
        assert_eq!(tools.len(), 12);

        assert_eq!(tools[0]["tool_name"], "run_command");
        assert_eq!(tools[0]["result"], "Command exited with code 0.\nok");
        assert_eq!(tools[0]["is_error"], false);
        assert!(tools[0].get("status").is_none());
        assert_eq!(tools[0]["tool_call_id"], Value::Null);

        assert_eq!(tools[1]["tool_name"], "read_file");
        assert_eq!(
            tools[1]["result"],
            "Encountered error in step execution: file does not exist"
        );
        assert_eq!(tools[1]["is_error"], true);
        assert!(tools[1].get("status").is_none());
        assert_eq!(tools[1]["tool_call_id"], Value::Null);

        assert_eq!(tools[2]["tool_name"], "run_command");
        assert_eq!(tools[2]["result"], "Command exited with code 1.");
        assert_eq!(tools[2]["is_error"], true);
        assert!(tools[2].get("status").is_none());

        assert_eq!(tools[3]["tool_name"], "run_command");
        assert_eq!(
            tools[3]["result"],
            "Tool is running as a background task with task id: t-1"
        );
        assert_eq!(tools[3]["is_error"], Value::Null);
        assert_eq!(tools[3]["status"], "running");

        assert_eq!(tools[4]["tool_name"], "run_command");
        assert_eq!(tools[4]["result"], "Step was canceled");
        assert_eq!(tools[4]["is_error"], true);

        assert_eq!(tools[5]["tool_name"], "bad_tool");
        assert_eq!(tools[5]["result"], "unknown tool: bad_tool");
        assert_eq!(tools[5]["is_error"], true);

        assert_eq!(tools[6]["tool_name"], "interrupted_call");
        assert_eq!(tools[6]["result"], Value::Null);
        assert_eq!(tools[6]["is_error"], Value::Null);
        assert!(tools[6].get("status").is_none());

        // Orphan GENERIC after ERROR_MESSAGE stands alone without stealing interrupted_call.
        assert_eq!(tools[7]["tool_name"], Value::Null);
        assert_eq!(tools[7]["result"], "orphan output");
        assert_eq!(tools[7]["is_error"], false);

        assert_eq!(tools[8]["tool_name"], "final_tool");
        assert_eq!(tools[8]["result"], "final result");
        assert_eq!(tools[8]["is_error"], false);
        assert_eq!(tools[8]["tool_call_id"], "native-1");

        // RUNNING with empty content & proto3 exit_code: 0 keeps result/is_error null while
        // preserving status: "running" (never fabricating result: "" or is_error: false).
        assert_eq!(tools[9]["tool_name"], "bg_noop");
        assert_eq!(tools[9]["result"], Value::Null);
        assert_eq!(tools[9]["is_error"], Value::Null);
        assert_eq!(tools[9]["status"], "running");

        // Content-less DONE keeps result null and is_error false without leaking tool_result wrapper.
        assert_eq!(tools[10]["tool_name"], "done_no_content");
        assert_eq!(tools[10]["result"], Value::Null);
        assert_eq!(tools[10]["is_error"], false);

        // Terminal DONE with explicit empty content preserves result: "".
        assert_eq!(tools[11]["tool_name"], "done_empty_content");
        assert_eq!(tools[11]["result"], "");
        assert_eq!(tools[11]["is_error"], false);
        assert!(tools[11].get("status").is_none());

        // Markdown with --include-tool-calls groups each call + result into one Tool section.
        let md_with_tools = crate::exporter::markdown::generate(&session, true);
        assert_eq!(md_with_tools.matches("### 🛠️ Tool").count(), 12);
        assert!(md_with_tools.contains("Command exited with code 0.\nok"));
        assert!(md_with_tools.contains("\"is_error\": true"));
        assert!(md_with_tools.contains("final result"));
        assert!(!md_with_tools.contains("\"type\": \"tool_result\""));

        // Default export (include_tool_calls = false) omits both calls and GENERIC results.
        let json_no_tools: Value =
            serde_json::from_str(&crate::exporter::json::generate(&session, false).unwrap())
                .unwrap();
        assert_eq!(json_no_tools["message_count"], 2);
        assert_eq!(
            json_no_tools["turns"][1]["parts"].as_array().unwrap().len(),
            1
        );
        assert_eq!(
            json_no_tools["turns"][1]["parts"][0]["content"],
            "Final check"
        );
        assert_eq!(json_doc["updated_at"], "2026-12-20T01:00:14+00:00");
        assert_eq!(json_no_tools["updated_at"], "2026-12-20T01:00:14+00:00");
        let md_no_tools = crate::exporter::markdown::generate(&session, false);
        assert!(!md_no_tools.contains("### 🛠️ Tool"));
        assert!(!md_no_tools.contains("final result"));
    }
}
