use super::sqlite;
use crate::error::{Result, WaylogError};
use crate::providers::base::*;
use crate::utils::path;
use async_trait::async_trait;
use chrono::{DateTime, FixedOffset, NaiveDateTime, TimeZone, Utc};
use rusqlite::{Connection, OptionalExtension};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use tokio::fs;

const SUMMARY_PREFIX: &str = "<summary_content>";
const USER_INFO_PREFIX: &str = "<user_info>";

pub struct CursorCliProvider {
    data_dir: Option<PathBuf>,
    include_subagents: bool,
}

impl CursorCliProvider {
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
        Ok(path::home_dir()?.join(".cursor").join("chats"))
    }

    async fn discover_stores(&self, project_path: Option<&Path>) -> Result<Vec<PathBuf>> {
        let root = self.data_dir()?;
        if !root.is_dir() {
            return Ok(Vec::new());
        }

        let target_hashes = match project_path {
            Some(target) => Some(workspace_hashes(target).await),
            None => None,
        };

        let mut candidates = Vec::new();
        let mut ws_entries = fs::read_dir(&root).await?;
        while let Some(ws_entry) = ws_entries.next_entry().await? {
            if !ws_entry.file_type().await?.is_dir() {
                continue;
            }
            let ws_name = ws_entry.file_name().to_string_lossy().into_owned();
            let hash_matches = target_hashes
                .as_ref()
                .is_none_or(|hashes| hashes.contains(&ws_name));

            let mut session_entries = fs::read_dir(ws_entry.path()).await?;
            while let Some(session_entry) = session_entries.next_entry().await? {
                if !session_entry.file_type().await?.is_dir() {
                    continue;
                }
                let store_path = session_entry.path().join("store.db");
                if !store_path.is_file() {
                    continue;
                }

                if let Some(target) = project_path {
                    let meta_json = read_meta_json(&session_entry.path()).ok().flatten();
                    let cwd_matches = match meta_json
                        .as_ref()
                        .and_then(|m| m.get("cwd").and_then(Value::as_str))
                        .filter(|s| !s.is_empty())
                    {
                        Some(cwd) => path::paths_equivalent(Path::new(cwd), target).await,
                        None => hash_matches,
                    };
                    if !cwd_matches && !hash_matches {
                        continue;
                    }
                }

                if !self.include_subagents {
                    match is_subagent_store(&store_path) {
                        Ok(true) => continue,
                        Ok(false) => {}
                        Err(error) => {
                            tracing::warn!(
                                path = %store_path.display(),
                                %error,
                                "Skipping unreadable Cursor CLI discovery candidate"
                            );
                            continue;
                        }
                    }
                }

                let modified = fs::metadata(&store_path)
                    .await
                    .and_then(|m| m.modified())
                    .ok();
                if let Some(modified) = modified {
                    candidates.push((store_path, modified));
                }
            }
        }

        candidates.sort_by_key(|candidate| std::cmp::Reverse(candidate.1));
        Ok(candidates.into_iter().map(|(path, _)| path).collect())
    }
}

#[async_trait]
impl Provider for CursorCliProvider {
    fn name(&self) -> &str {
        "cursor-cli"
    }

    async fn find_session(&self, project_path: &Path, session_id: &str) -> Result<Option<PathBuf>> {
        let root = self.data_dir()?;
        if !root.is_dir() {
            return Ok(None);
        }
        for hash in workspace_hashes(project_path).await {
            let store = root.join(hash).join(session_id).join("store.db");
            if store.is_file() {
                if !self.include_subagents && is_subagent_store(&store).unwrap_or(false) {
                    return Ok(None);
                }
                return Ok(Some(store));
            }
        }
        for store in self.discover_stores(Some(project_path)).await? {
            if session_id_from_store_path(&store) == Some(session_id) {
                return Ok(Some(store));
            }
        }
        Ok(None)
    }

    async fn get_all_sessions(&self, project_path: &Path) -> Result<Vec<PathBuf>> {
        self.discover_stores(Some(project_path)).await
    }

    async fn get_all_local_sessions(&self) -> Result<Vec<PathBuf>> {
        self.discover_stores(None).await
    }

    async fn select_source_paths(&self, paths: Vec<PathBuf>) -> Result<Vec<PathBuf>> {
        let mut selected = Vec::new();
        for path in paths {
            if path.file_name().and_then(|n| n.to_str()) != Some("store.db") {
                continue;
            }
            if !self.include_subagents && is_subagent_store(&path).unwrap_or(false) {
                continue;
            }
            selected.push(path);
        }
        Ok(selected)
    }

    async fn parse_session(&self, file_path: &Path) -> Result<ChatSession> {
        let (session, _) = self.parse_store(file_path)?;
        Ok(session)
    }

    async fn parse_sessions(
        &self,
        file_path: &Path,
        session_id: Option<&str>,
    ) -> Result<Vec<Result<ChatSession>>> {
        let (session, is_subagent) = self.parse_store(file_path)?;
        Ok(single_session_result(
            (self.include_subagents || !is_subagent).then_some(session),
            session_id,
        ))
    }

    fn has_history(&self) -> bool {
        self.data_dir().is_ok_and(|dir| dir.is_dir())
    }
}

impl CursorCliProvider {
    fn parse_store(&self, file_path: &Path) -> Result<(ChatSession, bool)> {
        let session_dir = file_path.parent().unwrap_or_else(|| Path::new(""));
        let session_id = session_id_from_store_path(file_path)
            .unwrap_or("unknown")
            .to_string();
        let meta_json = read_meta_json(session_dir).unwrap_or_else(|error| {
            tracing::warn!(
                %error,
                path = %session_dir.join("meta.json").display(),
                "Could not read optional Cursor CLI meta.json"
            );
            None
        });

        let connection = sqlite::open_readonly(file_path).map_err(database_error)?;
        connection.execute_batch("BEGIN").map_err(database_error)?;

        let meta0 = read_meta0(&connection)?;
        let is_subagent = meta0.get("subagentInfo").is_some_and(|v| !v.is_null());

        let mut store = BlobStore::new(&connection);
        let root_id = meta0
            .get("latestRootBlobId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_ascii_lowercase);

        let latest_refs = match root_id.as_deref() {
            Some(id) => {
                let root_data = store.data(id)?.ok_or_else(|| {
                    WaylogError::Internal(format!(
                        "Cursor CLI store missing latestRootBlobId blob {id}"
                    ))
                })?;
                decode_root_refs(&root_data)?
            }
            None => Vec::new(),
        };

        let mut messages = Vec::new();
        if (self.include_subagents || !is_subagent) && !latest_refs.is_empty() {
            let segments = build_segments(&mut store, &session_id, &latest_refs)?;
            for segment in segments {
                for blob_ref in segment.refs {
                    let Some(message) = store.message(&blob_ref)?.cloned() else {
                        continue;
                    };
                    let blob_model = message
                        .pointer("/providerOptions/cursor/modelName")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .or_else(|| segment.model.clone());
                    match message.get("role").and_then(Value::as_str) {
                        Some("user") => {
                            if let Some((text, ts)) = extract_human_turn(&message) {
                                messages.push(ChatMessage {
                                    timestamp: ts,
                                    role: MessageRole::User,
                                    content: text,
                                    metadata: MessageMetadata::default(),
                                });
                            }
                        }
                        Some("assistant") => {
                            messages.extend(parse_assistant_blob(&message, blob_model));
                        }
                        Some("tool") => {
                            messages.extend(parse_tool_blob(&message, blob_model));
                        }
                        _ => {}
                    }
                }
            }
        }

        let workspace_hash = session_dir
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        let project_path = meta_json
            .as_ref()
            .and_then(|m| m.get("cwd").and_then(Value::as_str))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                extract_workspace_path(&mut store, &latest_refs, workspace_hash)
                    .ok()
                    .flatten()
                    .map(PathBuf::from)
            })
            .unwrap_or_default();

        let (first, last) = message_time_range(&messages);
        let started_at = meta_json
            .as_ref()
            .and_then(|m| parse_timestamp_value(m.get("createdAtMs")))
            .or_else(|| parse_timestamp_value(meta0.get("createdAt")))
            .or(first);
        let updated_at = meta_json
            .as_ref()
            .and_then(|m| parse_timestamp_value(m.get("updatedAtMs")))
            .or(last)
            .or(started_at);

        Ok((
            ChatSession {
                session_id,
                provider: self.name().to_string(),
                project_path,
                started_at,
                updated_at,
                messages,
            },
            is_subagent,
        ))
    }
}

fn database_error(error: rusqlite::Error) -> WaylogError {
    WaylogError::Internal(format!("Cursor CLI database: {error}"))
}

fn session_id_from_store_path(store_path: &Path) -> Option<&str> {
    store_path
        .parent()
        .and_then(|dir| dir.file_name())
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
}

async fn workspace_hashes(project_path: &Path) -> HashSet<String> {
    let mut hashes = HashSet::new();
    hashes.insert(md5_hex(project_path.to_string_lossy().as_bytes()));
    if let Ok(canonical) = fs::canonicalize(project_path).await {
        hashes.insert(md5_hex(canonical.to_string_lossy().as_bytes()));
    }
    hashes
}

fn is_subagent_store(store_path: &Path) -> Result<bool> {
    let connection = sqlite::open_readonly(store_path).map_err(database_error)?;
    let meta0 = read_meta0(&connection)?;
    Ok(meta0.get("subagentInfo").is_some_and(|v| !v.is_null()))
}

fn read_meta0(connection: &Connection) -> Result<Value> {
    let raw: Option<Vec<u8>> = connection
        .query_row(
            "SELECT CAST(value AS BLOB) FROM meta WHERE key = '0'",
            [],
            |row| row.get(0),
        )
        .optional()
        .map_err(database_error)?;
    let raw =
        raw.ok_or_else(|| WaylogError::Internal("Cursor CLI store has no meta row '0'".into()))?;
    let hex_str = std::str::from_utf8(&raw)
        .map_err(|e| WaylogError::Internal(format!("Cursor CLI meta row is not UTF-8: {e}")))?
        .trim();
    let decoded = decode_hex(hex_str)
        .ok_or_else(|| WaylogError::Internal("Cursor CLI meta row is not valid hex".into()))?;
    let meta0: Value = serde_json::from_slice(&decoded)?;
    if !meta0.is_object() {
        return Err(WaylogError::Internal(
            "Cursor CLI meta row '0' is not a JSON object".into(),
        ));
    }
    Ok(meta0)
}

fn read_meta_json(session_dir: &Path) -> Result<Option<Value>> {
    let meta_path = session_dir.join("meta.json");
    if !meta_path.is_file() {
        return Ok(None);
    }
    let bytes = std::fs::read(&meta_path)?;
    let parsed: Value = serde_json::from_slice(&bytes)?;
    if !parsed.is_object() {
        return Err(WaylogError::Internal(
            "Cursor CLI meta.json is not a JSON object".into(),
        ));
    }
    Ok(Some(parsed))
}

struct BlobStore<'a> {
    connection: &'a Connection,
    messages: HashMap<String, Option<Value>>,
}

impl<'a> BlobStore<'a> {
    fn new(connection: &'a Connection) -> Self {
        Self {
            connection,
            messages: HashMap::new(),
        }
    }

    fn data(&self, blob_id: &str) -> Result<Option<Vec<u8>>> {
        self.connection
            .query_row(
                "SELECT CAST(data AS BLOB) FROM blobs WHERE id = ?1",
                [blob_id],
                |row| row.get::<_, Option<Vec<u8>>>(0),
            )
            .optional()
            .map_err(database_error)
            .map(Option::flatten)
    }

    fn message(&mut self, blob_id: &str) -> Result<Option<&Value>> {
        if !self.messages.contains_key(blob_id) {
            let decoded = self
                .data(blob_id)?
                .and_then(|bytes| decode_message_blob(&bytes));
            self.messages.insert(blob_id.to_string(), decoded);
        }
        Ok(self.messages.get(blob_id).and_then(Option::as_ref))
    }

    fn rows(&self) -> Result<Vec<(i64, Vec<u8>)>> {
        let mut query = self
            .connection
            .prepare("SELECT rowid, CAST(data AS BLOB) FROM blobs WHERE data IS NOT NULL")
            .map_err(database_error)?;
        let rows = query
            .query_map([], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, Vec<u8>>(1)?))
            })
            .map_err(database_error)?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(database_error)
    }
}

fn decode_message_blob(data: &[u8]) -> Option<Value> {
    let trimmed = data.iter().position(|b| !b.is_ascii_whitespace())?;
    if data[trimmed] != b'{' {
        return None;
    }
    let parsed: Value = serde_json::from_slice(&data[trimmed..]).ok()?;
    let role = parsed.get("role")?.as_str()?;
    matches!(role, "system" | "user" | "assistant" | "tool").then_some(parsed)
}

/// Decode ordered field-1 32-byte sha256 message refs from a Cursor CLI root snapshot protobuf.
fn decode_root_refs(data: &[u8]) -> Result<Vec<String>> {
    let fields = protobuf_bytes_fields(data, 1)
        .ok_or_else(|| WaylogError::Internal("Invalid protobuf in Cursor CLI root blob".into()))?;
    Ok(fields
        .into_iter()
        .filter(|bytes| bytes.len() == 32)
        .map(encode_hex)
        .collect())
}

struct Segment {
    refs: Vec<String>,
    model: Option<String>,
}

fn is_summary_message(message: Option<&Value>) -> bool {
    let Some(msg) = message else {
        return false;
    };
    if msg.get("role").and_then(Value::as_str) != Some("user") {
        return false;
    }
    let Some(content) = msg.get("content").and_then(Value::as_str) else {
        return false;
    };
    msg.pointer("/providerOptions/cursor/isSummary")
        .and_then(Value::as_bool)
        == Some(true)
        || content.trim_start().starts_with(SUMMARY_PREFIX)
}

fn system_model(message: Option<&Value>) -> Option<String> {
    let msg = message?;
    if msg.get("role").and_then(Value::as_str) != Some("system") {
        return None;
    }
    msg.pointer("/providerOptions/cursor/systemPromptFingerprint/model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn is_strict_prefix(shorter: &[String], longer: &[String]) -> bool {
    shorter.len() < longer.len() && longer[..shorter.len()] == *shorter
}

fn stitch_compacted(store: &mut BlobStore<'_>, latest_refs: &[String]) -> Result<Vec<Vec<String>>> {
    let mut roots: HashMap<Vec<String>, Vec<i64>> = HashMap::new();
    for (rowid, data) in store.rows()? {
        if data
            .iter()
            .find(|b| !b.is_ascii_whitespace())
            .is_some_and(|&b| b == b'{')
        {
            continue;
        }
        let Ok(refs) = decode_root_refs(&data) else {
            continue;
        };
        if refs.is_empty() {
            continue;
        }
        let is_system = store
            .message(&refs[0])?
            .and_then(|msg| msg.get("role"))
            .and_then(Value::as_str)
            == Some("system");
        if !is_system {
            continue;
        }
        roots.entry(refs).or_default().push(rowid);
    }

    let latest = latest_refs.to_vec();
    roots.entry(latest.clone()).or_default();

    let all_keys: Vec<Vec<String>> = roots.keys().cloned().collect();
    let maxima: Vec<Vec<String>> = all_keys
        .iter()
        .filter(|refs| !all_keys.iter().any(|other| is_strict_prefix(refs, other)))
        .cloned()
        .collect();

    if !maxima.contains(&latest) {
        return Err(WaylogError::Internal(
            "latest root is a strict prefix of another conversation root".into(),
        ));
    }

    let mut ordered: Vec<(Vec<String>, (i64, i64))> = maxima
        .into_iter()
        .map(|head| {
            let mut min_id = i64::MAX;
            let mut max_id = i64::MIN;
            let mut found = false;
            for (refs, ids) in &roots {
                if *refs == head || is_strict_prefix(refs, &head) {
                    for &id in ids {
                        min_id = min_id.min(id);
                        max_id = max_id.max(id);
                        found = true;
                    }
                }
            }
            let key = if found { (min_id, max_id) } else { (0, 0) };
            (head, key)
        })
        .collect();

    ordered.sort_by_key(|(_, key)| *key);
    if ordered.last().map(|(refs, _)| refs) != Some(&latest) {
        return Err(WaylogError::Internal(
            "latest root chain does not sort last among conversation roots".into(),
        ));
    }

    Ok(ordered.into_iter().map(|(refs, _)| refs).collect())
}

fn is_user_info_message(message: Option<&Value>) -> bool {
    let Some(msg) = message else {
        return false;
    };
    msg.get("role").and_then(Value::as_str) == Some("user")
        && msg
            .get("content")
            .and_then(Value::as_str)
            .is_some_and(|c| c.trim_start().starts_with(USER_INFO_PREFIX))
}

fn leading_overlap(previous: &[String], current: &[String]) -> usize {
    let max = previous.len().min(current.len());
    for len in (1..=max).rev() {
        if previous[previous.len() - len..] == current[..len] {
            return len;
        }
    }
    0
}

fn build_segments(
    store: &mut BlobStore<'_>,
    session_id: &str,
    latest_refs: &[String],
) -> Result<Vec<Segment>> {
    let mut has_summary = false;
    for blob_ref in latest_refs {
        if is_summary_message(store.message(blob_ref)?) {
            has_summary = true;
            break;
        }
    }

    let raw_segments = if has_summary {
        match stitch_compacted(store, latest_refs) {
            Ok(segments) => segments,
            Err(error) => {
                tracing::warn!(
                    session_id,
                    %error,
                    "Cursor CLI compaction stitching fell back to latest root"
                );
                vec![latest_refs.to_vec()]
            }
        }
    } else {
        vec![latest_refs.to_vec()]
    };

    let mut segments = Vec::with_capacity(raw_segments.len());
    let mut prev_dialogue: Vec<String> = Vec::new();
    for refs in raw_segments {
        let model = match refs.first() {
            Some(first) => system_model(store.message(first)?),
            None => None,
        };
        let mut dialogue = Vec::new();
        for blob_ref in refs {
            let msg = store.message(&blob_ref)?;
            let is_system =
                msg.and_then(|m| m.get("role")).and_then(Value::as_str) == Some("system");
            if is_system || is_summary_message(msg) || is_user_info_message(msg) {
                continue;
            }
            dialogue.push(blob_ref);
        }
        // Only trim a confirmed contiguous overlap at the segment boundary so genuine
        // repeated answers (which share a content-addressed blob hash) are preserved.
        let skip = leading_overlap(&prev_dialogue, &dialogue);
        let kept = dialogue[skip..].to_vec();
        prev_dialogue = dialogue;
        segments.push(Segment { refs: kept, model });
    }
    Ok(segments)
}

fn extract_workspace_path(
    store: &mut BlobStore<'_>,
    latest_refs: &[String],
    workspace_hash: &str,
) -> Result<Option<String>> {
    let mut unverified_candidate = None;
    for blob_ref in latest_refs {
        let Some(message) = store.message(blob_ref)? else {
            continue;
        };
        if message.get("role").and_then(Value::as_str) != Some("user") {
            continue;
        }
        let Some(content) = message.get("content").and_then(Value::as_str) else {
            continue;
        };
        if !content.trim_start().starts_with(USER_INFO_PREFIX) {
            continue;
        }
        for line in content.lines() {
            if let Some(rest) = line.trim().strip_prefix("Workspace Path:") {
                let candidate = rest.trim();
                if candidate.is_empty() {
                    continue;
                }
                if !workspace_hash.is_empty() && md5_hex(candidate.as_bytes()) == workspace_hash {
                    return Ok(Some(candidate.to_string()));
                }
                if unverified_candidate.is_none() {
                    unverified_candidate = Some(candidate.to_string());
                }
            }
        }
    }
    // Only fall back to an unverified path when the parent dir is not a 32-char hex MD5 hash
    // (e.g. a relocated --source directory).
    let parent_is_md5 =
        workspace_hash.len() == 32 && workspace_hash.bytes().all(|b| b.is_ascii_hexdigit());
    Ok(if parent_is_md5 {
        None
    } else {
        unverified_candidate
    })
}

fn extract_human_turn(message: &Value) -> Option<(String, Option<DateTime<Utc>>)> {
    // Injected system/user_info messages have string `content`; human turns use part arrays.
    let parts = message.get("content")?.as_array()?;
    let joined = parts
        .iter()
        .filter(|part| part.get("type").and_then(Value::as_str) == Some("text"))
        .filter_map(|part| part.get("text").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("\n");

    let queries = extract_tag_bodies(&joined, "<user_query>", "</user_query>", true);
    if queries.is_empty() {
        return None;
    }
    let timestamp = extract_tag_bodies(&joined, "<timestamp>", "</timestamp>", true)
        .into_iter()
        .find_map(|raw| parse_human_timestamp(&raw));
    Some((queries.join("\n\n"), timestamp))
}

fn parse_human_timestamp(raw: &str) -> Option<DateTime<Utc>> {
    let trimmed = raw.trim();
    if let Some(dt) = parse_rfc3339(trimmed) {
        return Some(dt);
    }
    // Format: "Mon, Apr 6, 2026, 2:30 PM (UTC+8)" or "(UTC)" or "(UTC-05:30)"
    let (_, after_weekday) = trimmed.split_once(',')?;
    let (body, tz_part) = after_weekday.trim().rsplit_once("(UTC")?;
    let tz_inner = tz_part.strip_suffix(')')?.trim();
    let naive = NaiveDateTime::parse_from_str(body.trim(), "%b %e, %Y, %l:%M %p").ok()?;
    let offset_secs = if tz_inner.is_empty() {
        0
    } else {
        let (sign, rest): (i32, &str) = if let Some(r) = tz_inner.strip_prefix('+') {
            (1, r)
        } else if let Some(r) = tz_inner.strip_prefix('-') {
            (-1, r)
        } else {
            return None;
        };
        let (hours_str, mins_str) = rest.split_once(':').unwrap_or((rest, "0"));
        let hours: u32 = hours_str.parse().ok()?;
        let mins: u32 = mins_str.parse().ok()?;
        if hours > 23 || mins > 59 {
            return None;
        }
        let total = i32::try_from(
            hours
                .checked_mul(3600)?
                .checked_add(mins.checked_mul(60)?)?,
        )
        .ok()?;
        sign.checked_mul(total)?
    };
    let offset = FixedOffset::east_opt(offset_secs)?;
    offset
        .from_local_datetime(&naive)
        .single()
        .map(|dt| dt.with_timezone(&Utc))
}

fn parse_assistant_blob(message: &Value, model: Option<String>) -> Vec<ChatMessage> {
    let content = message.get("content");
    let raw_items = match content {
        Some(Value::String(text)) => {
            if text.trim().is_empty() {
                return Vec::new();
            }
            return vec![ChatMessage {
                timestamp: None,
                role: MessageRole::Assistant(AssistantOutput::Message),
                content: text.clone(),
                metadata: MessageMetadata {
                    model,
                    ..Default::default()
                },
            }];
        }
        Some(Value::Array(items)) => items.clone(),
        _ => return Vec::new(),
    };

    let exported: Vec<Value> = raw_items
        .into_iter()
        .filter(|item| {
            matches!(
                item.get("type").and_then(Value::as_str),
                Some("text" | "reasoning" | "thinking")
            ) || is_tool_payload(item)
        })
        .collect();
    let items = join_consecutive_text(exported, &["text"]);

    let mut messages = Vec::new();
    for item in items {
        match item.get("type").and_then(Value::as_str) {
            Some("reasoning" | "thinking") => {
                let text = item
                    .get("text")
                    .or_else(|| item.get("thinking"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty());
                if let Some(text) = text {
                    let mut record = ChatMessage::reasoning(None, text.to_string());
                    record.metadata.model = model.clone();
                    messages.push(record);
                }
            }
            Some("text") => {
                let text = item
                    .get("text")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty());
                if let Some(text) = text {
                    messages.push(ChatMessage {
                        timestamp: None,
                        role: MessageRole::Assistant(AssistantOutput::Message),
                        content: text.to_string(),
                        metadata: MessageMetadata {
                            model: model.clone(),
                            ..Default::default()
                        },
                    });
                }
            }
            _ if is_tool_payload(&item) => {
                let mut record = ChatMessage::tool(None, item);
                record.metadata.model = model.clone();
                messages.push(record);
            }
            _ => {}
        }
    }
    messages
}

fn parse_tool_blob(message: &Value, model: Option<String>) -> Vec<ChatMessage> {
    let Some(items) = message.get("content").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut messages = Vec::new();
    for item in items {
        if is_tool_payload(item) {
            let mut record = ChatMessage::tool(None, item.clone());
            record.metadata.model = model.clone();
            messages.push(record);
        }
    }
    messages
}

fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0F) as usize] as char);
    }
    out
}

fn decode_hex(hex: &str) -> Option<Vec<u8>> {
    let bytes = hex.as_bytes();
    if !bytes.len().is_multiple_of(2) {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks_exact(2) {
        let hi = hex_nibble(pair[0])?;
        let lo = hex_nibble(pair[1])?;
        out.push((hi << 4) | lo);
    }
    Some(out)
}

/// RFC 1321 MD5 hex digest used by Cursor CLI to hash workspace directories.
fn md5_hex(input: &[u8]) -> String {
    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5,
        9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10,
        15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    const K: [u32; 64] = [
        0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613,
        0xfd469501, 0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193,
        0xa679438e, 0x49b40821, 0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d,
        0x02441453, 0xd8a1e681, 0xe7d3fbc8, 0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed,
        0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a, 0xfffa3942, 0x8771f681, 0x6d9d6122,
        0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70, 0x289b7ec6, 0xeaa127fa,
        0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665, 0xf4292244,
        0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
        0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb,
        0xeb86d391,
    ];

    let bit_len = (input.len() as u64).wrapping_mul(8);
    let mut padded = input.to_vec();
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_le_bytes());

    let mut a0: u32 = 0x67452301;
    let mut b0: u32 = 0xefcdab89;
    let mut c0: u32 = 0x98badcfe;
    let mut d0: u32 = 0x10325476;

    for chunk in padded.chunks_exact(64) {
        let mut m = [0u32; 16];
        for (i, word) in chunk.chunks_exact(4).enumerate() {
            m[i] = u32::from_le_bytes([word[0], word[1], word[2], word[3]]);
        }
        let (mut a, mut b, mut c, mut d) = (a0, b0, c0, d0);
        for i in 0..64 {
            let (f, g) = match i {
                0..=15 => ((b & c) | ((!b) & d), i),
                16..=31 => ((d & b) | ((!d) & c), (5 * i + 1) % 16),
                32..=47 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | (!d)), (7 * i) % 16),
            };
            let next_d = d;
            d = c;
            c = b;
            let sum = a.wrapping_add(f).wrapping_add(K[i]).wrapping_add(m[g]);
            b = b.wrapping_add(sum.rotate_left(S[i]));
            a = next_d;
        }
        a0 = a0.wrapping_add(a);
        b0 = b0.wrapping_add(b);
        c0 = c0.wrapping_add(c);
        d0 = d0.wrapping_add(d);
    }

    let mut digest = [0u8; 16];
    digest[0..4].copy_from_slice(&a0.to_le_bytes());
    digest[4..8].copy_from_slice(&b0.to_le_bytes());
    digest[8..12].copy_from_slice(&c0.to_le_bytes());
    digest[12..16].copy_from_slice(&d0.to_le_bytes());
    encode_hex(&digest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use sha2::{Digest, Sha256};
    use tempfile::TempDir;

    fn sha256_bytes(data: &[u8]) -> Vec<u8> {
        let mut hasher = Sha256::new();
        hasher.update(data);
        hasher.finalize().to_vec()
    }

    fn build_root_proto(refs: &[Vec<u8>]) -> Vec<u8> {
        let mut out = Vec::new();
        for r in refs {
            assert_eq!(r.len(), 32);
            out.push((1 << 3) | 2);
            out.push(32);
            out.extend_from_slice(r);
        }
        out
    }

    fn insert_blob(conn: &Connection, data: &[u8]) -> Vec<u8> {
        let hash = sha256_bytes(data);
        let id = encode_hex(&hash);
        conn.execute(
            "INSERT OR REPLACE INTO blobs (id, data) VALUES (?1, ?2)",
            rusqlite::params![id, data],
        )
        .unwrap();
        hash
    }

    fn create_store(session_dir: &Path, meta0: Value, blobs_in_order: &[Value]) -> PathBuf {
        std::fs::create_dir_all(session_dir).unwrap();
        let db = session_dir.join("store.db");
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT);
             CREATE TABLE blobs (id TEXT PRIMARY KEY, data BLOB);",
        )
        .unwrap();

        let refs: Vec<Vec<u8>> = blobs_in_order
            .iter()
            .map(|val| insert_blob(&conn, val.to_string().as_bytes()))
            .collect();
        let root_proto = build_root_proto(&refs);
        let root_hash = insert_blob(&conn, &root_proto);
        let mut meta0 = meta0;
        meta0["latestRootBlobId"] = Value::String(encode_hex(&root_hash));
        conn.execute(
            "INSERT INTO meta VALUES ('0', ?1)",
            [encode_hex(meta0.to_string().as_bytes())],
        )
        .unwrap();
        db
    }

    #[test]
    fn md5_matches_rfc1321_vectors() {
        assert_eq!(md5_hex(b""), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(md5_hex(b"abc"), "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(
            md5_hex(b"/Users/alice/project"),
            md5_hex(b"/Users/alice/project")
        );
    }

    #[test]
    fn parses_cursor_cli_human_timestamps() {
        let dt = parse_human_timestamp("Mon, Apr 6, 2026, 2:30 PM (UTC+8)").unwrap();
        assert_eq!(dt.to_rfc3339(), "2026-04-06T06:30:00+00:00");
        let utc = parse_human_timestamp("Mon, Apr 6, 2026, 2:30 PM (UTC)").unwrap();
        assert_eq!(utc.to_rfc3339(), "2026-04-06T14:30:00+00:00");
    }

    #[tokio::test]
    async fn parses_store_with_reasoning_tools_compaction_and_workspace_discovery() {
        let dir = TempDir::new().unwrap();
        let project = dir.path().join("my-repo");
        std::fs::create_dir_all(&project).unwrap();
        let ws_hash = md5_hex(project.to_string_lossy().as_bytes());
        let chats_dir = dir.path().join("chats");
        let session_dir = chats_dir.join(&ws_hash).join("ses-1");
        std::fs::create_dir_all(&session_dir).unwrap();

        let db = session_dir.join("store.db");
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT);
             CREATE TABLE blobs (id TEXT PRIMARY KEY, data BLOB);",
        )
        .unwrap();

        let sys_v1 = json!({
            "role": "system",
            "content": "You are Cursor.",
            "providerOptions": {"cursor": {"systemPromptFingerprint": {"model": "composer-1"}}}
        });
        let user_info = json!({
            "role": "user",
            "content": format!("<user_info>\nWorkspace Path: {}\n</user_info>", project.display())
        });
        let u1 = json!({
            "role": "user",
            "content": [{"type": "text", "text": "<timestamp>Mon, Apr 6, 2026, 2:30 PM (UTC)</timestamp>\n<user_query>\nFirst question\n</user_query>"}]
        });
        let a1 = json!({
            "role": "assistant",
            "content": [
                {"type": "reasoning", "text": "Inspecting codebase"},
                {"type": "tool-call", "toolCallId": "tc_1", "toolName": "read_file", "args": {"path": "src/main.rs"}},
                {"type": "text", "text": "Checked main.rs."}
            ]
        });
        let t1 = json!({
            "role": "tool",
            "content": [
                {"type": "tool-result", "toolCallId": "tc_1", "toolName": "read_file", "result": "fn main() {}", "isError": false}
            ]
        });
        // Pre-compaction root snapshot
        let pre_refs = vec![
            insert_blob(&conn, sys_v1.to_string().as_bytes()),
            insert_blob(&conn, user_info.to_string().as_bytes()),
            insert_blob(&conn, u1.to_string().as_bytes()),
            insert_blob(&conn, a1.to_string().as_bytes()),
            insert_blob(&conn, t1.to_string().as_bytes()),
        ];
        let _pre_root = insert_blob(&conn, &build_root_proto(&pre_refs));

        // Post-compaction root snapshot drops u1/a1/t1 and starts with summary + new turn u2/a2
        let summary = json!({
            "role": "user",
            "content": "<summary_content>Prior summary</summary_content>",
            "providerOptions": {"cursor": {"isSummary": true}}
        });
        let u2 = json!({
            "role": "user",
            "content": [{"type": "text", "text": "<user_query>Follow-up</user_query>"}]
        });
        let a2 = json!({
            "role": "assistant",
            "content": [{"type": "text", "text": "Done!"}]
        });
        let post_refs = vec![
            pre_refs[0].clone(),
            pre_refs[1].clone(),
            insert_blob(&conn, summary.to_string().as_bytes()),
            insert_blob(&conn, u2.to_string().as_bytes()),
            insert_blob(&conn, a2.to_string().as_bytes()),
        ];
        let post_root = insert_blob(&conn, &build_root_proto(&post_refs));
        let meta0 = json!({
            "createdAt": 1_775_485_800_000_i64,
            "latestRootBlobId": encode_hex(&post_root)
        });
        conn.execute(
            "INSERT INTO meta VALUES ('0', ?1)",
            [encode_hex(meta0.to_string().as_bytes())],
        )
        .unwrap();
        drop(conn);

        // Also seed a subagent store under the same workspace.
        let sub_dir = chats_dir.join(&ws_hash).join("ses-sub");
        create_store(
            &sub_dir,
            json!({"createdAt": 1_775_485_900_000_i64, "subagentInfo": {"parent": "ses-1"}}),
            &[u2.clone()],
        );

        let provider = CursorCliProvider::with_data_dir(chats_dir.clone());
        assert!(provider.has_history());
        assert_eq!(
            provider.get_all_sessions(&project).await.unwrap(),
            vec![db.clone()]
        );
        assert_eq!(
            provider.find_session(&project, "ses-1").await.unwrap(),
            Some(db.clone())
        );
        assert!(provider
            .find_session(&project, "ses-sub")
            .await
            .unwrap()
            .is_none());

        let with_sub = CursorCliProvider::with_data_dir(chats_dir).with_include_subagents(true);
        assert_eq!(with_sub.get_all_sessions(&project).await.unwrap().len(), 2);

        let session = provider.parse_session(&db).await.unwrap();
        assert_eq!(session.session_id, "ses-1");
        assert_eq!(session.project_path, project);
        // u1, reasoning, tool-call, a1 text, tool-result, u2, a2
        assert_eq!(session.messages.len(), 7);
        assert_eq!(session.messages[0].content, "First question");
        assert_eq!(
            session.messages[0].timestamp.unwrap().to_rfc3339(),
            "2026-04-06T14:30:00+00:00"
        );
        assert_eq!(
            session.messages[1].role,
            MessageRole::Assistant(AssistantOutput::Reasoning)
        );
        assert_eq!(session.messages[5].content, "Follow-up");
        assert_eq!(session.messages[6].content, "Done!");
        assert_eq!(
            session.messages[6].metadata.model.as_deref(),
            Some("composer-1")
        );

        // Structured JSON pairs tool-call and tool-result cleanly.
        let exported: Value =
            serde_json::from_str(&crate::exporter::json::generate(&session, true).unwrap())
                .unwrap();
        let parts = exported["turns"][1]["parts"].as_array().unwrap();
        assert_eq!(parts[1]["kind"], "tool");
        assert_eq!(parts[1]["tool_name"], "read_file");
        assert_eq!(parts[1]["result"], "fn main() {}");
        assert_eq!(parts[1]["is_error"], false);
        assert_eq!(parts[1]["tool_call_id"], "tc_1");

        // Filtered subagent returns zero sessions from parse_sessions (never an empty ChatSession).
        let sub_db = sub_dir.join("store.db");
        assert!(provider
            .parse_sessions(&sub_db, None)
            .await
            .unwrap()
            .is_empty());
        assert_eq!(
            with_sub.parse_sessions(&sub_db, None).await.unwrap().len(),
            1
        );
    }

    #[tokio::test]
    async fn handles_corrupt_meta_missing_root_repeated_compaction_reply_and_bad_tz() {
        // Out-of-range timezone must return None without overflow panic.
        assert!(parse_human_timestamp("Mon, Apr 6, 2026, 2:30 PM (UTC+600000)").is_none());
        assert!(parse_human_timestamp("Mon, Apr 6, 2026, 2:30 PM (UTC-25:00)").is_none());

        let dir = TempDir::new().unwrap();
        let ses_dir = dir.path().join("ses-repeat");
        std::fs::create_dir_all(&ses_dir).unwrap();
        // Corrupt optional meta.json must warn and fall back instead of blocking store.db.
        std::fs::write(ses_dir.join("meta.json"), "{truncated").unwrap();

        let db = ses_dir.join("store.db");
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT);
             CREATE TABLE blobs (id TEXT PRIMARY KEY, data BLOB);",
        )
        .unwrap();
        let sys = json!({"role": "system", "content": "sys"});
        let u1 = json!({"role": "user", "content": [{"type": "text", "text": "<user_query>turn 1</user_query>"}]});
        let same_reply =
            json!({"role": "assistant", "content": [{"type": "text", "text": "Done!"}]});
        let summary = json!({"role": "user", "content": "<summary_content>sum</summary_content>", "providerOptions": {"cursor": {"isSummary": true}}});
        let u2 = json!({"role": "user", "content": [{"type": "text", "text": "<user_query>turn 2</user_query>"}]});

        let sys_id = insert_blob(&conn, sys.to_string().as_bytes());
        let u1_id = insert_blob(&conn, u1.to_string().as_bytes());
        let reply_id = insert_blob(&conn, same_reply.to_string().as_bytes());
        let sum_id = insert_blob(&conn, summary.to_string().as_bytes());
        let u2_id = insert_blob(&conn, u2.to_string().as_bytes());

        let _pre = insert_blob(
            &conn,
            &build_root_proto(&[sys_id.clone(), u1_id, reply_id.clone()]),
        );
        let post = insert_blob(&conn, &build_root_proto(&[sys_id, sum_id, u2_id, reply_id]));
        let meta0 =
            json!({"createdAt": 1_775_485_800_000_i64, "latestRootBlobId": encode_hex(&post)});
        conn.execute(
            "INSERT INTO meta VALUES ('0', ?1)",
            [encode_hex(meta0.to_string().as_bytes())],
        )
        .unwrap();
        drop(conn);

        let session = CursorCliProvider::new().parse_session(&db).await.unwrap();
        let contents: Vec<&str> = session
            .messages
            .iter()
            .map(|m| m.content.as_str())
            .collect();
        assert_eq!(contents, vec!["turn 1", "Done!", "turn 2", "Done!"]);

        // Missing latestRootBlobId blob must fail instead of returning an empty session.
        let missing_dir = dir.path().join("ses-missing-root");
        std::fs::create_dir_all(&missing_dir).unwrap();
        let missing_db = missing_dir.join("store.db");
        let conn = Connection::open(&missing_db).unwrap();
        conn.execute_batch(
            "CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT);
             CREATE TABLE blobs (id TEXT PRIMARY KEY, data BLOB);",
        )
        .unwrap();
        let bad_meta = json!({"latestRootBlobId": "0000000000000000000000000000000000000000000000000000000000000000"});
        conn.execute(
            "INSERT INTO meta VALUES ('0', ?1)",
            [encode_hex(bad_meta.to_string().as_bytes())],
        )
        .unwrap();
        drop(conn);
        assert!(CursorCliProvider::new()
            .parse_session(&missing_db)
            .await
            .is_err());
    }
}
