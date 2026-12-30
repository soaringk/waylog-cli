use super::sqlite;
use crate::error::{Result, WaylogError};
use crate::providers::base::*;
use crate::utils::path;
use async_trait::async_trait;
use rusqlite::OptionalExtension;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

pub struct CursorProvider {
    include_subagents: bool,
}

impl CursorProvider {
    pub fn new() -> Self {
        Self {
            include_subagents: false,
        }
    }

    pub fn with_include_subagents(mut self, include_subagents: bool) -> Self {
        self.include_subagents = include_subagents;
        self
    }

    fn database_path(&self) -> Result<PathBuf> {
        #[cfg(target_os = "macos")]
        let directory = path::home_dir()?.join("Library/Application Support");
        #[cfg(target_os = "windows")]
        let directory = std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .unwrap_or(path::home_dir()?.join("AppData/Roaming"));
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        let directory = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .unwrap_or(path::home_dir()?.join(".config"));
        Ok(directory.join("Cursor/User/globalStorage/state.vscdb"))
    }
}

fn database_error(error: rusqlite::Error) -> WaylogError {
    WaylogError::Internal(format!("Cursor database: {error}"))
}

fn is_subagent_composer(
    connection: &rusqlite::Connection,
    session_id: &str,
) -> std::result::Result<bool, rusqlite::Error> {
    if sqlite::table_exists(connection, "composerHeaders")? {
        let columns = sqlite::table_columns(connection, "composerHeaders")?;
        let is_subagent = if columns.contains("isSubagent") {
            "isSubagent"
        } else {
            "0"
        };
        if let Some((raw, subagent)) = connection
            .query_row(
                &format!(
                    "SELECT CAST(value AS TEXT), {is_subagent} FROM composerHeaders WHERE composerId = ?1"
                ),
                [session_id],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, bool>(1)?)),
            )
            .optional()?
        {
            if subagent
                || serde_json::from_str::<Value>(&raw)
                    .ok()
                    .and_then(|v| v.get("isSubagent").and_then(Value::as_bool))
                    == Some(true)
            {
                return Ok(true);
            }
        }
    }
    let state_key = format!("composerData:{session_id}");
    if let Some(raw) = connection
        .query_row(
            "SELECT CAST(value AS TEXT) FROM cursorDiskKV WHERE key = ?1",
            [&state_key],
            |row| row.get::<_, String>(0),
        )
        .optional()?
    {
        if serde_json::from_str::<Value>(&raw)
            .ok()
            .and_then(|v| v.get("isSubagent").and_then(Value::as_bool))
            == Some(true)
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn lexical_text(value: &Value) -> String {
    match value.get("type").and_then(Value::as_str) {
        Some("text") => value
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .into(),
        Some("linebreak") => "\n".into(),
        _ => value
            .get("children")
            .and_then(Value::as_array)
            .map(|children| children.iter().map(lexical_text).collect())
            .unwrap_or_default(),
    }
}

fn bubble_text(bubble: &Value) -> Result<String> {
    if let Some(text) = bubble
        .get("text")
        .and_then(Value::as_str)
        .filter(|text| !text.trim().is_empty())
    {
        return Ok(text.into());
    }
    if let Some(rich) = bubble
        .get("richText")
        .and_then(Value::as_str)
        .filter(|text| !text.trim().is_empty())
    {
        let rich: Value = serde_json::from_str(rich)?;
        return Ok(lexical_text(rich.get("root").unwrap_or(&rich)));
    }
    Ok(String::new())
}

fn extract_header_bubble_ids(value: &Value) -> Vec<String> {
    let items = value
        .as_array()
        .or_else(|| value.get("headers").and_then(Value::as_array))
        .or_else(|| {
            value
                .get("fullConversationHeadersOnly")
                .and_then(Value::as_array)
        });
    items
        .into_iter()
        .flatten()
        .filter_map(|item| {
            item.get("bubbleId")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
                .map(str::to_string)
        })
        .collect()
}

#[async_trait]
impl Provider for CursorProvider {
    fn name(&self) -> &str {
        "cursor"
    }

    fn is_project_scoped(&self) -> bool {
        false
    }

    fn has_history(&self) -> bool {
        self.database_path().is_ok_and(|file| file.is_file())
    }

    async fn find_session(&self, _: &Path, session_id: &str) -> Result<Option<PathBuf>> {
        let file = self.database_path()?;
        if !file.is_file() {
            return Ok(None);
        }
        let connection = sqlite::open_readonly(&file).map_err(database_error)?;
        if !sqlite::table_exists(&connection, "cursorDiskKV").map_err(database_error)? {
            return Ok(None);
        }
        let bubble_start = format!("bubbleId:{session_id}:");
        let bubble_end = format!("bubbleId:{session_id};");
        let state_key = format!("composerData:{session_id}");
        let mut found: bool = connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM cursorDiskKV WHERE (key >= ?1 AND key < ?2) OR key = ?3)",
                [&bubble_start, &bubble_end, &state_key],
                |row| row.get(0),
            )
            .map_err(database_error)?;
        if !found && sqlite::table_exists(&connection, "composerHeaders").map_err(database_error)? {
            found = connection
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM composerHeaders WHERE composerId = ?1)",
                    [session_id],
                    |row| row.get(0),
                )
                .map_err(database_error)?;
        }
        if !found {
            return Ok(None);
        }
        if !self.include_subagents
            && is_subagent_composer(&connection, session_id).map_err(database_error)?
        {
            return Ok(None);
        }
        Ok(Some(file))
    }

    async fn get_all_sessions(&self, _: &Path) -> Result<Vec<PathBuf>> {
        let file = self.database_path()?;
        Ok(if file.is_file() {
            vec![file]
        } else {
            Vec::new()
        })
    }

    async fn get_all_local_sessions(&self) -> Result<Vec<PathBuf>> {
        self.get_all_sessions(Path::new("")).await
    }

    async fn select_source_paths(&self, paths: Vec<PathBuf>) -> Result<Vec<PathBuf>> {
        Ok(paths
            .into_iter()
            .filter(|path| {
                matches!(
                    path.extension().and_then(|extension| extension.to_str()),
                    Some("vscdb" | "db" | "sqlite" | "sqlite3")
                )
            })
            .collect())
    }

    async fn parse_session(&self, file: &Path) -> Result<ChatSession> {
        let mut sessions = self.parse_sessions(file, None).await?;
        if sessions.len() != 1 {
            return Err(WaylogError::PathError("Cursor database requires batch import when it contains zero or multiple conversations".into()));
        }
        sessions.remove(0)
    }

    async fn parse_sessions(
        &self,
        file: &Path,
        session_id: Option<&str>,
    ) -> Result<Vec<Result<ChatSession>>> {
        let connection = sqlite::open_readonly(file).map_err(database_error)?;
        // One snapshot keeps headers and bubbles consistent while Cursor is writing.
        connection.execute_batch("BEGIN").map_err(database_error)?;

        if !sqlite::table_exists(&connection, "cursorDiskKV").map_err(database_error)? {
            return Ok(Vec::new());
        }

        let mut headers = BTreeMap::new();
        if sqlite::table_exists(&connection, "composerHeaders").map_err(database_error)? {
            let columns =
                sqlite::table_columns(&connection, "composerHeaders").map_err(database_error)?;
            let is_subagent = if columns.contains("isSubagent") {
                "isSubagent"
            } else {
                "0"
            };
            let created = if columns.contains("createdAt") {
                "createdAt"
            } else {
                "NULL"
            };
            let updated = if columns.contains("lastUpdatedAt") {
                "lastUpdatedAt"
            } else {
                "NULL"
            };
            let mut query = connection
                .prepare(&format!(
                    "SELECT composerId, CAST(value AS TEXT), {is_subagent}, {created}, {updated} \
                     FROM composerHeaders WHERE (?1 IS NULL OR composerId = ?1)"
                ))
                .map_err(database_error)?;
            let rows = query
                .query_map([session_id], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, bool>(2)?,
                        row.get::<_, Option<i64>>(3)?,
                        row.get::<_, Option<i64>>(4)?,
                    ))
                })
                .map_err(database_error)?;
            for row in rows {
                let (id, raw, subagent, created, updated) = row.map_err(database_error)?;
                headers.insert(id, (raw, subagent, created, updated));
            }
        }

        let mut states = BTreeMap::new();
        {
            let (sql, param) = match session_id {
                Some(selected) => (
                    "SELECT key, CAST(value AS TEXT) FROM cursorDiskKV WHERE key = ?1",
                    Some(format!("composerData:{selected}")),
                ),
                None => (
                    "SELECT key, CAST(value AS TEXT) FROM cursorDiskKV \
                     WHERE key >= 'composerData:' AND key < 'composerData;'",
                    None,
                ),
            };
            let mut state_query = connection.prepare(sql).map_err(database_error)?;
            let map_row =
                |row: &rusqlite::Row<'_>| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?));
            let state_rows = match param.as_deref() {
                Some(key) => state_query.query_map([key], map_row),
                None => state_query.query_map([], map_row),
            }
            .map_err(database_error)?;
            for row in state_rows {
                let (key, raw) = row.map_err(database_error)?;
                if let Some(id) = key.strip_prefix("composerData:") {
                    states.insert(id.to_string(), raw);
                }
            }
        }

        // Latest Cursor (_v: 18) pages conversation turn headers into
        // `composerConvHeaders:<composerId>:<chunkIndex>` instead of inlining them.
        let mut chunked_headers: BTreeMap<String, Vec<(Option<u64>, String, String)>> =
            BTreeMap::new();
        {
            let (prefix_start, prefix_end) = match session_id {
                Some(selected) => (
                    format!("composerConvHeaders:{selected}:"),
                    format!("composerConvHeaders:{selected};"),
                ),
                None => (
                    "composerConvHeaders:".to_string(),
                    "composerConvHeaders;".to_string(),
                ),
            };
            let mut chunk_query = connection
                .prepare(
                    "SELECT key, CAST(value AS TEXT) FROM cursorDiskKV \
                     WHERE key >= ?1 AND key < ?2 ORDER BY key",
                )
                .map_err(database_error)?;
            let chunk_rows = chunk_query
                .query_map([&prefix_start, &prefix_end], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })
                .map_err(database_error)?;
            for row in chunk_rows {
                let (key, raw) = row.map_err(database_error)?;
                let Some((id, chunk)) = key
                    .strip_prefix("composerConvHeaders:")
                    .and_then(|rest| rest.split_once(':'))
                else {
                    continue;
                };
                chunked_headers.entry(id.into()).or_default().push((
                    chunk.parse::<u64>().ok(),
                    chunk.to_string(),
                    raw,
                ));
            }
        }

        let mut conversations: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
        {
            let (prefix_start, prefix_end) = match session_id {
                Some(selected) => (
                    format!("bubbleId:{selected}:"),
                    format!("bubbleId:{selected};"),
                ),
                None => ("bubbleId:".to_string(), "bubbleId;".to_string()),
            };
            let mut query = connection
                .prepare(
                    "SELECT key, CAST(value AS TEXT) FROM cursorDiskKV \
                     WHERE key >= ?1 AND key < ?2 ORDER BY rowid",
                )
                .map_err(database_error)?;
            let rows = query
                .query_map([&prefix_start, &prefix_end], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })
                .map_err(database_error)?;
            for row in rows {
                let (key, raw) = row.map_err(database_error)?;
                let Some((id, bubble_id)) = key
                    .strip_prefix("bubbleId:")
                    .and_then(|key| key.split_once(':'))
                else {
                    continue;
                };
                conversations
                    .entry(id.into())
                    .or_default()
                    .push((bubble_id.into(), raw));
            }
        }

        let ids: BTreeSet<_> = conversations
            .keys()
            .chain(states.keys())
            .chain(headers.keys())
            .cloned()
            .collect();
        let mut sessions = Vec::new();
        for id in ids {
            let parsed = (|| -> Result<Option<ChatSession>> {
                let state = states
                    .get(&id)
                    .map(|raw| serde_json::from_str::<Value>(raw))
                    .transpose()?;
                let state = state.as_ref();
                let header = headers
                    .get(&id)
                    .map(|(raw, subagent, created, updated)| -> Result<_> {
                        let mut metadata: Value = serde_json::from_str(raw)?;
                        if let Some(object) = metadata.as_object_mut() {
                            if let Some(created) = created {
                                object.insert("createdAt".into(), Value::from(*created));
                            }
                            if let Some(updated) = updated {
                                object.insert("lastUpdatedAt".into(), Value::from(*updated));
                            }
                        }
                        Ok((metadata, *subagent))
                    })
                    .transpose()?;
                let header = header.as_ref();
                let is_subagent = state.is_some_and(|state| {
                    state.get("isSubagent").and_then(Value::as_bool) == Some(true)
                }) || header.is_some_and(|(metadata, subagent)| {
                    *subagent || metadata.get("isSubagent").and_then(Value::as_bool) == Some(true)
                });
                if !self.include_subagents && is_subagent {
                    return Ok(None);
                }

                let mut bubbles = conversations
                    .remove(&id)
                    .unwrap_or_default()
                    .into_iter()
                    .map(|(bubble_id, raw)| Ok((bubble_id, serde_json::from_str::<Value>(&raw)?)))
                    .collect::<Result<Vec<_>>>()?;

                let mut ordered_ids = Vec::new();
                if let Some(mut chunks) = chunked_headers.remove(&id) {
                    chunks.sort_by(|(num_a, str_a, _), (num_b, str_b, _)| {
                        (num_a.is_none(), num_a.unwrap_or(u64::MAX), str_a).cmp(&(
                            num_b.is_none(),
                            num_b.unwrap_or(u64::MAX),
                            str_b,
                        ))
                    });
                    for (_, _, raw_chunk) in chunks {
                        let parsed_chunk: Value = serde_json::from_str(&raw_chunk)?;
                        ordered_ids.extend(extract_header_bubble_ids(&parsed_chunk));
                    }
                }
                if ordered_ids.is_empty() {
                    if let Some(order) = state.and_then(|s| s.get("fullConversationHeadersOnly")) {
                        ordered_ids.extend(extract_header_bubble_ids(order));
                    }
                }

                if !ordered_ids.is_empty() {
                    let positions: BTreeMap<&str, usize> = ordered_ids
                        .iter()
                        .enumerate()
                        .map(|(index, bubble_id)| (bubble_id.as_str(), index))
                        .collect();
                    bubbles.retain(|(bubble_id, _)| positions.contains_key(bubble_id.as_str()));
                    bubbles.sort_by_key(|(bubble_id, _)| {
                        positions
                            .get(bubble_id.as_str())
                            .copied()
                            .unwrap_or(usize::MAX)
                    });
                } else if bubbles
                    .iter()
                    .all(|(_, bubble)| parse_timestamp_value(bubble.get("createdAt")).is_some())
                {
                    bubbles
                        .sort_by_key(|(_, bubble)| parse_timestamp_value(bubble.get("createdAt")));
                }

                let mut messages = Vec::new();
                let mut model = None;
                for (_, bubble) in bubbles {
                    let role = match bubble.get("type").and_then(Value::as_u64) {
                        Some(1) => MessageRole::User,
                        Some(2) => MessageRole::Assistant(AssistantOutput::Message),
                        _ => continue,
                    };
                    if role == MessageRole::User {
                        model = bubble
                            .pointer("/modelInfo/modelName")
                            .and_then(Value::as_str)
                            .filter(|name| !name.is_empty())
                            .map(str::to_string);
                    } else if let Some(recorded) = bubble
                        .pointer("/modelInfo/modelName")
                        .and_then(Value::as_str)
                        .filter(|name| !name.is_empty())
                    {
                        model = Some(recorded.into());
                    }
                    let time = parse_timestamp_value(bubble.get("createdAt"));
                    let tokens = bubble.get("tokenCount").and_then(|count| {
                        TokenUsage::non_zero(
                            count
                                .get("inputTokens")
                                .and_then(Value::as_u64)
                                .unwrap_or(0),
                            count
                                .get("outputTokens")
                                .and_then(Value::as_u64)
                                .unwrap_or(0),
                            0,
                        )
                    });
                    let mut metadata = MessageMetadata {
                        model: model.clone(),
                        tokens,
                        ..Default::default()
                    };
                    if role != MessageRole::User {
                        if let Some(thinking) = bubble
                            .pointer("/thinking/text")
                            .and_then(Value::as_str)
                            .filter(|text| !text.is_empty())
                        {
                            let mut message = ChatMessage::reasoning(time, thinking.into());
                            message.metadata = metadata.clone();
                            metadata.tokens = None;
                            messages.push(message);
                        }
                    }
                    let content = bubble_text(&bubble)?;
                    if !content.is_empty() {
                        messages.push(ChatMessage {
                            timestamp: time,
                            role,
                            content,
                            metadata: metadata.clone(),
                        });
                        metadata.tokens = None;
                    }
                    if role != MessageRole::User {
                        if let Some(native) = bubble
                            .get("toolFormerData")
                            .and_then(Value::as_object)
                            .filter(|tool| !tool.is_empty())
                        {
                            let mut call = native.clone();
                            let result = call.remove("result");
                            let call_id = native.get("toolCallId").and_then(Value::as_str);
                            if let Some(call_id) = call_id {
                                call.insert("call_id".into(), Value::String(call_id.into()));
                            }
                            let mut message = ChatMessage::tool(time, Value::Object(call));
                            message.metadata.model = model.clone();
                            message.metadata.tokens = metadata.tokens.clone();
                            messages.push(message);
                            if let Some(result) = result.filter(|v| !v.is_null()) {
                                let status = native.get("status").and_then(Value::as_str);
                                let is_error = status.and_then(status_is_error);
                                let mut payload = serde_json::json!({"content": result});
                                if let Some(call_id) = call_id {
                                    payload["tool_use_id"] = Value::String(call_id.into());
                                }
                                if let Some(is_error) = is_error {
                                    payload["is_error"] = Value::Bool(is_error);
                                }
                                let mut message = ChatMessage::tool(None, payload);
                                if is_error.is_none() && status.is_some_and(status_is_running) {
                                    if let Some(tool) = message.metadata.tool.as_mut() {
                                        tool.status = Some("running");
                                    }
                                }
                                message.metadata.model = model.clone();
                                messages.push(message);
                            }
                        }
                    }
                }
                let (first, last) = message_time_range(&messages);
                let metadata = header.map(|(metadata, _)| metadata).or(state);
                Ok(Some(ChatSession {
                    session_id: id.clone(),
                    provider: self.name().into(),
                    project_path: metadata
                        .and_then(|metadata| metadata.pointer("/workspaceIdentifier/uri/fsPath"))
                        .and_then(Value::as_str)
                        .map(PathBuf::from)
                        .unwrap_or_default(),
                    started_at: parse_timestamp_value(
                        metadata.and_then(|metadata| metadata.get("createdAt")),
                    )
                    .or(first),
                    updated_at: parse_timestamp_value(
                        metadata.and_then(|metadata| metadata.get("lastUpdatedAt")),
                    )
                    .or(last),
                    messages,
                }))
            })();
            match parsed {
                Ok(Some(session)) => sessions.push(Ok(session)),
                Ok(None) => {}
                Err(error) => sessions.push(Err(WaylogError::Internal(format!(
                    "Cursor session {id}: {error}"
                )))),
            }
        }
        sessions.sort_by(|a, b| match (a, b) {
            (Ok(a), Ok(b)) => b
                .updated_at
                .cmp(&a.updated_at)
                .then_with(|| a.session_id.cmp(&b.session_id)),
            (Ok(_), Err(_)) => std::cmp::Ordering::Less,
            (Err(_), Ok(_)) => std::cmp::Ordering::Greater,
            (Err(_), Err(_)) => std::cmp::Ordering::Equal,
        });
        Ok(sessions)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    fn fixture(file: &Path, headers: bool) -> Connection {
        let connection = Connection::open(file).unwrap();
        connection
            .execute_batch("CREATE TABLE cursorDiskKV (key TEXT UNIQUE, value BLOB)")
            .unwrap();
        if headers {
            connection
                .execute_batch(
                    "CREATE TABLE composerHeaders (composerId TEXT, value TEXT, isSubagent INTEGER)",
                )
                .unwrap();
        }
        connection
    }

    fn insert(connection: &Connection, key: &str, bubble: Value) {
        connection
            .execute(
                "INSERT INTO cursorDiskKV VALUES (?1,?2)",
                (key, bubble.to_string()),
            )
            .unwrap();
    }

    #[tokio::test]
    async fn imports_all_composers_read_only_preserving_text_models_and_missing_times() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("state.vscdb");
        let connection = fixture(&file, true);
        connection
            .execute(
                "INSERT INTO composerHeaders VALUES ('a',?1,0)",
                [r#"{"workspaceIdentifier":{"uri":{"fsPath":"/project"}}}"#],
            )
            .unwrap();
        connection
            .execute("INSERT INTO composerHeaders VALUES ('child','{}',1)", [])
            .unwrap();
        insert(
            &connection,
            "bubbleId:a:1",
            serde_json::json!({"type":1,"text":"request  ","createdAt":"2026-06-01T00:00:00Z","modelInfo":{"modelName":"selected"}}),
        );
        insert(
            &connection,
            "bubbleId:a:2",
            serde_json::json!({"type":2,"text":"answer","createdAt":"2026-06-01T00:00:01Z"}),
        );
        insert(
            &connection,
            "bubbleId:b:1",
            serde_json::json!({"type":1,"text":"   ","richText":r#"{"root":{"children":[{"type":"text","text":"rich  "},{"type":"linebreak"}]}}"#}),
        );
        insert(
            &connection,
            "bubbleId:child:1",
            serde_json::json!({"type":1,"text":"internal"}),
        );
        drop(connection);
        let before = std::fs::read(&file).unwrap();
        let provider = CursorProvider::new();
        let sessions = provider
            .parse_sessions(&file, None)
            .await
            .unwrap()
            .into_iter()
            .collect::<Result<Vec<_>>>()
            .unwrap();
        assert_eq!(sessions.len(), 2);
        assert_eq!(sessions[0].session_id, "a");
        assert_eq!(sessions[0].project_path, PathBuf::from("/project"));
        assert_eq!(sessions[0].messages[0].content, "request  ");
        assert_eq!(
            sessions[0].messages[1].metadata.model.as_deref(),
            Some("selected")
        );
        assert_eq!(sessions[1].messages[0].content, "rich  \n");
        assert!(sessions[1].messages[0].timestamp.is_none());
        assert!(provider.parse_session(&file).await.is_err());
        assert_eq!(before, std::fs::read(&file).unwrap());

        // Including subagents exposes the child composer.
        let with_subagents = CursorProvider::new()
            .with_include_subagents(true)
            .parse_sessions(&file, None)
            .await
            .unwrap()
            .into_iter()
            .collect::<Result<Vec<_>>>()
            .unwrap();
        assert_eq!(with_subagents.len(), 3);
    }

    #[tokio::test]
    async fn supports_database_without_optional_headers_and_does_not_create_missing_database() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("state.vscdb");
        let connection = fixture(&file, false);
        insert(
            &connection,
            "bubbleId:legacy:one",
            serde_json::json!({"type":1,"text":"legacy"}),
        );
        drop(connection);
        assert_eq!(
            CursorProvider::new()
                .parse_session(&file)
                .await
                .unwrap()
                .session_id,
            "legacy"
        );
        let missing = directory.path().join("missing.vscdb");
        assert!(CursorProvider::new()
            .parse_sessions(&missing, None)
            .await
            .is_err());
        assert!(!missing.exists());
    }

    #[tokio::test]
    async fn native_order_preserves_reasoning_and_tool_only_bubbles() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("state.vscdb");
        let connection = fixture(&file, false);
        insert(
            &connection,
            "composerData:a",
            serde_json::json!({"fullConversationHeadersOnly":[{"bubbleId":"user"},{"bubbleId":"thought"},{"bubbleId":"tool"},{"bubbleId":"answer"}]}),
        );
        insert(
            &connection,
            "bubbleId:a:answer",
            serde_json::json!({"type":2,"text":"done","createdAt":"2026-06-01T00:00:00Z"}),
        );
        insert(
            &connection,
            "bubbleId:a:tool",
            serde_json::json!({"type":2,"tokenCount":{"inputTokens":2,"outputTokens":4},"toolFormerData":{"name":"read_file_v2","toolCallId":"native-id","params":"{\"targetFile\":\"a.txt\"}","status":"completed","result":"contents  "}}),
        );
        insert(
            &connection,
            "bubbleId:a:thought",
            serde_json::json!({"type":2,"thinking":{"text":"reason  ","signature":"hidden"}}),
        );
        insert(
            &connection,
            "bubbleId:a:user",
            serde_json::json!({"type":1,"text":"read","modelInfo":{"modelName":"selected"},"createdAt":"2026-06-01T00:00:05Z"}),
        );
        drop(connection);
        let session = CursorProvider::new().parse_session(&file).await.unwrap();
        assert_eq!(session.messages.len(), 5);
        assert_eq!(session.messages[0].content, "read");
        assert_eq!(
            session.messages[1].role,
            MessageRole::Assistant(AssistantOutput::Reasoning)
        );
        assert_eq!(session.messages[1].content, "reason  ");
        assert_eq!(
            session.messages[2].role,
            MessageRole::Assistant(AssistantOutput::Tool)
        );
        assert_eq!(
            session.messages[2].metadata.tool_call_id.as_deref(),
            Some("native-id")
        );
        assert_eq!(
            session.messages[2].metadata.tokens.as_ref().unwrap().output,
            4
        );
        assert_eq!(
            session.messages[3].metadata.tool_call_id.as_deref(),
            Some("native-id")
        );
        assert_eq!(session.messages[3].content, "contents  ");
        assert!(session.messages[3].timestamp.is_none());
        assert_eq!(session.messages[4].content, "done");
        assert_eq!(
            session.messages[4].metadata.model.as_deref(),
            Some("selected")
        );
    }

    #[tokio::test]
    async fn supports_chunked_conv_headers_and_never_wipes_bubbles_on_empty_inline_headers() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("state.vscdb");
        let connection = fixture(&file, true);
        connection
            .execute_batch("ALTER TABLE composerHeaders ADD COLUMN createdAt INTEGER; ALTER TABLE composerHeaders ADD COLUMN lastUpdatedAt INTEGER;")
            .unwrap();
        connection
            .execute(
                "INSERT INTO composerHeaders VALUES ('v18','{}',0,1000,2000)",
                [],
            )
            .unwrap();
        // Empty inline headers + chunked composerConvHeaders (latest _v: 18 layout).
        insert(
            &connection,
            "composerData:v18",
            serde_json::json!({"_v": 18, "fullConversationHeadersOnly": []}),
        );
        insert(
            &connection,
            "composerConvHeaders:v18:000000",
            serde_json::json!([{"bubbleId": "b-user"}]),
        );
        insert(
            &connection,
            "composerConvHeaders:v18:000001",
            serde_json::json!({"headers": [{"bubbleId": "b-answer"}]}),
        );
        insert(
            &connection,
            "bubbleId:v18:b-answer",
            serde_json::json!({"type":2,"text":"second"}),
        );
        insert(
            &connection,
            "bubbleId:v18:b-user",
            serde_json::json!({"type":1,"text":"first"}),
        );

        // Composer with empty fullConversationHeadersOnly and NO chunked headers falls back to createdAt order.
        insert(
            &connection,
            "composerData:empty-hdr",
            serde_json::json!({"fullConversationHeadersOnly": []}),
        );
        insert(
            &connection,
            "bubbleId:empty-hdr:late",
            serde_json::json!({"type":2,"text":"later","createdAt":"2026-06-01T00:00:05Z"}),
        );
        insert(
            &connection,
            "bubbleId:empty-hdr:early",
            serde_json::json!({"type":1,"text":"earlier","createdAt":"2026-06-01T00:00:01Z"}),
        );
        drop(connection);

        let v18 = CursorProvider::new()
            .parse_sessions(&file, Some("v18"))
            .await
            .unwrap()
            .remove(0)
            .unwrap();
        assert_eq!(v18.messages.len(), 2);
        assert_eq!(v18.messages[0].content, "first");
        assert_eq!(v18.messages[1].content, "second");
        assert_eq!(v18.started_at.unwrap().timestamp_millis(), 1000);
        assert_eq!(v18.updated_at.unwrap().timestamp_millis(), 2000);

        let fallback = CursorProvider::new()
            .parse_sessions(&file, Some("empty-hdr"))
            .await
            .unwrap()
            .remove(0)
            .unwrap();
        assert_eq!(fallback.messages.len(), 2);
        assert_eq!(fallback.messages[0].content, "earlier");
        assert_eq!(fallback.messages[1].content, "later");
    }

    #[tokio::test]
    async fn reads_committed_wal_and_excludes_sqlite_sidecars_from_directory_import() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("state.vscdb");
        let connection = fixture(&file, false);
        connection
            .execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;")
            .unwrap();
        insert(
            &connection,
            "bubbleId:wal:user",
            serde_json::json!({"type":1,"text":"committed in WAL"}),
        );
        let before = std::fs::read(&file).unwrap();
        let provider = CursorProvider::new();
        let session = provider.parse_session(&file).await.unwrap();
        assert_eq!(session.messages[0].content, "committed in WAL");
        assert_eq!(before, std::fs::read(&file).unwrap());
        let selected = provider
            .select_source_paths(vec![
                file.clone(),
                directory.path().join("state.vscdb-wal"),
                directory.path().join("state.vscdb-shm"),
            ])
            .await
            .unwrap();
        assert_eq!(selected, vec![file]);
        drop(connection);
    }

    #[tokio::test]
    async fn sorts_v18_chunks_numerically_and_detects_subagent_composers() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("state.vscdb");
        let connection = fixture(&file, true);
        connection
            .execute("INSERT INTO composerHeaders VALUES ('child','{}',1)", [])
            .unwrap();
        insert(
            &connection,
            "composerData:num-chunks",
            serde_json::json!({"_v": 18, "fullConversationHeadersOnly": []}),
        );
        // Unpadded chunk indices 1, 2, 10 would mis-order under lexicographic key sorting.
        insert(
            &connection,
            "composerConvHeaders:num-chunks:10",
            serde_json::json!([{"bubbleId": "b10"}]),
        );
        insert(
            &connection,
            "composerConvHeaders:num-chunks:2",
            serde_json::json!([{"bubbleId": "b2"}]),
        );
        insert(
            &connection,
            "composerConvHeaders:num-chunks:1",
            serde_json::json!([{"bubbleId": "b1"}]),
        );
        for (bid, txt) in [("b1", "one"), ("b2", "two"), ("b10", "ten")] {
            insert(
                &connection,
                &format!("bubbleId:num-chunks:{bid}"),
                serde_json::json!({"type": 1, "text": txt}),
            );
        }
        assert!(is_subagent_composer(&connection, "child").unwrap());
        assert!(!is_subagent_composer(&connection, "num-chunks").unwrap());
        drop(connection);

        let ordered = CursorProvider::new()
            .parse_sessions(&file, Some("num-chunks"))
            .await
            .unwrap()
            .remove(0)
            .unwrap();
        let texts: Vec<&str> = ordered
            .messages
            .iter()
            .map(|m| m.content.as_str())
            .collect();
        assert_eq!(texts, vec!["one", "two", "ten"]);

        // Running toolFormerData with non-null partial result preserves status: "running".
        let conn = Connection::open(&file).unwrap();
        insert(
            &conn,
            "bubbleId:running-tool:1",
            serde_json::json!({"type": 1, "text": "run"}),
        );
        insert(
            &conn,
            "bubbleId:running-tool:2",
            serde_json::json!({"type": 2, "toolFormerData": {"name": "run_terminal_cmd", "toolCallId": "tc-run", "status": "running", "result": "building..."}}),
        );
        drop(conn);
        let running_session = CursorProvider::new()
            .parse_sessions(&file, Some("running-tool"))
            .await
            .unwrap()
            .remove(0)
            .unwrap();
        let doc: Value =
            serde_json::from_str(&crate::exporter::json::generate(&running_session, true).unwrap())
                .unwrap();
        let tool_part = &doc["turns"][1]["parts"][0];
        assert_eq!(tool_part["result"], "building...");
        assert_eq!(tool_part["is_error"], Value::Null);
        assert_eq!(tool_part["status"], "running");
    }
}
