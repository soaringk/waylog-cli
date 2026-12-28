use super::jsonl::JsonlReader;
use crate::error::{Result, WaylogError};
use crate::providers::base::*;
use crate::utils::path;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde::Deserialize;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;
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
        while let Some(event) = records.next::<AntigravityEvent>().await? {
            for message in event.into_chat_messages() {
                messages.push(message);
            }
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
                        && !paths.contains(&path.with_file_name("transcript_full.jsonl")));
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
        let connection = Connection::open_with_flags(
            db_path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        connection.busy_timeout(Duration::from_secs(5))?;

        let mut subagents = HashSet::new();
        let has_table = |name: &str| -> std::result::Result<bool, rusqlite::Error> {
            connection.query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
                [name],
                |row| row.get(0),
            )
        };

        if has_table("conversation_summaries")? {
            let mut columns_query =
                connection.prepare("PRAGMA table_info(conversation_summaries)")?;
            let columns: HashSet<String> = columns_query
                .query_map([], |row| row.get::<_, String>(1))?
                .collect::<std::result::Result<_, _>>()?;

            let mut predicates = Vec::new();
            if columns.contains("parent_conversation_id") {
                predicates
                    .push("(parent_conversation_id IS NOT NULL AND parent_conversation_id != '')");
            }
            if columns.contains("nesting_depth") {
                predicates.push("(nesting_depth > 0)");
            }
            if columns.contains("non_top_level") {
                predicates.push("(non_top_level != 0)");
            }
            if columns.contains("spawner_conversation_id") {
                predicates.push(
                    "(spawner_conversation_id IS NOT NULL AND spawner_conversation_id != '')",
                );
            }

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

        if has_table("conversation_parents")? {
            let mut columns_query =
                connection.prepare("PRAGMA table_info(conversation_parents)")?;
            let columns: HashSet<String> = columns_query
                .query_map([], |row| row.get::<_, String>(1))?
                .collect::<std::result::Result<_, _>>()?;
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
        let connection = Connection::open_with_flags(
            db_path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        connection.busy_timeout(Duration::from_secs(5))?;

        let has_table: bool = connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='conversation_summaries')",
            [],
            |row| row.get(0),
        )?;
        if !has_table {
            return Ok(None);
        }

        let mut columns_query = connection.prepare("PRAGMA table_info(conversation_summaries)")?;
        let columns: HashSet<String> = columns_query
            .query_map([], |row| row.get::<_, String>(1))?
            .collect::<std::result::Result<_, _>>()?;
        if !columns.contains("conversation_id") || !columns.contains("workspace_uris") {
            return Ok(None);
        }

        let raw_uris: Option<String> = connection
            .query_row(
                "SELECT workspace_uris FROM conversation_summaries WHERE conversation_id = ?1 LIMIT 1",
                [conversation_id],
                |row| row.get(0),
            )
            .optional()?
            .flatten();

        Ok(raw_uris.as_deref().and_then(parse_workspace_uris))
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

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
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
    let mut remaining = content.as_str();
    let mut requests = Vec::new();
    while let Some((_, rest)) = remaining.split_once("<USER_REQUEST>") {
        let Some((request, tail)) = rest.split_once("</USER_REQUEST>") else {
            break;
        };
        requests.push(request);
        remaining = tail;
    }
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

#[derive(Debug, Deserialize)]
struct AntigravityEvent {
    #[serde(rename = "type")]
    event_type: String,
    source: String,
    created_at: Option<String>,
    content: Option<String>,
    thinking: Option<String>,
    tool_calls: Option<Vec<Value>>,
}

impl AntigravityEvent {
    fn into_chat_messages(self) -> Vec<ChatMessage> {
        let role = match (self.event_type.as_str(), self.source.as_str()) {
            ("USER_INPUT", "USER_EXPLICIT") => MessageRole::User,
            ("PLANNER_RESPONSE", "MODEL") => MessageRole::Assistant(AssistantOutput::Message),
            _ => return Vec::new(),
        };

        let content = self.content.unwrap_or_default();
        let content = if role == MessageRole::User {
            user_request_text(content)
        } else {
            content
        };
        let timestamp = self
            .created_at
            .as_deref()
            .and_then(|value| DateTime::parse_from_rfc3339(value).ok())
            .map(|value| value.with_timezone(&Utc));

        let tool_calls = self.tool_calls.unwrap_or_default();
        let tool_names = tool_calls
            .iter()
            .filter_map(|call| call.get("name").and_then(Value::as_str))
            .map(str::to_string)
            .collect();
        let mut messages = Vec::new();
        if !content.trim().is_empty() {
            messages.push(ChatMessage {
                timestamp,
                role,
                content,
                metadata: MessageMetadata {
                    tool_calls: tool_names,
                    thoughts: self.thinking.clone().into_iter().collect(),
                    ..Default::default()
                },
            });
        }
        if messages.is_empty() {
            if let Some(thinking) = self.thinking.filter(|text| !text.is_empty()) {
                messages.push(ChatMessage::reasoning(timestamp, thinking));
            }
        }
        messages.extend(
            tool_calls
                .into_iter()
                .map(|call| ChatMessage::tool(timestamp, call)),
        );
        messages
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
}
