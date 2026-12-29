use super::jsonl::{probe_jsonl, JsonlReader};
use super::sqlite;
use crate::error::Result;
use crate::providers::base::*;
use crate::utils::path;
use async_trait::async_trait;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use tokio::fs;

pub struct WorkBuddyProvider {
    root_dir: Option<PathBuf>,
}

impl WorkBuddyProvider {
    pub fn new() -> Self {
        Self { root_dir: None }
    }

    #[cfg(test)]
    fn with_root_dir(root_dir: PathBuf) -> Self {
        Self {
            root_dir: Some(root_dir),
        }
    }

    fn root_dir(&self) -> Result<PathBuf> {
        if let Some(root_dir) = &self.root_dir {
            return Ok(root_dir.clone());
        }
        Ok(path::home_dir()?.join(".workbuddy-ai"))
    }

    fn projects_dir(&self) -> Result<PathBuf> {
        Ok(self.root_dir()?.join("projects"))
    }

    fn db_path(&self) -> Result<PathBuf> {
        Ok(self.root_dir()?.join("workbuddy.db"))
    }

    async fn discover_sessions(&self, project_path: Option<&Path>) -> Result<Vec<PathBuf>> {
        let projects_dir = self.projects_dir()?;
        if !projects_dir.is_dir() {
            return Ok(Vec::new());
        }
        let deleted = load_deleted_session_ids(&self.db_path()?);

        let mut candidates = Vec::new();
        let mut project_entries = fs::read_dir(&projects_dir).await?;
        while let Some(project_entry) = project_entries.next_entry().await? {
            if !project_entry.file_type().await?.is_dir() {
                continue;
            }
            let dir_path = project_entry.path();
            let dir_matches = project_path.is_some_and(|target| {
                dir_path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|name| name == path::encode_path_claude(target))
            });

            let mut file_entries = fs::read_dir(&dir_path).await?;
            while let Some(file_entry) = file_entries.next_entry().await? {
                let session_path = file_entry.path();
                if !session_path.is_file()
                    || session_path.extension().and_then(|e| e.to_str()) != Some("jsonl")
                {
                    continue;
                }
                let stem = session_path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or_default();
                if deleted.contains(stem) {
                    continue;
                }

                if let Some(target) = project_path {
                    let probe = probe_workbuddy_header(&session_path).await.ok();
                    if probe
                        .as_ref()
                        .and_then(|p| p.session_id.as_deref())
                        .is_some_and(|id| deleted.contains(id))
                    {
                        continue;
                    }
                    let matches = match probe.and_then(|p| p.cwd) {
                        Some(cwd) => path::paths_equivalent(&cwd, target).await,
                        None => dir_matches,
                    };
                    if !matches {
                        continue;
                    }
                }

                if let Ok(modified) = fs::metadata(&session_path).await.and_then(|m| m.modified()) {
                    candidates.push((session_path, modified));
                }
            }
        }

        candidates.sort_by_key(|candidate| std::cmp::Reverse(candidate.1));
        Ok(candidates.into_iter().map(|(path, _)| path).collect())
    }
}

#[async_trait]
impl Provider for WorkBuddyProvider {
    fn name(&self) -> &str {
        "workbuddy"
    }

    async fn find_session(&self, project_path: &Path, session_id: &str) -> Result<Option<PathBuf>> {
        let sessions = self.get_all_sessions(project_path).await?;
        if let Some(direct) = sessions
            .iter()
            .find(|p| p.file_stem().and_then(|s| s.to_str()) == Some(session_id))
        {
            return Ok(Some(direct.clone()));
        }
        for session_path in sessions {
            if let Ok(probe) = probe_workbuddy_header(&session_path).await {
                if probe.session_id.as_deref() == Some(session_id) {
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

    async fn select_source_paths(&self, paths: Vec<PathBuf>) -> Result<Vec<PathBuf>> {
        let mut deleted_by_db: HashMap<PathBuf, HashSet<String>> = HashMap::new();
        let mut selected = Vec::new();
        for path in paths {
            if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                continue;
            }
            let deleted = path
                .parent()
                .and_then(Path::parent)
                .and_then(Path::parent)
                .map(|root| root.join("workbuddy.db"))
                .filter(|db| db.is_file())
                .map(|db| {
                    deleted_by_db
                        .entry(db.clone())
                        .or_insert_with(|| load_deleted_session_ids(&db))
                });
            let stem = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or_default();
            if deleted.is_some_and(|set| set.contains(stem)) {
                continue;
            }
            selected.push(path);
        }
        Ok(selected)
    }

    async fn parse_session(&self, file_path: &Path) -> Result<ChatSession> {
        let mut records = JsonlReader::open(file_path).await?;
        let mut session_id = String::new();
        let mut project_path = PathBuf::new();
        let mut messages = Vec::new();
        let mut current_model: Option<String> = None;

        while let Some(mut item) = records.next::<Value>().await? {
            if session_id.is_empty() {
                if let Some(id) = item
                    .get("sessionId")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    session_id = id.to_string();
                }
            }
            if project_path.as_os_str().is_empty() {
                if let Some(cwd) = item
                    .get("cwd")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    project_path = PathBuf::from(cwd);
                }
            }

            let timestamp = parse_timestamp_value(item.get("timestamp"));
            if let Some(model) = extract_model(&item) {
                current_model = Some(model);
            }

            match item.get("type").and_then(Value::as_str) {
                Some("message") => match item.get("role").and_then(Value::as_str) {
                    Some("user") => {
                        let text = extract_user_text(item.get("content"));
                        if !text.is_empty() {
                            messages.push(ChatMessage {
                                timestamp,
                                role: MessageRole::User,
                                content: text,
                                metadata: MessageMetadata::default(),
                            });
                        }
                    }
                    Some("assistant") => {
                        let model = extract_model(&item).or_else(|| current_model.clone());
                        let text = extract_assistant_text(item.get("content"));
                        if !text.is_empty() {
                            messages.push(ChatMessage {
                                timestamp,
                                role: MessageRole::Assistant(AssistantOutput::Message),
                                content: text,
                                metadata: MessageMetadata {
                                    model,
                                    ..Default::default()
                                },
                            });
                        }
                    }
                    _ => {}
                },
                Some("reasoning") => {
                    if let Some(reasoning) = extract_reasoning_text(&item) {
                        let mut record = ChatMessage::reasoning(timestamp, reasoning);
                        record.metadata.model =
                            extract_model(&item).or_else(|| current_model.clone());
                        messages.push(record);
                    }
                }
                _ if is_tool_payload(&item) => {
                    if let Some(obj) = item.as_object_mut() {
                        if let Some(call_id) = obj.remove("callId") {
                            obj.entry("call_id").or_insert(call_id);
                        }
                    }
                    let mut record = ChatMessage::tool(timestamp, item);
                    record.metadata.model = current_model.clone();
                    messages.push(record);
                }
                _ => {}
            }
        }

        if session_id.is_empty() {
            session_id = file_path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("unknown")
                .to_string();
        }

        let (started_at, updated_at) = message_time_range(&messages);
        Ok(ChatSession {
            session_id,
            provider: self.name().to_string(),
            project_path,
            started_at,
            updated_at,
            messages,
        })
    }

    fn has_history(&self) -> bool {
        self.projects_dir().is_ok_and(|dir| dir.is_dir())
    }
}

struct WorkBuddyProbe {
    session_id: Option<String>,
    cwd: Option<PathBuf>,
}

async fn probe_workbuddy_header(file_path: &Path) -> Result<WorkBuddyProbe> {
    let mut session_id = None;
    let mut cwd = None;

    probe_jsonl(file_path, 20, |line| {
        if let Ok(item) = serde_json::from_str::<Value>(line) {
            if session_id.is_none() {
                session_id = item
                    .get("sessionId")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
            }
            if cwd.is_none() {
                cwd = item
                    .get("cwd")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(PathBuf::from);
            }
            if session_id.is_some() && cwd.is_some() {
                return ControlFlow::Break(());
            }
        }
        ControlFlow::Continue(())
    })
    .await?;
    Ok(WorkBuddyProbe { session_id, cwd })
}

fn load_deleted_session_ids(db_path: &Path) -> HashSet<String> {
    if !db_path.is_file() {
        return HashSet::new();
    }
    let Ok(conn) = sqlite::open_readonly(db_path) else {
        return HashSet::new();
    };
    let Ok(true) = sqlite::table_exists(&conn, "sessions") else {
        return HashSet::new();
    };
    let Ok(columns) = sqlite::table_columns(&conn, "sessions") else {
        return HashSet::new();
    };
    if !columns.contains("id") || !columns.contains("deleted_at") {
        return HashSet::new();
    }
    let Ok(mut stmt) = conn.prepare(
        "SELECT id FROM sessions WHERE deleted_at IS NOT NULL AND deleted_at != '' AND deleted_at != 0",
    ) else {
        return HashSet::new();
    };
    let Ok(rows) = stmt.query_map([], |row| row.get::<_, String>(0)) else {
        return HashSet::new();
    };
    rows.filter_map(|r| r.ok())
        .filter(|s| !s.is_empty())
        .collect()
}

fn extract_model(item: &Value) -> Option<String> {
    let provider_data = item.get("providerData")?.as_object()?;
    provider_data
        .get("model")
        .or_else(|| provider_data.get("requestModelName"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn find_system_reminder_tag(input: &str) -> Option<usize> {
    let mut offset = 0;
    while let Some(rel) = input[offset..].find("<system-reminder") {
        let start = offset + rel;
        let after = start + "<system-reminder".len();
        let next = input.as_bytes().get(after).copied();
        if next.is_some_and(|b| b == b'>' || b.is_ascii_whitespace()) {
            return Some(start);
        }
        offset = after;
    }
    None
}

fn strip_system_reminders(input: &str) -> (String, bool) {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    let mut stripped = false;
    while let Some(start) = find_system_reminder_tag(rest) {
        let after_open = &rest[start..];
        let Some(close_rel) = after_open.find("</system-reminder>") else {
            break;
        };
        out.push_str(&rest[..start]);
        rest = &after_open[close_rel + "</system-reminder>".len()..];
        stripped = true;
    }
    out.push_str(rest);
    (out, stripped)
}

fn extract_user_text(content: Option<&Value>) -> String {
    let Some(items) = content.and_then(Value::as_array) else {
        return String::new();
    };
    let mut parts = Vec::new();
    for entry in items {
        let Some(raw_text) = entry.get("text").and_then(Value::as_str) else {
            continue;
        };
        let (cleaned, stripped) = strip_system_reminders(raw_text);
        let queries = extract_tag_bodies(&cleaned, "<user_query>", "</user_query>", true);
        if !queries.is_empty() {
            parts.extend(queries);
            continue;
        }
        if cleaned.trim().is_empty() {
            continue;
        }
        let text = if stripped {
            cleaned.trim_matches(['\r', '\n'])
        } else {
            cleaned.as_str()
        };
        if !text.is_empty() {
            parts.push(text.to_string());
        }
    }
    parts.join("\n")
}

fn extract_assistant_text(content: Option<&Value>) -> String {
    let Some(items) = content.and_then(Value::as_array) else {
        return String::new();
    };
    items
        .iter()
        .filter(|entry| {
            matches!(
                entry.get("type").and_then(Value::as_str),
                Some("output_text" | "text")
            )
        })
        .filter_map(|entry| entry.get("text").and_then(Value::as_str))
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn extract_reasoning_text(item: &Value) -> Option<String> {
    if let Some(summary) = item.get("summary").and_then(Value::as_array) {
        let joined = summary
            .iter()
            .filter_map(|part| part.get("text").and_then(Value::as_str))
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n");
        if !joined.trim().is_empty() {
            return Some(joined);
        }
    }
    item.get("text")
        .or_else(|| item.get("thinking"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;
    use serde_json::json;
    use tempfile::TempDir;

    #[tokio::test]
    async fn parses_workbuddy_responses_items_strips_reminders_and_skips_deleted_tasks() {
        let dir = TempDir::new().unwrap();
        let project = dir.path().join("workspace");
        std::fs::create_dir_all(&project).unwrap();

        let root = dir.path().join(".workbuddy-ai");
        let proj_dir = root
            .join("projects")
            .join(path::encode_path_claude(&project));
        std::fs::create_dir_all(&proj_dir).unwrap();

        let active_id = "11111111-1111-1111-1111-111111111111";
        let deleted_id = "22222222-2222-2222-2222-222222222222";
        let active_file = proj_dir.join(format!("{active_id}.jsonl"));
        let deleted_file = proj_dir.join(format!("{deleted_id}.jsonl"));

        let events = [
            json!({
                "type": "message",
                "role": "user",
                "sessionId": active_id,
                "cwd": project,
                "timestamp": 1_780_000_000_000_i64,
                "content": [{
                    "type": "input_text",
                    "text": "<system-reminder>env <user_query>ignored</user_query></system-reminder>\n<user_query>Summarize quarterly report</user_query>"
                }]
            }),
            json!({
                "type": "reasoning",
                "sessionId": active_id,
                "timestamp": 1_780_000_001_000_i64,
                "summary": [{"type": "summary_text", "text": "Reading report file"}],
                "providerData": {"model": "hunyuan-t1", "requestModelName": "hunyuan-t1-thinking"}
            }),
            json!({
                "type": "function_call",
                "id": "item_1",
                "sessionId": active_id,
                "timestamp": 1_780_000_002_000_i64,
                "callId": "fc_1",
                "name": "read_file",
                "arguments": "{\"path\":\"q4.md\"}"
            }),
            json!({
                "type": "function_call_result",
                "id": "item_2",
                "sessionId": active_id,
                "timestamp": 1_780_000_003_000_i64,
                "callId": "fc_1",
                "output": "Revenue grew 20%."
            }),
            json!({
                "type": "message",
                "role": "assistant",
                "sessionId": active_id,
                "timestamp": 1_780_000_004_000_i64,
                "providerData": {"model": "hunyuan-t1"},
                "content": [{"type": "output_text", "text": "Q4 revenue grew 20%."}]
            }),
        ];
        std::fs::write(
            &active_file,
            events
                .iter()
                .map(Value::to_string)
                .collect::<Vec<_>>()
                .join("\n"),
        )
        .unwrap();
        std::fs::write(
            &deleted_file,
            json!({
                "type": "message",
                "role": "user",
                "sessionId": deleted_id,
                "cwd": project,
                "timestamp": 1_780_000_000_000_i64,
                "content": [{"type": "input_text", "text": "<user_query>deleted task</user_query>"}]
            })
            .to_string(),
        )
        .unwrap();

        let conn = Connection::open(root.join("workbuddy.db")).unwrap();
        conn.execute_batch(
            "CREATE TABLE sessions (id TEXT PRIMARY KEY, title TEXT, custom_title TEXT, deleted_at INTEGER);",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO sessions VALUES (?1, 'Active', NULL, NULL)",
            [active_id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO sessions VALUES (?1, 'Deleted', NULL, 1780000010000)",
            [deleted_id],
        )
        .unwrap();
        drop(conn);

        let provider = WorkBuddyProvider::with_root_dir(root);
        assert!(provider.has_history());
        assert_eq!(
            provider.get_all_sessions(&project).await.unwrap(),
            vec![active_file.clone()]
        );
        assert_eq!(
            provider.get_all_local_sessions().await.unwrap(),
            vec![active_file.clone()]
        );

        let session = provider.parse_session(&active_file).await.unwrap();
        assert_eq!(session.session_id, active_id);
        assert_eq!(session.project_path, project);
        assert_eq!(session.messages.len(), 5);
        assert_eq!(session.messages[0].content, "Summarize quarterly report");
        assert_eq!(
            session.messages[1].role,
            MessageRole::Assistant(AssistantOutput::Reasoning)
        );
        assert_eq!(session.messages[4].content, "Q4 revenue grew 20%.");
        assert_eq!(
            session.messages[4].metadata.model.as_deref(),
            Some("hunyuan-t1")
        );

        let exported: Value =
            serde_json::from_str(&crate::exporter::json::generate(&session, true).unwrap())
                .unwrap();
        let parts = exported["turns"][1]["parts"].as_array().unwrap();
        assert_eq!(parts[1]["kind"], "tool");
        assert_eq!(parts[1]["tool_name"], "read_file");
        assert_eq!(parts[1]["result"], "Revenue grew 20%.");
        assert_eq!(parts[1]["tool_call_id"], "fc_1");
    }

    #[tokio::test]
    async fn preserves_html_and_unclosed_tag_prompts_and_isolates_soft_deleted_sessions_across_dbs()
    {
        let dir = TempDir::new().unwrap();
        let root_a = dir.path().join("contrib-a");
        let root_b = dir.path().join("contrib-b");
        let proj_a = root_a.join("projects/-repo");
        let proj_b = root_b.join("projects/-repo");
        std::fs::create_dir_all(&proj_a).unwrap();
        std::fs::create_dir_all(&proj_b).unwrap();

        let deleted_in_a = proj_a.join("del-a.jsonl");
        std::fs::write(
            &deleted_in_a,
            json!({
                "type": "message",
                "role": "user",
                "sessionId": "del-a",
                "cwd": "/repo",
                "content": [{"type": "input_text", "text": "deleted"}]
            })
            .to_string(),
        )
        .unwrap();

        // Active in contrib-b even though its ID matches a deleted ID in contrib-a, and
        // includes both HTML prose and a literal unclosed `<system-reminder>` mention.
        let html_file = proj_b.join("del-a.jsonl");
        let lines = [
            json!({
                "type": "message",
                "role": "user",
                "sessionId": "del-a",
                "cwd": "/repo",
                "content": [{"type": "input_text", "text": "<div>hello</div> 怎么修改？  "}]
            }),
            json!({
                "type": "message",
                "role": "user",
                "sessionId": "del-a",
                "cwd": "/repo",
                "content": [{"type": "input_text", "text": "Why does <system-reminder> appear in prompts?"}]
            }),
        ];
        std::fs::write(
            &html_file,
            lines
                .iter()
                .map(Value::to_string)
                .collect::<Vec<_>>()
                .join("\n"),
        )
        .unwrap();

        let conn_a = Connection::open(root_a.join("workbuddy.db")).unwrap();
        conn_a
            .execute_batch(
                "CREATE TABLE sessions (id TEXT PRIMARY KEY, deleted_at INTEGER);
                 INSERT INTO sessions VALUES ('del-a', 1780000010000);",
            )
            .unwrap();
        drop(conn_a);

        let conn_b = Connection::open(root_b.join("workbuddy.db")).unwrap();
        conn_b
            .execute_batch(
                "CREATE TABLE sessions (id TEXT PRIMARY KEY, deleted_at INTEGER);
                 INSERT INTO sessions VALUES ('del-a', NULL);",
            )
            .unwrap();
        drop(conn_b);

        let prov_a = WorkBuddyProvider::with_root_dir(root_a);
        assert!(prov_a.get_all_local_sessions().await.unwrap().is_empty());

        // Multi-contributor `--source` keeps contrib-b's active session while dropping contrib-a's.
        let selected = WorkBuddyProvider::new()
            .select_source_paths(vec![deleted_in_a, html_file.clone()])
            .await
            .unwrap();
        assert_eq!(selected, vec![html_file.clone()]);

        let parsed = WorkBuddyProvider::new()
            .parse_session(&html_file)
            .await
            .unwrap();
        assert_eq!(parsed.messages.len(), 2);
        assert_eq!(parsed.messages[0].content, "<div>hello</div> 怎么修改？  ");
        assert_eq!(
            parsed.messages[1].content,
            "Why does <system-reminder> appear in prompts?"
        );
    }
}
