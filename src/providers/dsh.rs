use super::base::*;
use super::jsonl::parse_jsonl_bytes;
use crate::error::{Result, WaylogError};
use crate::utils::path;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::Value;
use std::collections::HashMap;
use std::io::{BufRead, Read};
use std::path::{Path, PathBuf};

pub struct DshProvider {
    data_dir: Option<PathBuf>,
    include_subagents: bool,
}

impl DshProvider {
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
        Ok(path::home_dir()?.join(".dsh/sessions"))
    }
}

fn generation(name: &str) -> Option<u64> {
    let name = name.strip_suffix(".zstd").unwrap_or(name);
    if name == "session.jsonl" {
        return Some(0);
    }
    let version = name.strip_prefix("session.v")?.strip_suffix(".jsonl")?;
    if version.starts_with('0') || !version.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    version
        .parse::<u64>()
        .ok()
        .filter(|v| *v <= 9_007_199_254_740_991)
}

fn time(v: &Value) -> Option<DateTime<Utc>> {
    parse_timestamp_value(Some(v))
}

fn model(v: &Value) -> Option<String> {
    let m = v.get("model")?.as_str().filter(|s| !s.is_empty())?;
    Some(
        match v
            .get("provider")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            Some(p) => format!("{p}/{m}"),
            None => m.to_string(),
        },
    )
}

fn blocks(
    content: &Value,
    role: MessageRole,
    timestamp: Option<DateTime<Utc>>,
    model: Option<String>,
) -> Vec<ChatMessage> {
    if let Some(text) = content.as_str() {
        if text.is_empty() {
            return Vec::new();
        }
        return vec![ChatMessage {
            timestamp,
            role,
            content: text.to_string(),
            metadata: MessageMetadata {
                model,
                ..Default::default()
            },
        }];
    }
    let Some(items) = content.as_array() else {
        return Vec::new();
    };
    let exported: Vec<_> = items
        .iter()
        .filter(|v| {
            v.get("text")
                .and_then(Value::as_str)
                .is_some_and(|t| !t.is_empty())
                || is_tool_payload(v)
        })
        .cloned()
        .collect();
    join_consecutive_text(exported, &["text"])
        .into_iter()
        .map(|item| {
            let mut message = if is_tool_payload(&item) {
                ChatMessage::tool(timestamp, item)
            } else {
                ChatMessage {
                    timestamp,
                    role: if item["type"] == "reasoning" {
                        MessageRole::Assistant(AssistantOutput::Reasoning)
                    } else {
                        role
                    },
                    content: item["text"].as_str().unwrap_or_default().to_string(),
                    metadata: MessageMetadata::default(),
                }
            };
            message.metadata.model = model.clone();
            message
        })
        .collect()
}

fn artifact_bytes(path: &Path) -> Result<Vec<u8>> {
    let file = std::fs::File::open(path)?;
    let mut reader: Box<dyn Read> = if path.extension().is_some_and(|v| v == "zstd") {
        Box::new(zstd::stream::read::Decoder::new(file)?)
    } else {
        Box::new(file)
    };
    let mut bytes = Vec::new();
    // Complete earlier frames survive a torn final compressed frame. Other decoder errors fail.
    if let Err(error) = reader.read_to_end(&mut bytes) {
        if error.kind() != std::io::ErrorKind::UnexpectedEof || bytes.is_empty() {
            return Err(error.into());
        }
    }
    Ok(bytes)
}

fn read_events(path: &Path) -> Result<Vec<Value>> {
    let bytes = artifact_bytes(path)?;
    parse_jsonl_bytes(&bytes, path)
}

fn session_header(path: &Path) -> Result<Value> {
    let file = std::fs::File::open(path)?;
    let reader: Box<dyn Read> = if path.extension().is_some_and(|v| v == "zstd") {
        Box::new(zstd::stream::read::Decoder::new(file)?)
    } else {
        Box::new(file)
    };
    let mut reader = std::io::BufReader::new(reader);
    let mut buf = Vec::new();
    for _ in 0..32 {
        buf.clear();
        match reader.read_until(b'\n', &mut buf) {
            Ok(0) => break,
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => {
                if buf.is_empty() {
                    break;
                }
            }
            Err(error) => return Err(error.into()),
        }
        let Ok(line) = std::str::from_utf8(&buf) else {
            continue;
        };
        if let Ok(event) = serde_json::from_str::<Value>(line) {
            if event["type"] == "session" {
                return Ok(event);
            }
        }
    }
    Err(WaylogError::Internal(
        "DSH session header is missing".into(),
    ))
}

#[async_trait]
impl Provider for DshProvider {
    fn name(&self) -> &str {
        "dsh"
    }

    fn has_history(&self) -> bool {
        self.data_dir().is_ok_and(|dir| dir.is_dir())
    }

    async fn parse_session(&self, path: &Path) -> Result<ChatSession> {
        let (session, _) = self.parse_dsh_file(path)?;
        Ok(session)
    }

    async fn parse_sessions(
        &self,
        path: &Path,
        session_id: Option<&str>,
    ) -> Result<Vec<Result<ChatSession>>> {
        let (session, is_subagent) = self.parse_dsh_file(path)?;
        Ok(single_session_result(
            (self.include_subagents || !is_subagent).then_some(session),
            session_id,
        ))
    }

    async fn select_source_paths(&self, paths: Vec<PathBuf>) -> Result<Vec<PathBuf>> {
        let generations = selected_generations(paths)?;
        if self.include_subagents {
            return Ok(generations);
        }
        Ok(generations
            .into_iter()
            .filter(|path| {
                !session_header(path)
                    .ok()
                    .is_some_and(|header| header["origin"] == "subagent")
            })
            .collect())
    }

    async fn get_all_sessions(&self, project: &Path) -> Result<Vec<PathBuf>> {
        discover(&self.data_dir()?, Some(project), self.include_subagents).await
    }

    async fn get_all_local_sessions(&self) -> Result<Vec<PathBuf>> {
        discover(&self.data_dir()?, None, self.include_subagents).await
    }
}

impl DshProvider {
    fn parse_dsh_file(&self, path: &Path) -> Result<(ChatSession, bool)> {
        let events = read_events(path)?;
        let mut surface: Vec<(usize, &Value)> = Vec::new();
        let mut models = Vec::with_capacity(events.len());
        let mut request_model = None;
        for (index, event) in events.iter().enumerate() {
            if event["type"] == "request/header" {
                request_model = model(&event["data"]["header"]["config"]);
            }
            models.push(request_model.clone());
            if !matches!(
                event["type"].as_str(),
                Some(
                    "user/message"
                        | "assistant/message"
                        | "tool/result"
                        | "system/message"
                        | "developer/message"
                )
            ) {
                continue;
            }
            if event["surfaceOp"]["op"] == "replace" {
                let Some(start_seq) = event["surfaceOp"]["startSeq"].as_i64() else {
                    return Err(WaylogError::Internal(
                        "Invalid DSH surface replacement range".into(),
                    ));
                };
                let Some(end_seq) = event["surfaceOp"]["endSeq"].as_i64() else {
                    return Err(WaylogError::Internal(
                        "Invalid DSH surface replacement range".into(),
                    ));
                };
                if start_seq > end_seq {
                    return Err(WaylogError::Internal(
                        "Invalid DSH surface replacement range".into(),
                    ));
                }
                let first_match = surface.iter().position(|old| {
                    old.1["seq"]
                        .as_i64()
                        .is_some_and(|s| s >= start_seq && s <= end_seq)
                });
                if let Some(insert_at) = first_match {
                    // Remove only records whose seq is actually inside [start_seq, end_seq]
                    // so earlier replacements with higher seq values are not collateral casualties.
                    surface.retain(|old| {
                        !old.1["seq"]
                            .as_i64()
                            .is_some_and(|s| s >= start_seq && s <= end_seq)
                    });
                    surface.insert(insert_at.min(surface.len()), (index, event));
                } else {
                    let insert_at = surface
                        .iter()
                        .position(|old| old.1["seq"].as_i64().is_some_and(|s| s > end_seq))
                        .unwrap_or(surface.len());
                    surface.insert(insert_at, (index, event));
                }
            } else {
                surface.push((index, event));
            }
        }
        let header = events
            .iter()
            .find(|v| v["type"] == "session")
            .ok_or_else(|| WaylogError::Internal("DSH session header is missing".into()))?;
        let id = header["id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| WaylogError::Internal("DSH session ID is missing".into()))?;
        let is_subagent = header["origin"] == "subagent";
        let mut messages = Vec::new();
        if self.include_subagents || !is_subagent {
            for (index, event) in surface {
                let data = &event["data"];
                let timestamp = time(&event["time"]);
                match event["type"].as_str() {
                    // System/developer prompts are internal harness instructions not shown in the DSH UI.
                    Some("system/message" | "developer/message") => {}
                    Some("user/message") => {
                        if data["source"].is_object() && data["source"]["kind"] != "user" {
                            continue;
                        }
                        messages.extend(blocks(
                            &data["content"],
                            MessageRole::User,
                            timestamp,
                            None,
                        ));
                    }
                    Some("assistant/message") => {
                        let native = &data["message"];
                        let mut output = blocks(
                            &native["content"],
                            MessageRole::Assistant(AssistantOutput::Message),
                            timestamp,
                            model(&native["source"]).or_else(|| models[index].clone()),
                        );
                        if let Some(first) = output.first_mut() {
                            if let Some(usage) = data.get("usage").and_then(Value::as_object) {
                                first.metadata.tokens = TokenUsage::non_zero(
                                    usage
                                        .get("inputTokens")
                                        .and_then(Value::as_u64)
                                        .unwrap_or(0),
                                    usage
                                        .get("outputTokens")
                                        .and_then(Value::as_u64)
                                        .unwrap_or(0),
                                    usage
                                        .get("cacheReadTokens")
                                        .and_then(Value::as_u64)
                                        .unwrap_or(0),
                                );
                            }
                        }
                        messages.extend(output);
                    }
                    Some("tool/result") => {
                        let mut payload = data["message"].clone();
                        if let Some(object) = payload.as_object_mut() {
                            object.insert("type".into(), Value::String("tool_result".into()));
                            if let Some(id) = object.remove("toolCallId") {
                                object.insert("tool_use_id".into(), id);
                            }
                        }
                        messages.push(ChatMessage::tool(timestamp, payload));
                    }
                    _ => {}
                }
            }
        }
        let (first, last) = message_time_range(&messages);
        Ok((
            ChatSession {
                session_id: id.into(),
                provider: self.name().into(),
                project_path: header["cwd"]
                    .as_str()
                    .map(PathBuf::from)
                    .unwrap_or_default(),
                started_at: time(&header["createdAt"]).or(first),
                updated_at: last,
                messages,
            },
            is_subagent,
        ))
    }
}

async fn discover(
    root: &Path,
    project: Option<&Path>,
    include_subagents: bool,
) -> Result<Vec<PathBuf>> {
    if !root.is_dir() {
        return Ok(Vec::new());
    }
    let mut supplied = Vec::new();
    for entry in walkdir::WalkDir::new(root).min_depth(3).max_depth(3) {
        let entry = entry.map_err(|e| WaylogError::Io(std::io::Error::other(e)))?;
        if entry.file_type().is_file() {
            supplied.push(entry.into_path());
        }
    }
    let chosen = selected_generations(supplied)?;
    let mut paths = Vec::new();
    for session_path in chosen {
        let header = match session_header(&session_path) {
            Ok(header) => header,
            Err(error) => {
                tracing::warn!(path=%session_path.display(),%error,"Skipping unreadable DSH discovery candidate");
                continue;
            }
        };
        if !include_subagents && header["origin"] == "subagent" {
            continue;
        }
        if let Some(target_project) = project {
            let Some(cwd) = header["cwd"].as_str().filter(|s| !s.is_empty()) else {
                continue;
            };
            if !path::paths_equivalent(Path::new(cwd), target_project).await {
                continue;
            }
        }
        paths.push((std::fs::metadata(&session_path)?.modified()?, session_path));
    }
    paths.sort_by_key(|(time, _)| std::cmp::Reverse(*time));
    Ok(paths.into_iter().map(|(_, p)| p).collect())
}

fn selected_generations(paths: Vec<PathBuf>) -> Result<Vec<PathBuf>> {
    let mut chosen: HashMap<PathBuf, (u64, std::time::SystemTime, PathBuf)> = HashMap::new();
    for path in paths {
        let Some(version) = path
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(generation)
        else {
            continue;
        };
        let rank = (version, std::fs::metadata(&path)?.modified()?, path.clone());
        let parent = path.parent().unwrap_or(Path::new("")).to_path_buf();
        if chosen.get(&parent).is_none_or(|old| rank > *old) {
            chosen.insert(parent, rank);
        }
    }
    let mut selected: Vec<_> = chosen.into_values().map(|(_, _, path)| path).collect();
    selected.sort();
    Ok(selected)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn preserves_assembled_blocks_and_compressed_generations() {
        let dir = tempfile::tempdir().unwrap();
        let sessiondir = dir.path().join("project/session-id");
        std::fs::create_dir_all(&sessiondir).unwrap();
        let events = vec![
            json!({"type":"session","id":"own","cwd":"/project","createdAt":1}),
            json!({"type":"system/message","time":1,"data":{"message":{"content":[{"type":"text","text":"Internal system prompt"}]}}}),
            json!({"type":"developer/message","time":1,"data":{"message":{"content":[{"type":"text","text":"Internal developer prompt"}]}}}),
            json!({"type":"user/message","time":2,"data":{"content":[{"type":"text","text":"question  "}]}}),
            json!({"type":"assistant/message","time":3,"data":{"usage":{"inputTokens":10,"outputTokens":3,"cacheReadTokens":5},"message":{"source":{"provider":"deepseek","model":"v4"},"content":[{"type":"reasoning","text":"think"},{"type":"text","text":"answer  "},{"type":"tool-call","id":"c","name":"read"}]}}}),
        ];
        let text = events
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(sessiondir.join("session.jsonl"), "obsolete").unwrap();
        let path = sessiondir.join("session.v4.jsonl.zstd");
        std::fs::write(&path, zstd::stream::encode_all(text.as_bytes(), 1).unwrap()).unwrap();
        let provider = DshProvider::new();
        let s = provider.parse_session(&path).await.unwrap();
        assert_eq!(s.messages.len(), 4);
        assert_eq!(s.messages[1].metadata.tokens.as_ref().unwrap().cached, 5);
        assert!(s.messages[2].metadata.tokens.is_none());
        assert_eq!(s.messages[0].content, "question  ");
        assert_eq!(s.messages[2].content, "answer  ");
        assert_eq!(s.messages[2].metadata.model.as_deref(), Some("deepseek/v4"));
        assert_eq!(
            discover(dir.path(), Some(Path::new("/project")), false)
                .await
                .unwrap(),
            vec![path]
        );
    }

    #[tokio::test]
    async fn replacement_replays_surface_range_including_non_dialogue_bounds() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("session.jsonl");
        let events = vec![
            json!({"type":"session","id":"id"}),
            json!({"type":"request/header","seq":0,"data":{"header":{"config":{"provider":"deepseek","model":"v4"}}}}),
            json!({"type":"user/message","seq":1,"data":{"content":[{"type":"text","text":"old"}]}}),
            json!({"type":"assistant/message","seq":2,"data":{"message":{"content":[{"type":"tool-call","id":"call","name":"read","arguments":"{}"}]}}}),
            json!({"type":"tool/result","seq":3,"data":{"message":{"id":"result-message","toolCallId":"call","content":[{"type":"text","text":"result"}]}}}),
            // Range starts at seq 0 (request/header, not in dialogue surface) and covers seq 1.
            json!({"type":"user/message","seq":4,"surfaceOp":{"op":"replace","startSeq":0,"endSeq":1},"data":{"content":[{"type":"text","text":"replacement"}]}}),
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
        let session = DshProvider::new().parse_session(&file).await.unwrap();
        assert_eq!(session.messages[0].content, "replacement");
        assert_eq!(
            session.messages[1].metadata.tool_call_id.as_deref(),
            Some("call")
        );
        assert_eq!(
            session.messages[2].metadata.tool_call_id.as_deref(),
            Some("call")
        );

        // Consecutive replacements must not wipe records whose seq lies outside the target range.
        let chained = dir.path().join("chained.jsonl");
        let chained_events = vec![
            json!({"type":"session","id":"chained"}),
            json!({"type":"user/message","seq":1,"data":{"content":[{"type":"text","text":"m1"}]}}),
            json!({"type":"user/message","seq":2,"data":{"content":[{"type":"text","text":"m2"}]}}),
            json!({"type":"user/message","seq":3,"data":{"content":[{"type":"text","text":"m3"}]}}),
            json!({"type":"user/message","seq":4,"surfaceOp":{"op":"replace","startSeq":2,"endSeq":2},"data":{"content":[{"type":"text","text":"m4"}]}}),
            json!({"type":"user/message","seq":5,"surfaceOp":{"op":"replace","startSeq":1,"endSeq":3},"data":{"content":[{"type":"text","text":"m5"}]}}),
        ];
        std::fs::write(
            &chained,
            chained_events
                .iter()
                .map(Value::to_string)
                .collect::<Vec<_>>()
                .join("\n"),
        )
        .unwrap();
        let chained_session = DshProvider::new().parse_session(&chained).await.unwrap();
        let texts: Vec<&str> = chained_session
            .messages
            .iter()
            .map(|m| m.content.as_str())
            .collect();
        assert_eq!(texts, vec!["m5", "m4"]);
    }

    #[tokio::test]
    async fn discovery_ignores_children_and_unrelated_corruption_unless_subagents_enabled() {
        let dir = tempfile::tempdir().unwrap();
        for (name, text) in [
            (
                "valid",
                json!({"type":"session","id":"valid","cwd":"/project"}).to_string(),
            ),
            (
                "child",
                json!({"type":"session","id":"child","cwd":"/project","origin":"subagent"})
                    .to_string(),
            ),
            ("broken", "garbage".into()),
        ] {
            let path = dir.path().join("bucket").join(name);
            std::fs::create_dir_all(&path).unwrap();
            std::fs::write(path.join("session.jsonl"), text).unwrap();
        }
        let selected = discover(dir.path(), Some(Path::new("/project")), false)
            .await
            .unwrap();
        assert_eq!(
            selected,
            vec![dir.path().join("bucket/valid/session.jsonl")]
        );
        let with_subagents = discover(dir.path(), Some(Path::new("/project")), true)
            .await
            .unwrap();
        assert_eq!(with_subagents.len(), 2);
    }

    #[tokio::test]
    async fn discovers_all_local_generations_across_projects_excluding_subagents() {
        let dir = tempfile::tempdir().unwrap();
        let sess_a = dir.path().join("bucket-a/sess-a");
        let sess_b = dir.path().join("bucket-b/sess-b");
        let sub = dir.path().join("bucket-b/child");
        let broken = dir.path().join("bucket-b/broken");
        for path in [&sess_a, &sess_b, &sub, &broken] {
            std::fs::create_dir_all(path).unwrap();
        }
        std::fs::write(
            sess_a.join("session.jsonl"),
            json!({"type":"session","id":"a-old","cwd":"/project-a"}).to_string(),
        )
        .unwrap();
        let chosen_a = sess_a.join("session.v2.jsonl");
        std::fs::write(
            &chosen_a,
            json!({"type":"session","id":"a","cwd":"/project-a"}).to_string(),
        )
        .unwrap();
        let chosen_b = sess_b.join("session.jsonl");
        std::fs::write(
            &chosen_b,
            json!({"type":"session","id":"b","cwd":"/project-b"}).to_string(),
        )
        .unwrap();
        std::fs::write(
            sub.join("session.jsonl"),
            json!({"type":"session","id":"child","cwd":"/project-b","origin":"subagent"})
                .to_string(),
        )
        .unwrap();
        std::fs::write(broken.join("session.jsonl"), "not-json").unwrap();

        let provider = DshProvider::with_data_dir(dir.path().to_path_buf());
        let sessions = provider.get_all_local_sessions().await.unwrap();
        assert_eq!(sessions.len(), 2);
        assert!(sessions.contains(&chosen_a));
        assert!(sessions.contains(&chosen_b));

        let missing = DshProvider::with_data_dir(dir.path().join("missing"));
        assert!(missing.get_all_local_sessions().await.unwrap().is_empty());
    }

    #[test]
    fn canonical_generation_names() {
        assert_eq!(generation("session.v12.jsonl.zstd"), Some(12));
        for n in [
            "session.v0.jsonl",
            "session.v01.jsonl",
            "session.v9007199254740992.jsonl",
        ] {
            assert_eq!(generation(n), None);
        }
    }
}
