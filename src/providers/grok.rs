use super::{base::*, jsonl::JsonlReader};
use crate::error::{Result, WaylogError};
use crate::utils::path;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

pub struct GrokProvider {
    data_dir: Option<PathBuf>,
    include_subagents: bool,
}

impl GrokProvider {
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
        Ok(path::home_dir()?.join(".grok/sessions"))
    }
}

fn params(event: &Value) -> &Value {
    event.get("params").unwrap_or(event)
}

fn timestamp(event: &Value) -> Option<DateTime<Utc>> {
    params(event)["_meta"]["agentTimestampMs"]
        .as_i64()
        .and_then(DateTime::from_timestamp_millis)
        .or_else(|| {
            event["timestamp"]
                .as_f64()
                .and_then(parse_timestamp_seconds)
        })
}

async fn replay(path: &Path) -> Result<Vec<Value>> {
    let mut reader = JsonlReader::open(path).await?;
    let mut events = Vec::new();
    let mut starts = Vec::new();
    let mut in_user = false;
    let mut previous = None;
    let mut marked = false;
    while let Some(event) = reader.next::<Value>().await? {
        let update = &params(&event)["update"];
        let kind = update["sessionUpdate"].as_str();
        if event["method"] == "_x.ai/session/update" && kind == Some("rewind_marker") {
            if let Some(target) = update["target_prompt_index"]
                .as_u64()
                .and_then(|v| usize::try_from(v).ok())
            {
                if target < starts.len() {
                    events.truncate(starts[target]);
                    starts.truncate(target);
                }
            }
            in_user = false;
            previous = None;
            events.push(event);
            continue;
        }
        let index = update["_meta"]["promptIndex"].as_u64();
        let is_user = event["method"].as_str().unwrap_or("session/update") == "session/update"
            && kind == Some("user_message_chunk")
            && update["_meta"]["hostTurn"] != true;
        if is_user {
            marked |= index.is_some();
            if (!in_user || (marked && index != previous)) && (!marked || index.is_some()) {
                starts.push(events.len());
            }
        }
        in_user = is_user;
        previous = if is_user { index } else { None };
        events.push(event);
    }
    Ok(events)
}

#[async_trait]
impl Provider for GrokProvider {
    fn name(&self) -> &str {
        "grok"
    }

    fn has_history(&self) -> bool {
        self.data_dir().is_ok_and(|dir| dir.is_dir())
    }

    async fn parse_session(&self, path: &Path) -> Result<ChatSession> {
        let (session, _) = self.parse_grok_file(path).await?;
        Ok(session)
    }

    async fn parse_sessions(
        &self,
        path: &Path,
        session_id: Option<&str>,
    ) -> Result<Vec<Result<ChatSession>>> {
        let (session, is_subagent) = self.parse_grok_file(path).await?;
        Ok(single_session_result(
            (self.include_subagents || !is_subagent).then_some(session),
            session_id,
        ))
    }

    async fn select_source_paths(&self, paths: Vec<PathBuf>) -> Result<Vec<PathBuf>> {
        let mut selected = Vec::new();
        for path in paths {
            if path.file_name().is_none_or(|n| n != "updates.jsonl") {
                continue;
            }
            if !self.include_subagents && is_subagent_updates_path(&path).await {
                continue;
            }
            selected.push(path);
        }
        Ok(selected)
    }

    async fn get_all_sessions(&self, project: &Path) -> Result<Vec<PathBuf>> {
        discover(&self.data_dir()?, Some(project), self.include_subagents).await
    }

    async fn get_all_local_sessions(&self) -> Result<Vec<PathBuf>> {
        discover(&self.data_dir()?, None, self.include_subagents).await
    }
}

impl GrokProvider {
    async fn parse_grok_file(&self, path: &Path) -> Result<(ChatSession, bool)> {
        let summary_path = path.with_file_name("summary.json");
        let summary: Option<Value> = if summary_path.is_file() {
            Some(serde_json::from_slice(
                &tokio::fs::read(&summary_path).await?,
            )?)
        } else {
            None
        };
        let events = replay(path).await?;
        let id = summary
            .as_ref()
            .and_then(|s| s["info"]["id"].as_str())
            .filter(|id| !id.is_empty())
            .or_else(|| {
                events.iter().find_map(|event| {
                    params(event)["sessionId"]
                        .as_str()
                        .filter(|id| !id.is_empty())
                })
            })
            .or_else(|| {
                path.parent()
                    .and_then(|p| p.file_name())
                    .and_then(|n| n.to_str())
                    .filter(|s| !s.is_empty())
            })
            .ok_or_else(|| WaylogError::Internal("Grok summary session ID is missing".into()))?
            .to_string();

        let is_subagent = summary.as_ref().is_some_and(|s| {
            s["session_kind"]
                .as_str()
                .is_some_and(|k| k.starts_with("subagent"))
        });

        let mut messages: Vec<ChatMessage> = Vec::new();
        let mut previous: Option<(MessageRole, Value, Value)> = None;
        let mut model = None;
        // Coalesce multiple ACP `tool_call_update` notifications for the same `toolCallId`
        // into one final result record so pairing matches the completed output.
        let mut tool_updates: HashMap<String, (usize, serde_json::Map<String, Value>)> =
            HashMap::new();

        if self.include_subagents || !is_subagent {
            for event in events {
                let p = params(&event);
                let update = &p["update"];
                let meta = &update["_meta"];
                if p["sessionId"].as_str().is_some_and(|other| other != id) {
                    continue;
                }
                let kind = update["sessionUpdate"].as_str().unwrap_or_default();
                if kind == "rewind_marker" {
                    previous = None;
                    model = None;
                    tool_updates.clear();
                    continue;
                }
                if event["method"].as_str().unwrap_or("session/update") != "session/update" {
                    previous = None;
                    continue;
                }
                let role = match kind {
                    "user_message_chunk" => MessageRole::User,
                    "agent_message_chunk" => MessageRole::Assistant(AssistantOutput::Message),
                    "agent_thought_chunk" => MessageRole::Assistant(AssistantOutput::Reasoning),
                    _ => {
                        previous = None;
                        if kind == "tool_call" {
                            let mut payload = update.clone();
                            let call_id = payload
                                .as_object_mut()
                                .and_then(|obj| {
                                    let id = obj.remove("toolCallId");
                                    if let Some(ref id_val) = id {
                                        obj.insert("call_id".into(), id_val.clone());
                                    }
                                    obj.insert("type".into(), Value::String("tool_call".into()));
                                    id.and_then(|v| v.as_str().map(str::to_string))
                                })
                                .filter(|id| !id.is_empty());
                            if let Some(call_id) = call_id {
                                tool_updates.remove(&call_id);
                            }
                            let mut message = ChatMessage::tool(timestamp(&event), payload);
                            message.metadata.model = model.clone();
                            messages.push(message);
                        } else if kind == "tool_call_update" {
                            let mut update_obj = update.as_object().cloned().unwrap_or_default();
                            let call_id = update_obj
                                .remove("toolCallId")
                                .and_then(|v| v.as_str().map(str::to_string))
                                .filter(|s| !s.is_empty());
                            if let Some(ref cid) = call_id {
                                update_obj.insert("call_id".into(), Value::String(cid.clone()));
                            }
                            update_obj.insert("type".into(), Value::String("tool_result".into()));
                            let ts = timestamp(&event);

                            if let Some(cid) = call_id {
                                if let Some((msg_index, merged)) = tool_updates.get_mut(&cid) {
                                    for (key, value) in update_obj {
                                        if !value.is_null() {
                                            merged.insert(key, value);
                                        }
                                    }
                                    let mut message =
                                        ChatMessage::tool(ts, Value::Object(merged.clone()));
                                    message.metadata.model = model.clone();
                                    messages[*msg_index] = message;
                                } else {
                                    let mut message =
                                        ChatMessage::tool(ts, Value::Object(update_obj.clone()));
                                    message.metadata.model = model.clone();
                                    let msg_index = messages.len();
                                    messages.push(message);
                                    tool_updates.insert(cid, (msg_index, update_obj));
                                }
                            } else {
                                let mut message = ChatMessage::tool(ts, Value::Object(update_obj));
                                message.metadata.model = model.clone();
                                messages.push(message);
                            }
                        }
                        continue;
                    }
                };
                if role == MessageRole::User {
                    if let Some(recorded_model) = meta["modelId"].as_str().filter(|s| !s.is_empty())
                    {
                        model = Some(recorded_model.to_string());
                    }
                }
                let hidden_prompt = p["_meta"]["promptId"].as_str().is_some_and(|id| {
                    [
                        "task-completed-",
                        "subagent-completed-",
                        "workflow-completed-",
                        "notifications-",
                        "goal-summary-",
                        "goal-classifier-nudge-",
                    ]
                    .iter()
                    .any(|prefix| id.starts_with(prefix))
                });
                if hidden_prompt
                    || meta["hostTurn"] == true
                    || meta["hideFromScrollback"] == true
                    || update["content"]["_meta"]["bash_command"].as_bool() == Some(true)
                {
                    previous = None;
                    continue;
                }
                let content = &update["content"];
                if content["type"] != "text" {
                    continue;
                }
                let Some(text) = content["_meta"]["displayText"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .or_else(|| content["text"].as_str())
                else {
                    continue;
                };
                if text.is_empty() {
                    continue;
                }
                let key = (
                    role,
                    meta["promptIndex"].clone(),
                    p["_meta"]["promptId"].clone(),
                );
                if previous.as_ref() == Some(&key) {
                    messages.last_mut().unwrap().content.push_str(text);
                } else {
                    messages.push(ChatMessage {
                        timestamp: timestamp(&event),
                        role,
                        content: text.to_string(),
                        metadata: MessageMetadata {
                            model: if role == MessageRole::User {
                                None
                            } else {
                                model.clone()
                            },
                            ..Default::default()
                        },
                    });
                }
                previous = Some(key);
            }
        }
        let (first, last) = message_time_range(&messages);
        Ok((
            ChatSession {
                session_id: id,
                provider: self.name().into(),
                project_path: summary
                    .as_ref()
                    .and_then(|s| s["info"]["cwd"].as_str())
                    .map(PathBuf::from)
                    .unwrap_or_default(),
                started_at: summary
                    .as_ref()
                    .and_then(|s| s["created_at"].as_str())
                    .and_then(parse_rfc3339)
                    .or(first),
                updated_at: last,
                messages,
            },
            is_subagent,
        ))
    }
}

async fn is_subagent_updates_path(path: &Path) -> bool {
    let summary_path = path.with_file_name("summary.json");
    let Ok(bytes) = tokio::fs::read(&summary_path).await else {
        return false;
    };
    let Ok(summary) = serde_json::from_slice::<Value>(&bytes) else {
        return false;
    };
    summary["session_kind"]
        .as_str()
        .is_some_and(|k| k.starts_with("subagent"))
}

async fn discover(
    root: &Path,
    project: Option<&Path>,
    include_subagents: bool,
) -> Result<Vec<PathBuf>> {
    if !root.is_dir() {
        return Ok(Vec::new());
    }
    let mut paths = Vec::new();
    for entry in walkdir::WalkDir::new(root).min_depth(3).max_depth(3) {
        let entry = entry.map_err(|e| WaylogError::Io(std::io::Error::other(e)))?;
        if !entry.file_type().is_file() || entry.file_name() != "updates.jsonl" {
            continue;
        }
        let summary: Value =
            match tokio::fs::read(entry.path().with_file_name("summary.json")).await {
                Ok(bytes) => match serde_json::from_slice(&bytes) {
                    Ok(summary) => summary,
                    Err(error) => {
                        tracing::warn!(%error, "Skipping malformed Grok discovery summary");
                        continue;
                    }
                },
                Err(error) => {
                    tracing::warn!(%error, "Skipping unreadable Grok discovery summary");
                    continue;
                }
            };
        if !include_subagents
            && summary["session_kind"]
                .as_str()
                .is_some_and(|k| k.starts_with("subagent"))
        {
            continue;
        }
        if let Some(target_project) = project {
            let Some(cwd) = summary["info"]["cwd"].as_str().filter(|s| !s.is_empty()) else {
                continue;
            };
            if !path::paths_equivalent(Path::new(cwd), target_project).await {
                continue;
            }
        }
        paths.push((
            entry
                .metadata()
                .map_err(|e| WaylogError::Io(std::io::Error::other(e)))?
                .modified()?,
            entry.path().to_path_buf(),
        ));
    }
    paths.sort_by_key(|(time, _)| std::cmp::Reverse(*time));
    Ok(paths.into_iter().map(|(_, p)| p).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn chunk(kind: &str, text: &str, index: u64) -> Value {
        json!({"method":"session/update","timestamp":1,"params":{"sessionId":"session","update":{"sessionUpdate":kind,"content":{"type":"text","text":text},"_meta":{"promptIndex":index,"modelId":"grok-model"}}}})
    }

    #[tokio::test]
    async fn joins_streams_preserves_reasoning_and_replays_rewind() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("updates.jsonl");
        std::fs::write(
            dir.path().join("summary.json"),
            json!({"info":{"id":"session","cwd":"/project"}}).to_string(),
        )
        .unwrap();
        let mut events = vec![
            chunk("user_message_chunk", "question ", 0),
            chunk("user_message_chunk", "  ", 0),
            chunk("agent_thought_chunk", "think", 0),
            chunk("agent_message_chunk", "answer ", 0),
            chunk("agent_message_chunk", "end  ", 0),
            chunk("user_message_chunk", "abandoned", 1),
        ];
        events.push(json!({"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"rewind_marker","target_prompt_index":1}}}));
        events.push(chunk("user_message_chunk", "replacement", 1));
        std::fs::write(
            &file,
            events
                .iter()
                .map(Value::to_string)
                .collect::<Vec<_>>()
                .join("\n"),
        )
        .unwrap();
        let s = GrokProvider::new().parse_session(&file).await.unwrap();
        assert_eq!(s.messages.len(), 4);
        assert_eq!(s.messages[0].content, "question   ");
        assert_eq!(s.messages[2].content, "answer end  ");
        assert_eq!(s.messages[3].content, "replacement");
        assert_eq!(s.messages[2].metadata.model.as_deref(), Some("grok-model"));
    }

    #[tokio::test]
    async fn coalesces_multiple_acp_tool_call_updates_and_handles_empty_display_text() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("updates.jsonl");
        // No summary.json: standalone --source updates.jsonl must fall back to sessionId.
        let mut user_with_empty_display = chunk("user_message_chunk", "run check", 0);
        user_with_empty_display["params"]["update"]["content"]["_meta"] =
            json!({"displayText": ""});
        let events = [
            user_with_empty_display,
            json!({"method":"session/update","timestamp":2,"params":{"sessionId":"session","update":{"sessionUpdate":"tool_call","toolCallId":"tc-1","title":"run_shell","rawInput":{"cmd":"ls"}}}}),
            json!({"method":"session/update","timestamp":3,"params":{"sessionId":"session","update":{"sessionUpdate":"tool_call_update","toolCallId":"tc-1","status":"in_progress"}}}),
            json!({"method":"session/update","timestamp":4,"params":{"sessionId":"session","update":{"sessionUpdate":"tool_call_update","toolCallId":"tc-1","status":"completed","rawOutput":"Cargo.toml"}}}),
        ];
        std::fs::write(
            &file,
            events
                .iter()
                .map(Value::to_string)
                .collect::<Vec<_>>()
                .join("\n"),
        )
        .unwrap();

        let session = GrokProvider::new().parse_session(&file).await.unwrap();
        assert_eq!(session.session_id, "session");
        assert_eq!(session.messages[0].content, "run check");

        let exported: Value =
            serde_json::from_str(&crate::exporter::json::generate(&session, true).unwrap())
                .unwrap();
        let parts = exported["turns"][1]["parts"].as_array().unwrap();
        assert_eq!(parts.len(), 1);
        assert_eq!(parts[0]["kind"], "tool");
        assert_eq!(parts[0]["tool_name"], "run_shell");
        assert_eq!(parts[0]["result"], "Cargo.toml");
        assert_eq!(parts[0]["is_error"], false);
        assert_eq!(parts[0]["tool_call_id"], "tc-1");
    }

    #[tokio::test]
    async fn omitted_media_does_not_split_text_within_one_prompt() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("updates.jsonl");
        std::fs::write(
            dir.path().join("summary.json"),
            json!({"info":{"id":"session"}}).to_string(),
        )
        .unwrap();
        let mut image = chunk("user_message_chunk", "", 0);
        image["params"]["update"]["content"] = json!({"type":"image","data":"fixture"});
        let events = [
            chunk("user_message_chunk", "inspect ", 0),
            image,
            chunk("user_message_chunk", "this image  ", 0),
            chunk("agent_thought_chunk", "checking", 0),
            chunk("agent_message_chunk", "answer", 0),
            chunk("user_message_chunk", "next prompt", 1),
        ];
        std::fs::write(
            &file,
            events
                .iter()
                .map(Value::to_string)
                .collect::<Vec<_>>()
                .join("\n"),
        )
        .unwrap();
        let session = GrokProvider::new().parse_session(&file).await.unwrap();
        assert_eq!(session.messages.len(), 4);
        assert_eq!(session.messages[0].content, "inspect this image  ");
        assert_eq!(
            session.messages[1].role,
            MessageRole::Assistant(AssistantOutput::Reasoning)
        );
        assert_eq!(session.messages[3].content, "next prompt");
    }

    #[tokio::test]
    async fn rewind_resets_model_and_hidden_echo_advances_model() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("updates.jsonl");
        std::fs::write(
            dir.path().join("summary.json"),
            json!({"info":{"id":"session"}}).to_string(),
        )
        .unwrap();
        let mut hidden = chunk("user_message_chunk", "hidden", 1);
        hidden["params"]["_meta"] = json!({"promptId":"task-completed-job"});
        hidden["params"]["update"]["_meta"]["modelId"] = json!("new-model");
        let events = vec![
            chunk("user_message_chunk", "first", 0),
            chunk("agent_message_chunk", "old", 0),
            chunk("user_message_chunk", "abandoned", 1),
            json!({"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"rewind_marker","target_prompt_index":1}}}),
            {
                let mut v = chunk("agent_message_chunk", "unattributed", 1);
                v["params"]["update"]["_meta"]
                    .as_object_mut()
                    .unwrap()
                    .remove("modelId");
                v
            },
            hidden,
            chunk("agent_message_chunk", "new", 2),
        ];
        std::fs::write(
            &file,
            events
                .iter()
                .map(Value::to_string)
                .collect::<Vec<_>>()
                .join("\n"),
        )
        .unwrap();
        let session = GrokProvider::new().parse_session(&file).await.unwrap();
        assert_eq!(session.messages.len(), 4);
        assert_eq!(session.messages[2].content, "unattributed");
        assert!(session.messages[2].metadata.model.is_none());
        assert_eq!(
            session.messages[3].metadata.model.as_deref(),
            Some("new-model")
        );
    }

    #[tokio::test]
    async fn directory_source_ignores_summary_and_keeps_updates() {
        let paths = vec![
            PathBuf::from("a/summary.json"),
            PathBuf::from("a/updates.jsonl"),
            PathBuf::from("a/chat_history.jsonl"),
        ];
        assert_eq!(
            GrokProvider::new()
                .select_source_paths(paths)
                .await
                .unwrap(),
            vec![PathBuf::from("a/updates.jsonl")]
        );
    }

    #[tokio::test]
    async fn rewind_to_zero_returns_same_empty_identity() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("updates.jsonl");
        std::fs::write(
            dir.path().join("summary.json"),
            json!({"info":{"id":"session"}}).to_string(),
        )
        .unwrap();
        std::fs::write(&file,format!("{}\n{}\n",chunk("user_message_chunk","old",0),json!({"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"rewind_marker","target_prompt_index":0}}}))).unwrap();
        let s = GrokProvider::new().parse_session(&file).await.unwrap();
        assert_eq!(s.session_id, "session");
        assert!(s.messages.is_empty());
        assert!(s.started_at.is_none());
    }

    #[tokio::test]
    async fn discovers_all_local_sessions_across_projects_excluding_subagents() {
        let dir = tempfile::tempdir().unwrap();
        let sess_a = dir.path().join("bucket-a/sess-a");
        let sess_b = dir.path().join("bucket-b/sess-b");
        let subagent = dir.path().join("bucket-b/subagent");
        let malformed = dir.path().join("bucket-b/malformed");
        for path in [&sess_a, &sess_b, &subagent, &malformed] {
            std::fs::create_dir_all(path).unwrap();
            std::fs::write(path.join("updates.jsonl"), "").unwrap();
        }
        std::fs::write(
            sess_a.join("summary.json"),
            json!({"info":{"id":"a","cwd":"/project-a"}}).to_string(),
        )
        .unwrap();
        std::fs::write(
            sess_b.join("summary.json"),
            json!({"info":{"id":"b","cwd":"/project-b"}}).to_string(),
        )
        .unwrap();
        std::fs::write(
            subagent.join("summary.json"),
            json!({"info":{"id":"sub","cwd":"/project-b"},"session_kind":"subagent_task"})
                .to_string(),
        )
        .unwrap();
        std::fs::write(malformed.join("summary.json"), "{invalid").unwrap();
        std::fs::write(sess_a.join("chat_history.jsonl"), "").unwrap();

        let provider = GrokProvider::with_data_dir(dir.path().to_path_buf());
        let project_a_sessions = provider
            .get_all_sessions(Path::new("/project-a"))
            .await
            .unwrap();
        assert_eq!(project_a_sessions, vec![sess_a.join("updates.jsonl")]);

        let all_sessions = provider.get_all_local_sessions().await.unwrap();
        assert_eq!(all_sessions.len(), 2);
        assert!(all_sessions.contains(&sess_a.join("updates.jsonl")));
        assert!(all_sessions.contains(&sess_b.join("updates.jsonl")));

        let with_subagents = GrokProvider::with_data_dir(dir.path().to_path_buf())
            .with_include_subagents(true)
            .get_all_local_sessions()
            .await
            .unwrap();
        assert_eq!(with_subagents.len(), 3);

        let missing = GrokProvider::with_data_dir(dir.path().join("missing"));
        assert!(missing.get_all_local_sessions().await.unwrap().is_empty());
    }
}
