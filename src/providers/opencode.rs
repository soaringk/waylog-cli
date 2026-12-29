use super::sqlite;
use crate::error::{Result, WaylogError};
use crate::providers::base::*;
use crate::utils::path;
use async_trait::async_trait;
use chrono::DateTime;
use rusqlite::{Connection, OptionalExtension};
use serde_json::Value;
use std::path::{Path, PathBuf};

pub struct OpenCodeProvider {
    data_dir: Option<PathBuf>,
    include_subagents: bool,
}

impl OpenCodeProvider {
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

        #[cfg(target_os = "windows")]
        {
            let xdg_style = path::home_dir()?.join(".local/share/opencode");
            if xdg_style.join("opencode.db").is_file() {
                return Ok(xdg_style);
            }
            if let Some(local_app_data) = std::env::var_os("LOCALAPPDATA") {
                let candidate = PathBuf::from(local_app_data).join("opencode");
                if candidate.join("opencode.db").is_file() {
                    return Ok(candidate);
                }
            }
            return Ok(xdg_style);
        }

        #[cfg(not(target_os = "windows"))]
        if let Some(xdg_data_home) = std::env::var_os("XDG_DATA_HOME") {
            return Ok(PathBuf::from(xdg_data_home).join("opencode"));
        }

        #[cfg(not(target_os = "windows"))]
        Ok(path::home_dir()?.join(".local/share/opencode"))
    }

    fn database_path(&self) -> Result<PathBuf> {
        Ok(self.data_dir()?.join("opencode.db"))
    }

    fn connection(&self) -> Result<Connection> {
        Self::connection_at(&self.database_path()?)
    }

    fn connection_at(database: &Path) -> Result<Connection> {
        sqlite::open_readonly(database).map_err(sqlite_error)
    }

    fn has_parent_id_column(connection: &Connection) -> Result<bool> {
        Ok(sqlite::table_columns(connection, "session")
            .map_err(sqlite_error)?
            .contains("parent_id"))
    }

    fn session_path(&self, session_id: &str) -> Result<PathBuf> {
        Ok(self.data_dir()?.join(format!("{session_id}.session")))
    }

    fn session_id_from_path(session_path: &Path) -> Result<&str> {
        session_path
            .file_stem()
            .and_then(|value| value.to_str())
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                WaylogError::PathError(format!(
                    "Invalid OpenCode session path: {}",
                    session_path.display()
                ))
            })
    }

    async fn session_ids(&self, project_path: Option<&Path>) -> Result<Vec<String>> {
        if !self.database_path()?.is_file() {
            return Ok(Vec::new());
        }
        let rows = {
            let connection = self.connection()?;
            let filter_subagents =
                !self.include_subagents && Self::has_parent_id_column(&connection)?;
            let sql = if filter_subagents {
                "SELECT id, directory FROM session \
                 WHERE parent_id IS NULL OR parent_id = '' \
                 ORDER BY time_updated DESC, id DESC"
            } else {
                "SELECT id, directory FROM session ORDER BY time_updated DESC, id DESC"
            };
            let mut statement = connection.prepare(sql).map_err(sqlite_error)?;
            let mapped = statement
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })
                .map_err(sqlite_error)?;
            mapped
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(sqlite_error)?
        };

        let mut matched = Vec::new();
        for (id, directory) in rows {
            if let Some(target) = project_path {
                if !path::paths_equivalent(Path::new(&directory), target).await {
                    continue;
                }
            }
            matched.push(id);
        }
        Ok(matched)
    }

    fn parse_message(
        &self,
        connection: &Connection,
        message_id: String,
        fallback_time: Option<i64>,
        data: String,
    ) -> Result<Vec<ChatMessage>> {
        let info: Value = serde_json::from_str(&data)?;
        let mut parts = Vec::new();
        let mut statement = connection
            .prepare("SELECT data FROM part WHERE message_id = ?1 ORDER BY id")
            .map_err(sqlite_error)?;
        let rows = statement
            .query_map([&message_id], |row| row.get::<_, String>(0))
            .map_err(sqlite_error)?;
        for part_data in rows {
            parts.push(serde_json::from_str(&part_data.map_err(sqlite_error)?)?);
        }
        self.message_from_parts(fallback_time, info, parts)
    }

    fn message_from_parts(
        &self,
        fallback_time: Option<i64>,
        info: Value,
        parts: Vec<Value>,
    ) -> Result<Vec<ChatMessage>> {
        let role = match info.get("role").and_then(Value::as_str) {
            Some("user") => MessageRole::User,
            Some("assistant") => MessageRole::Assistant(AssistantOutput::Message),
            _ => return Ok(Vec::new()),
        };

        let mut tool_calls = Vec::new();

        for part in &parts {
            if is_tool_payload(part) {
                if let Some(value) = non_empty_string(part.get("tool").or_else(|| part.get("name")))
                {
                    tool_calls.push(value.to_string());
                }
            }
        }

        let timestamp_ms = info
            .pointer("/time/created")
            .and_then(Value::as_i64)
            .or(fallback_time);
        let timestamp = timestamp_ms.and_then(DateTime::from_timestamp_millis);
        let model_id = info
            .pointer("/model/modelID")
            .or_else(|| info.get("modelID"))
            .and_then(Value::as_str);
        let provider_id = info
            .pointer("/model/providerID")
            .or_else(|| info.get("providerID"))
            .and_then(Value::as_str);
        let model = match (provider_id, model_id) {
            (Some(provider), Some(model)) => Some(format!("{provider}/{model}")),
            (_, Some(model)) => Some(model.to_string()),
            _ => None,
        };
        let mut tokens = info.get("tokens").and_then(|tokens| {
            TokenUsage::non_zero(
                tokens.get("input").and_then(Value::as_u64).unwrap_or(0),
                tokens.get("output").and_then(Value::as_u64).unwrap_or(0),
                tokens
                    .pointer("/cache/read")
                    .and_then(Value::as_u64)
                    .unwrap_or(0),
            )
        });

        // Only parts that become records may split a run.
        let parts = join_consecutive_text(
            parts
                .into_iter()
                .filter(|part| match part.get("type").and_then(Value::as_str) {
                    Some("text") => part.get("ignored").and_then(Value::as_bool) != Some(true),
                    Some("reasoning") => true,
                    _ => is_tool_payload(part),
                })
                .collect(),
            &["text"],
        );

        let is_assistant = matches!(role, MessageRole::Assistant(_));
        let mut messages = Vec::new();
        let mut text_index = 0;
        for part in parts {
            match part.get("type").and_then(Value::as_str) {
                Some("reasoning") => {
                    let Some(content) = non_empty_string(part.get("text")) else {
                        continue;
                    };
                    let mut record = ChatMessage::reasoning(timestamp, content.to_string());
                    record.metadata.model = model.clone();
                    record.metadata.tokens = tokens.take();
                    messages.push(record);
                }
                Some("text") if part.get("ignored").and_then(Value::as_bool) != Some(true) => {
                    let Some(content) = non_empty_string(part.get("text")) else {
                        continue;
                    };
                    messages.push(ChatMessage {
                        timestamp,
                        role,
                        content: content.to_string(),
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
                _ if is_tool_payload(&part) => {
                    let mut record = ChatMessage::tool(timestamp, part);
                    if is_assistant {
                        record.metadata.model = model.clone();
                        record.metadata.tokens = tokens.take();
                    }
                    messages.push(record);
                }
                _ => {}
            }
        }

        Ok(messages)
    }

    fn parse_database_session(
        &self,
        connection: &Connection,
        session_id: &str,
    ) -> Result<ChatSession> {
        let session = connection
            .query_row(
                "SELECT directory, time_created, time_updated FROM session WHERE id = ?1",
                [session_id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, i64>(2)?,
                    ))
                },
            )
            .optional()
            .map_err(sqlite_error)?
            .ok_or_else(|| {
                WaylogError::PathError(format!("OpenCode session not found: {session_id}"))
            })?;

        let mut statement = connection
            .prepare(
                "SELECT id, time_created, data FROM message \
                 WHERE session_id = ?1 ORDER BY time_created, id",
            )
            .map_err(sqlite_error)?;
        let rows = statement
            .query_map([session_id], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })
            .map_err(sqlite_error)?;

        let mut messages = Vec::new();
        for row in rows {
            let (message_id, time_created, data) = row.map_err(sqlite_error)?;
            messages.extend(self.parse_message(
                connection,
                message_id,
                Some(time_created),
                data,
            )?);
        }

        Ok(ChatSession {
            session_id: session_id.to_string(),
            provider: self.name().to_string(),
            project_path: PathBuf::from(session.0),
            started_at: DateTime::from_timestamp_millis(session.1),
            updated_at: DateTime::from_timestamp_millis(session.2),
            messages,
        })
    }

    async fn parse_export(&self, path: &Path) -> Result<ChatSession> {
        let export: Value = serde_json::from_slice(&tokio::fs::read(path).await?)?;
        let info = export.get("info").ok_or_else(|| {
            WaylogError::PathError(format!("Invalid OpenCode export: {}", path.display()))
        })?;
        let session_id = info.get("id").and_then(Value::as_str).ok_or_else(|| {
            WaylogError::PathError(format!("Invalid OpenCode export: {}", path.display()))
        })?;
        let started_at = info
            .pointer("/time/created")
            .and_then(Value::as_i64)
            .and_then(DateTime::from_timestamp_millis);
        let updated_at = info
            .pointer("/time/updated")
            .and_then(Value::as_i64)
            .and_then(DateTime::from_timestamp_millis);

        let mut messages = Vec::new();
        for message in export
            .get("messages")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let Some(message_info) = message.get("info").cloned() else {
                continue;
            };
            let fallback_time = message_info
                .pointer("/time/created")
                .and_then(Value::as_i64);
            let parts = message
                .get("parts")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            messages.extend(self.message_from_parts(fallback_time, message_info, parts)?);
        }

        Ok(ChatSession {
            session_id: session_id.to_string(),
            provider: self.name().to_string(),
            project_path: PathBuf::from(
                info.get("directory")
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
            ),
            started_at,
            updated_at,
            messages,
        })
    }
}

#[async_trait]
impl Provider for OpenCodeProvider {
    fn name(&self) -> &str {
        "opencode"
    }

    async fn find_session(&self, project_path: &Path, session_id: &str) -> Result<Option<PathBuf>> {
        if !self.database_path()?.is_file() {
            return Ok(None);
        }
        let found = {
            let connection = self.connection()?;
            let filter_subagents =
                !self.include_subagents && Self::has_parent_id_column(&connection)?;
            let sql = if filter_subagents {
                "SELECT id, directory FROM session \
                 WHERE id = ?1 AND (parent_id IS NULL OR parent_id = '')"
            } else {
                "SELECT id, directory FROM session WHERE id = ?1"
            };
            connection
                .query_row(sql, [session_id], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })
                .optional()
                .map_err(sqlite_error)?
        };
        match found {
            Some((found_id, directory))
                if path::paths_equivalent(Path::new(&directory), project_path).await =>
            {
                Ok(Some(self.session_path(&found_id)?))
            }
            _ => Ok(None),
        }
    }

    async fn parse_session(&self, session_path: &Path) -> Result<ChatSession> {
        if session_path
            .extension()
            .and_then(|extension| extension.to_str())
            == Some("db")
        {
            let mut sessions = self.parse_sessions(session_path, None).await?;
            if sessions.len() != 1 {
                return Err(WaylogError::PathError("OpenCode database requires batch import when it contains zero or multiple conversations".into()));
            }
            return sessions.remove(0);
        }
        if session_path
            .extension()
            .and_then(|extension| extension.to_str())
            == Some("json")
        {
            return self.parse_export(session_path).await;
        }

        let session_id = Self::session_id_from_path(session_path)?;
        let connection = self.connection()?;
        self.parse_database_session(&connection, session_id)
    }

    async fn parse_sessions(
        &self,
        source_path: &Path,
        session_id: Option<&str>,
    ) -> Result<Vec<Result<ChatSession>>> {
        if source_path
            .extension()
            .and_then(|extension| extension.to_str())
            != Some("db")
        {
            if source_path
                .extension()
                .and_then(|extension| extension.to_str())
                == Some("session")
                && session_id.is_some_and(|id| {
                    Self::session_id_from_path(source_path).is_ok_and(|path_id| path_id != id)
                })
            {
                return Ok(Vec::new());
            }
            let session = self.parse_session(source_path).await;
            if session
                .as_ref()
                .is_ok_and(|session| session_id.is_some_and(|id| session.session_id != id))
            {
                return Ok(Vec::new());
            }
            return Ok(vec![session]);
        }
        let connection = Self::connection_at(source_path)?;
        connection.execute_batch("BEGIN").map_err(sqlite_error)?;
        let filter_subagents = !self.include_subagents && Self::has_parent_id_column(&connection)?;
        let sql = if filter_subagents {
            "SELECT id FROM session \
             WHERE (?1 IS NULL OR id = ?1) AND (parent_id IS NULL OR parent_id = '') \
             ORDER BY time_updated DESC, id DESC"
        } else {
            "SELECT id FROM session \
             WHERE (?1 IS NULL OR id = ?1) \
             ORDER BY time_updated DESC, id DESC"
        };
        let mut query = connection.prepare(sql).map_err(sqlite_error)?;
        let ids = query
            .query_map([session_id], |row| row.get::<_, String>(0))
            .map_err(sqlite_error)?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(sqlite_error)?;
        Ok(ids
            .into_iter()
            .map(|id| {
                self.parse_database_session(&connection, &id)
                    .map_err(|error| {
                        WaylogError::Internal(format!("OpenCode session {id}: {error}"))
                    })
            })
            .collect())
    }

    async fn select_source_paths(&self, paths: Vec<PathBuf>) -> Result<Vec<PathBuf>> {
        Ok(paths
            .into_iter()
            .filter(|path| {
                matches!(
                    path.extension().and_then(|extension| extension.to_str()),
                    Some("db" | "json")
                )
            })
            .collect())
    }

    async fn get_all_sessions(&self, project_path: &Path) -> Result<Vec<PathBuf>> {
        self.session_ids(Some(project_path))
            .await?
            .into_iter()
            .map(|session_id| self.session_path(&session_id))
            .collect()
    }

    async fn get_all_local_sessions(&self) -> Result<Vec<PathBuf>> {
        self.session_ids(None)
            .await?
            .into_iter()
            .map(|session_id| self.session_path(&session_id))
            .collect()
    }

    fn has_history(&self) -> bool {
        self.database_path().is_ok_and(|path| path.is_file())
    }
}

fn non_empty_string(value: Option<&Value>) -> Option<&str> {
    value
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
}

fn sqlite_error(error: rusqlite::Error) -> WaylogError {
    WaylogError::Internal(format!("OpenCode database error: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::params;
    use serde_json::json;
    use tempfile::TempDir;

    fn create_fixture(data_dir: &Path, project_path: &Path) {
        let connection = Connection::open(data_dir.join("opencode.db")).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE session (
                    id TEXT PRIMARY KEY,
                    directory TEXT NOT NULL,
                    parent_id TEXT,
                    time_created INTEGER NOT NULL,
                    time_updated INTEGER NOT NULL
                );
                CREATE TABLE message (
                    id TEXT PRIMARY KEY,
                    session_id TEXT NOT NULL,
                    time_created INTEGER NOT NULL,
                    data TEXT NOT NULL
                );
                CREATE TABLE part (
                    id TEXT PRIMARY KEY,
                    message_id TEXT NOT NULL,
                    session_id TEXT NOT NULL,
                    data TEXT NOT NULL
                );",
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO session VALUES (?1, ?2, NULL, ?3, ?4)",
                params![
                    "ses_test",
                    project_path.to_string_lossy(),
                    1_700_000_000_000_i64,
                    1_700_000_002_000_i64
                ],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO message VALUES (?1, ?2, ?3, ?4)",
                params!["msg_user", "ses_test", 1_700_000_000_000_i64, r#"{"role":"user","time":{"created":1700000000000},"model":{"providerID":"anthropic","modelID":"claude-test"}}"#],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO message VALUES (?1, ?2, ?3, ?4)",
                params!["msg_assistant", "ses_test", 1_700_000_001_000_i64, r#"{"role":"assistant","time":{"created":1700000001000},"providerID":"anthropic","modelID":"claude-test","tokens":{"input":12,"output":8,"cache":{"read":3,"write":0}}}"#],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO part VALUES (?1, ?2, ?3, ?4)",
                params![
                    "prt_1",
                    "msg_user",
                    "ses_test",
                    r#"{"type":"text","text":"Implement the feature"}"#
                ],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO part VALUES (?1, ?2, ?3, ?4)",
                params![
                    "prt_2",
                    "msg_assistant",
                    "ses_test",
                    r#"{"type":"reasoning","text":"Inspect the existing design"}"#
                ],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO part VALUES (?1, ?2, ?3, ?4)",
                params!["prt_3", "msg_assistant", "ses_test", r#"{"type":"tool","tool":"read","callID":"call_1","state":{"status":"completed","input":{"filePath":"src/main.rs"},"output":"file contents"}}"#],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO part VALUES (?1, ?2, ?3, ?4)",
                params![
                    "prt_4",
                    "msg_assistant",
                    "ses_test",
                    r#"{"type":"text","text":"Done"}"#
                ],
            )
            .unwrap();
    }

    #[test]
    fn history_requires_the_sqlite_database() {
        let temp_dir = TempDir::new().unwrap();
        let provider = OpenCodeProvider::with_data_dir(temp_dir.path().to_path_buf());

        assert!(!provider.has_history());
        std::fs::write(temp_dir.path().join("opencode.db"), []).unwrap();
        assert!(provider.has_history());
    }

    #[tokio::test]
    async fn finds_and_parses_one_sqlite_session() {
        let temp_dir = TempDir::new().unwrap();
        let project_path = temp_dir.path().join("project");
        create_fixture(temp_dir.path(), &project_path);
        let provider = OpenCodeProvider::with_data_dir(temp_dir.path().to_path_buf());

        let session_path = provider
            .find_session(&project_path, "ses_test")
            .await
            .unwrap()
            .unwrap();
        let session = provider.parse_session(&session_path).await.unwrap();

        assert_eq!(session.session_id, "ses_test");
        assert_eq!(session.project_path, project_path);
        assert_eq!(session.messages.len(), 4);
        assert_eq!(session.messages[0].content, "Implement the feature");
        assert_eq!(
            session.messages[1].role,
            MessageRole::Assistant(AssistantOutput::Reasoning)
        );
        assert_eq!(session.messages[1].content, "Inspect the existing design");
        assert_eq!(
            session.messages[1].metadata.model.as_deref(),
            Some("anthropic/claude-test")
        );
        // Token usage attaches once on the first emitted part of the assistant message.
        let tokens = session.messages[1].metadata.tokens.as_ref().unwrap();
        assert_eq!((tokens.input, tokens.output, tokens.cached), (12, 8, 3));
        assert!(session.messages[2].metadata.tokens.is_none());
        assert!(session.messages[3].metadata.tokens.is_none());
        assert_eq!(
            session.messages[2].role,
            MessageRole::Assistant(AssistantOutput::Tool)
        );
        assert_eq!(
            session.messages[2].metadata.tool_call_id.as_deref(),
            Some("call_1")
        );
        assert_eq!(
            session.messages[2].metadata.model.as_deref(),
            Some("anthropic/claude-test")
        );
        assert!(session.messages[2].content.contains("src/main.rs"));
        assert!(session.messages[2].content.contains("file contents"));
        assert_eq!(session.messages[3].content, "Done");
        assert_eq!(
            session.messages[3].metadata.model.as_deref(),
            Some("anthropic/claude-test")
        );
    }

    #[test]
    fn reasoning_and_tool_only_message_preserves_model_and_tokens() {
        let messages = OpenCodeProvider::new()
            .message_from_parts(
                None,
                json!({
                    "role": "assistant",
                    "providerID": "anthropic",
                    "modelID": "claude-test",
                    "tokens": {"input": 50, "output": 15, "cache": {"read": 10}}
                }),
                vec![
                    json!({"type": "reasoning", "text": "Reading the failing test"}),
                    json!({"type": "tool", "tool": "read", "callID": "call_1", "state": {"output": "contents"}}),
                    json!({"type": "reasoning", "text": ""}),
                ],
            )
            .unwrap();

        assert_eq!(
            messages
                .iter()
                .map(|message| message.role)
                .collect::<Vec<_>>(),
            vec![
                MessageRole::Assistant(AssistantOutput::Reasoning),
                MessageRole::Assistant(AssistantOutput::Tool)
            ]
        );
        assert_eq!(messages[0].content, "Reading the failing test");
        assert_eq!(
            messages[0].metadata.model.as_deref(),
            Some("anthropic/claude-test")
        );
        let tokens = messages[0].metadata.tokens.as_ref().unwrap();
        assert_eq!((tokens.input, tokens.output, tokens.cached), (50, 15, 10));
        assert_eq!(
            messages[1].metadata.model.as_deref(),
            Some("anthropic/claude-test")
        );
        assert!(messages[1].metadata.tokens.is_none());
        assert!(messages[1].content.contains("contents"));
    }

    #[tokio::test]
    async fn skips_subagent_sessions_by_default_and_includes_them_when_requested() {
        let temp_dir = TempDir::new().unwrap();
        let project_path = temp_dir.path().join("project");
        create_fixture(temp_dir.path(), &project_path);
        let db = temp_dir.path().join("opencode.db");
        let conn = Connection::open(&db).unwrap();
        conn.execute(
            "INSERT INTO session VALUES ('ses_child', ?1, 'ses_test', 1700000001000, 1700000003000)",
            [project_path.to_string_lossy()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO message VALUES ('msg_child', 'ses_child', 1700000001000, ?1)",
            [r#"{"role":"user"}"#],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO part VALUES ('prt_child', 'msg_child', 'ses_child', ?1)",
            [r#"{"type":"text","text":"subagent work"}"#],
        )
        .unwrap();
        drop(conn);

        let default_provider = OpenCodeProvider::with_data_dir(temp_dir.path().to_path_buf());
        assert_eq!(
            default_provider
                .get_all_sessions(&project_path)
                .await
                .unwrap()
                .len(),
            1
        );
        assert!(default_provider
            .find_session(&project_path, "ses_child")
            .await
            .unwrap()
            .is_none());
        assert_eq!(
            default_provider
                .parse_sessions(&db, None)
                .await
                .unwrap()
                .len(),
            1
        );

        let all_provider = OpenCodeProvider::with_data_dir(temp_dir.path().to_path_buf())
            .with_include_subagents(true);
        assert_eq!(
            all_provider
                .get_all_sessions(&project_path)
                .await
                .unwrap()
                .len(),
            2
        );
        assert!(all_provider
            .find_session(&project_path, "ses_child")
            .await
            .unwrap()
            .is_some());
        assert_eq!(
            all_provider.parse_sessions(&db, None).await.unwrap().len(),
            2
        );
    }

    #[tokio::test]
    async fn session_lookup_is_scoped_to_project_directory_and_handles_missing_db() {
        let temp_dir = TempDir::new().unwrap();
        let project_path = temp_dir.path().join("project");
        create_fixture(temp_dir.path(), &project_path);
        let provider = OpenCodeProvider::with_data_dir(temp_dir.path().to_path_buf());

        assert!(provider
            .find_session(Path::new("/different/project"), "ses_test")
            .await
            .unwrap()
            .is_none());

        let missing = OpenCodeProvider::with_data_dir(temp_dir.path().join("absent"));
        assert!(missing
            .find_session(&project_path, "ses_test")
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn parses_official_json_export() {
        let temp_dir = TempDir::new().unwrap();
        let project_path = temp_dir.path().join("project");
        let export_path = temp_dir.path().join("ses_export.json");
        let export = json!({
            "info": {
                "id": "ses_export",
                "directory": project_path,
                "time": {"created": 1_700_000_000_000_i64, "updated": 1_700_000_001_000_i64}
            },
            "messages": [
                {
                    "info": {
                        "id": "msg_user",
                        "sessionID": "ses_export",
                        "role": "user",
                        "time": {"created": 1_700_000_000_000_i64}
                    },
                    "parts": [{"type": "text", "text": "Implement the feature"}]
                },
                {
                    "info": {
                        "id": "msg_assistant",
                        "sessionID": "ses_export",
                        "role": "assistant",
                        "model": {"providerID": "anthropic", "modelID": "claude-test"},
                        "time": {"created": 1_700_000_001_000_i64},
                        "tokens": {"input": 12, "output": 8, "cache": {"read": 3}}
                    },
                    "parts": [
                        {"type": "reasoning", "text": "Inspect the existing design"},
                        {"type": "tool", "tool": "read", "callID": "call_1", "state": {"input": {"filePath": "src/main.rs"}, "output": "file contents"}},
                        {"type": "text", "text": "Done"}
                    ]
                }
            ]
        });
        std::fs::write(&export_path, serde_json::to_vec(&export).unwrap()).unwrap();

        let provider = OpenCodeProvider::new();
        let session = provider.parse_session(&export_path).await.unwrap();

        assert_eq!(session.session_id, "ses_export");
        assert_eq!(session.project_path, project_path);
        assert_eq!(session.messages.len(), 4);
        assert_eq!(session.messages[0].content, "Implement the feature");
        assert_eq!(
            session.messages[1].role,
            MessageRole::Assistant(AssistantOutput::Reasoning)
        );
        assert_eq!(session.messages[1].content, "Inspect the existing design");
        assert_eq!(
            session.messages[2].role,
            MessageRole::Assistant(AssistantOutput::Tool)
        );
        assert_eq!(
            session.messages[2].metadata.tool_call_id.as_deref(),
            Some("call_1")
        );
        assert!(session.messages[2].content.contains("src/main.rs"));
        assert!(session.messages[2].content.contains("file contents"));
        assert_eq!(session.messages[3].content, "Done");
    }

    #[tokio::test]
    async fn imports_all_sessions_from_supplied_database_without_local_history() {
        let external = TempDir::new().unwrap();
        let local = TempDir::new().unwrap();
        let project = external.path().join("project");
        create_fixture(external.path(), &project);
        let database = external.path().join("opencode.db");
        let connection = Connection::open(&database).unwrap();
        connection
            .execute(
                "INSERT INTO session VALUES ('ses_second','/other/project',NULL,1700000000000,1700000003000)",
                [],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO message VALUES ('msg_second','ses_second',1700000000000,?1)",
                [r#"{"role":"user"}"#],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO part VALUES ('prt_second','msg_second','ses_second',?1)",
                [r#"{"type":"text","text":"external second  "}"#],
            )
            .unwrap();
        drop(connection);
        let before = std::fs::read(&database).unwrap();
        let provider = OpenCodeProvider::with_data_dir(local.path().to_path_buf());
        assert!(!provider.has_history());
        let sessions = provider
            .parse_sessions(&database, None)
            .await
            .unwrap()
            .into_iter()
            .collect::<Result<Vec<_>>>()
            .unwrap();
        assert_eq!(sessions.len(), 2);
        assert_eq!(sessions[0].session_id, "ses_second");
        assert_eq!(sessions[0].messages[0].content, "external second  ");
        assert_eq!(sessions[0].project_path, PathBuf::from("/other/project"));
        assert_eq!(sessions[1].messages.len(), 4);
        assert!(provider.parse_session(&database).await.is_err());
        assert_eq!(before, std::fs::read(&database).unwrap());
        assert!(!local.path().join("opencode.db").exists());
        let selected = provider
            .select_source_paths(vec![
                database.clone(),
                external.path().join("opencode.db-wal"),
                external.path().join("opencode.db-shm"),
                external.path().join("export.json"),
                external.path().join("notes.txt"),
            ])
            .await
            .unwrap();
        assert_eq!(
            selected,
            vec![database, external.path().join("export.json")]
        );
    }

    #[tokio::test]
    async fn supplied_missing_database_is_never_created() {
        let dir = TempDir::new().unwrap();
        let missing = dir.path().join("missing.db");
        assert!(OpenCodeProvider::new()
            .parse_sessions(&missing, None)
            .await
            .is_err());
        assert!(!missing.exists());
    }

    #[tokio::test]
    async fn discovers_all_local_sessions_across_projects_in_newest_first_order() {
        let dir = TempDir::new().unwrap();
        create_fixture(dir.path(), Path::new("/project-a"));
        let connection = Connection::open(dir.path().join("opencode.db")).unwrap();
        connection
            .execute(
                "INSERT INTO session VALUES ('ses_newer','/project-b',NULL,1700000000000,1700000005000)",
                [],
            )
            .unwrap();
        drop(connection);

        let provider = OpenCodeProvider::with_data_dir(dir.path().to_path_buf());
        let sessions = provider.get_all_local_sessions().await.unwrap();
        assert_eq!(
            sessions,
            vec![
                dir.path().join("ses_newer.session"),
                dir.path().join("ses_test.session"),
            ]
        );
    }
}
