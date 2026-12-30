use crate::error::Result;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::Value;
use std::path::{Path, PathBuf};

/// One record of a conversation, as the provider recorded it.
#[derive(Debug, Clone)]
pub struct ChatMessage {
    pub timestamp: Option<DateTime<Utc>>,
    pub role: MessageRole,
    pub content: String,
    pub metadata: MessageMetadata,
}

impl ChatMessage {
    /// Create a normalized provider tool record.
    pub fn tool(timestamp: Option<DateTime<Utc>>, payload: Value) -> Self {
        let tool = extract_tool_metadata(&payload);
        let call_id = tool_call_id(&payload);
        Self {
            timestamp,
            role: MessageRole::Assistant(AssistantOutput::Tool),
            content: readable_tool_payload(&payload),
            metadata: MessageMetadata {
                tool_call_id: call_id,
                tool: Some(tool),
                ..Default::default()
            },
        }
    }

    /// Create an assistant reasoning step from the provider's readable reasoning text.
    pub fn reasoning(timestamp: Option<DateTime<Utc>>, content: String) -> Self {
        Self {
            timestamp,
            role: MessageRole::Assistant(AssistantOutput::Reasoning),
            content,
            metadata: MessageMetadata::default(),
        }
    }
}

/// Who produced a record. Everything the model produces belongs to `Assistant`, which
/// carries which kind of output it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MessageRole {
    User,
    System,
    Assistant(AssistantOutput),
}

/// A kind of output the model produces while working on one turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AssistantOutput {
    /// A readable step of the model's reasoning.
    Reasoning,
    /// Text the model addressed to the user.
    Message,
    /// A tool request or its result.
    Tool,
}

#[derive(Debug, Clone, Default)]
pub struct MessageMetadata {
    /// Model used (e.g., "claude-sonnet-4.5", "gemini-2.5-flash")
    pub model: Option<String>,

    /// Token usage
    pub tokens: Option<TokenUsage>,

    /// Tool names associated with this message
    pub tool_calls: Vec<String>,

    /// Provider call ID used to group a tool request with its response
    pub tool_call_id: Option<String>,

    /// Internal pairing key for providers whose tool results correlate by order
    /// rather than carrying a native call ID (never exported as `tool_call_id`).
    pub(crate) tool_pair_id: Option<u64>,

    /// Structured tool invocation/result fields extracted from the native payload
    pub tool: Option<ToolMetadata>,

    /// Thoughts (for Gemini)
    pub thoughts: Vec<String>,
}

/// Structured fields extracted from a provider's native tool call or result payload.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ToolMetadata {
    /// Native tool name (e.g., "run_command", "read_file", "bash", "Grep").
    pub tool_name: Option<String>,
    /// Structured tool input arguments (`object`, `string`, or absent).
    pub arguments: Option<Value>,
    /// Structured tool output/return value (`string`, `object`, or absent).
    pub result: Option<Value>,
    /// Error status recorded natively by the provider, when available.
    pub is_error: Option<bool>,
    /// Normalized non-terminal execution status (`"running"` when an asynchronous
    /// tool is still in progress and `is_error` is `None`).
    pub status: Option<&'static str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenUsage {
    pub input: u32,
    pub output: u32,
    pub cached: u32,
}

impl TokenUsage {
    pub(crate) fn non_zero(input: u64, output: u64, cached: u64) -> Option<Self> {
        (input > 0 || output > 0 || cached > 0).then(|| Self {
            input: input.min(u32::MAX as u64) as u32,
            output: output.min(u32::MAX as u64) as u32,
            cached: cached.min(u32::MAX as u64) as u32,
        })
    }
}

/// One complete conversation, in the order the provider recorded it.
#[derive(Debug, Clone)]
pub struct ChatSession {
    pub session_id: String,
    pub provider: String,
    pub project_path: PathBuf,
    pub started_at: Option<DateTime<Utc>>,
    pub updated_at: Option<DateTime<Utc>>,
    pub messages: Vec<ChatMessage>,
}

pub fn message_time_range(
    messages: &[ChatMessage],
) -> (Option<DateTime<Utc>>, Option<DateTime<Utc>>) {
    let started_at = messages.iter().find_map(|message| message.timestamp);
    let updated_at = messages.iter().rev().find_map(|message| message.timestamp);
    (started_at, updated_at)
}

pub fn parse_rfc3339(value: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|timestamp| timestamp.with_timezone(&Utc))
}

pub fn parse_timestamp_value(value: Option<&Value>) -> Option<DateTime<Utc>> {
    match value? {
        Value::String(text) => parse_rfc3339(text),
        Value::Number(num) => num.as_i64().and_then(DateTime::from_timestamp_millis),
        _ => None,
    }
}

pub fn parse_timestamp_seconds(seconds: f64) -> Option<DateTime<Utc>> {
    if !seconds.is_finite() {
        return None;
    }
    let millis = (seconds * 1000.0).round();
    if millis < i64::MIN as f64 || millis > i64::MAX as f64 {
        return None;
    }
    DateTime::from_timestamp_millis(millis as i64)
}

/// Join text blocks a provider recorded next to each other in one request. Callers pass
/// only the blocks they export, so text never merges across a record that WayLog keeps,
/// and a block WayLog drops cannot split one submission in two.
pub fn join_consecutive_text(items: Vec<Value>, text_types: &[&str]) -> Vec<Value> {
    let text = |item: &Value| {
        item.get("type")
            .and_then(Value::as_str)
            .filter(|kind| text_types.contains(kind))
            .and_then(|_| item.get("text").and_then(Value::as_str))
            .map(str::to_string)
    };

    let mut joined: Vec<Value> = Vec::new();
    for item in items {
        match (text(&item), joined.last_mut().and_then(|last| text(last))) {
            (Some(next), Some(previous)) => {
                let last = joined.last_mut().expect("checked above");
                last["text"] = Value::String(format!("{previous}\n\n{next}"));
            }
            _ => joined.push(item),
        }
    }
    joined
}

pub fn is_tool_payload(payload: &Value) -> bool {
    let Some(object) = payload.as_object() else {
        return false;
    };

    if is_tool_declaration(object) {
        return false;
    }

    if ["call_id", "callID", "tool_use_id", "toolCallId", "caller"]
        .iter()
        .any(|field| object.contains_key(*field))
    {
        return true;
    }

    if object.contains_key("tool") && object.contains_key("state") {
        return true;
    }

    if object
        .get("function")
        .and_then(Value::as_object)
        .is_some_and(|function| function.contains_key("name") && function.contains_key("arguments"))
    {
        return true;
    }

    object
        .get("type")
        .and_then(Value::as_str)
        .is_some_and(|item_type| {
            matches!(item_type, "toolCall" | "toolResult")
                || item_type
                    .split(['_', '-', '.'])
                    .any(|part| matches!(part, "call" | "tool"))
        })
}

fn is_tool_declaration(object: &serde_json::Map<String, Value>) -> bool {
    if object.get("type").and_then(Value::as_str) == Some("additional_tools") {
        return true;
    }
    object.contains_key("tools")
        && object
            .get("role")
            .and_then(Value::as_str)
            .is_some_and(|role| matches!(role, "developer" | "system"))
}

fn tool_call_id(payload: &Value) -> Option<String> {
    ["call_id", "callID", "tool_use_id", "toolCallId", "id"]
        .iter()
        .find_map(|field| {
            payload
                .get(*field)
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
        })
        .map(str::to_string)
}

pub(crate) fn extract_tool_metadata(payload: &Value) -> ToolMetadata {
    let Some(object) = payload.as_object() else {
        return ToolMetadata::default();
    };

    let is_error = extract_tool_is_error(object);
    ToolMetadata {
        tool_name: extract_tool_name(object),
        arguments: extract_tool_arguments(object),
        result: extract_tool_result(object),
        is_error,
        status: extract_tool_status(object, is_error),
    }
}

fn extract_tool_name(object: &serde_json::Map<String, Value>) -> Option<String> {
    for field in ["name", "toolName", "tool"] {
        if let Some(name) = object
            .get(field)
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
        {
            return Some(name.to_string());
        }
    }

    if let Some(name) = object
        .get("function")
        .and_then(Value::as_object)
        .and_then(|function| function.get("name"))
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
    {
        return Some(name.to_string());
    }

    if let Some(title) = object
        .get("title")
        .and_then(Value::as_str)
        .filter(|title| !title.is_empty())
    {
        return Some(title.to_string());
    }

    if let Some(item_type) = object.get("type").and_then(Value::as_str) {
        if let Some(prefix) = item_type
            .strip_suffix("_call")
            .or_else(|| item_type.strip_suffix("_output"))
        {
            if !prefix.is_empty()
                && !matches!(
                    prefix,
                    "function" | "custom_tool" | "tool" | "mcp" | "mcp_tool"
                )
            {
                return Some(prefix.to_string());
            }
        }
    }

    None
}

fn extract_tool_arguments(object: &serde_json::Map<String, Value>) -> Option<Value> {
    let raw = object
        .get("arguments")
        .or_else(|| object.get("args"))
        .or_else(|| object.get("input"))
        .or_else(|| object.get("state").and_then(|state| state.get("input")))
        .or_else(|| {
            object
                .get("function")
                .and_then(|function| function.get("arguments"))
        })
        .or_else(|| object.get("params"))
        .or_else(|| object.get("rawArgs"))
        .or_else(|| object.get("rawInput"))
        .or_else(|| object.get("action"))?;

    normalize_tool_arguments_value(raw)
}

fn normalize_tool_arguments_value(value: &Value) -> Option<Value> {
    match value {
        Value::Null => None,
        Value::Object(_) => Some(value.clone()),
        Value::String(text) => {
            if let Ok(parsed @ Value::Object(_)) = serde_json::from_str::<Value>(text) {
                Some(parsed)
            } else {
                Some(Value::String(text.clone()))
            }
        }
        other => Some(Value::String(pretty_json(other))),
    }
}

fn is_result_payload(object: &serde_json::Map<String, Value>) -> bool {
    let item_type = object.get("type").and_then(Value::as_str);
    let role = object.get("role").and_then(Value::as_str);
    matches!(
        item_type,
        Some(
            "tool_result"
                | "tool-result"
                | "toolResult"
                | "function_call_output"
                | "function_call_result"
                | "custom_tool_call_output"
                | "tool_search_output"
                | "tool_call_update"
        )
    ) || role == Some("toolResult")
        || object.contains_key("tool_use_id")
        || object.contains_key("output")
        || object.contains_key("rawOutput")
}

fn extract_tool_result(object: &serde_json::Map<String, Value>) -> Option<Value> {
    if let Some(output) = object.get("output") {
        return normalize_tool_result_value(output);
    }
    if let Some(state) = object.get("state").and_then(Value::as_object) {
        if let Some(output) = state.get("output") {
            return normalize_tool_result_value(output);
        }
        if let Some(error) = state.get("error") {
            return normalize_tool_result_value(error);
        }
    }
    if let Some(result) = object.get("result") {
        return normalize_tool_result_value(result);
    }
    if let Some(raw_output) = object.get("rawOutput") {
        return normalize_tool_result_value(raw_output);
    }
    if is_result_payload(object) {
        if let Some(content) = object.get("content") {
            return normalize_tool_result_value(content);
        }
        if object.get("type").and_then(Value::as_str) == Some("tool_search_output") {
            if let Some(tools) = object.get("tools") {
                return normalize_tool_result_value(tools);
            }
        }
    }
    None
}

pub(crate) fn normalize_tool_result_value(value: &Value) -> Option<Value> {
    match value {
        Value::Null => None,
        Value::String(text) => Some(Value::String(text.clone())),
        Value::Object(_) => Some(value.clone()),
        Value::Array(items) => {
            if items.is_empty() {
                return Some(Value::String(String::new()));
            }
            if let Some(joined) = join_pure_text_blocks(items) {
                return Some(Value::String(joined));
            }
            Some(Value::String(pretty_json(value)))
        }
        other => Some(Value::String(other.to_string())),
    }
}

fn join_pure_text_blocks(items: &[Value]) -> Option<String> {
    let mut parts = Vec::with_capacity(items.len());
    for item in items {
        let obj = item.as_object()?;
        let text = obj.get("text").and_then(Value::as_str)?;
        let only_text_fields = obj.iter().all(|(key, val)| {
            key == "text"
                || (key == "type"
                    && matches!(val.as_str(), Some("text" | "input_text" | "output_text")))
        });
        if !only_text_fields {
            return None;
        }
        parts.push(text);
    }
    let mut joined = String::new();
    for (index, part) in parts.iter().enumerate() {
        if index > 0 && !joined.ends_with('\n') && !part.starts_with('\n') {
            joined.push('\n');
        }
        joined.push_str(part);
    }
    Some(joined)
}

pub(crate) fn status_is_error(status: &str) -> Option<bool> {
    match status.to_ascii_lowercase().as_str() {
        "error" | "failed" | "cancelled" | "canceled" | "aborted" | "rejected" | "invalid" => {
            Some(true)
        }
        "completed" | "success" | "done" => Some(false),
        _ => None,
    }
}

pub(crate) fn status_is_running(status: &str) -> bool {
    matches!(
        status.to_ascii_lowercase().as_str(),
        "running" | "in_progress" | "executing"
    )
}

fn extract_tool_status(
    object: &serde_json::Map<String, Value>,
    is_error: Option<bool>,
) -> Option<&'static str> {
    if is_error.is_some() {
        return None;
    }
    let raw = object
        .get("state")
        .and_then(Value::as_object)
        .and_then(|state| state.get("status"))
        .or_else(|| object.get("status"))
        .and_then(Value::as_str)?;
    status_is_running(raw).then_some("running")
}

fn extract_tool_is_error(object: &serde_json::Map<String, Value>) -> Option<bool> {
    if let Some(is_error) = object.get("isError").and_then(Value::as_bool) {
        return Some(is_error);
    }
    if let Some(is_error) = object.get("is_error").and_then(Value::as_bool) {
        return Some(is_error);
    }
    if let Some(state) = object.get("state").and_then(Value::as_object) {
        if let Some(is_error) = state
            .get("status")
            .and_then(Value::as_str)
            .and_then(status_is_error)
        {
            return Some(is_error);
        }
        if state.get("error").is_some_and(|v| !v.is_null()) {
            return Some(true);
        }
    }
    if let Some(status) = object.get("status").and_then(Value::as_str) {
        match status_is_error(status) {
            Some(true) => return Some(true),
            Some(false) if is_result_payload(object) => return Some(false),
            _ => {}
        }
    }
    if object
        .get("error")
        .is_some_and(|v| !v.is_null() && v.as_bool() != Some(false))
    {
        return Some(true);
    }
    None
}

fn readable_tool_payload(payload: &Value) -> String {
    normalize_tool_payload(payload)
        .and_then(|value| match value {
            Value::String(value) => Some(value),
            value => serde_json::to_string_pretty(&value).ok(),
        })
        .unwrap_or_else(|| pretty_json(payload))
}

fn normalize_tool_payload(payload: &Value) -> Option<Value> {
    let mut object = payload.as_object()?.clone();

    for field in [
        "type",
        "id",
        "call_id",
        "callID",
        "tool_use_id",
        "toolCallId",
        "internal_chat_message_metadata_passthrough",
    ] {
        object.remove(field);
    }
    if object.get("execution").and_then(Value::as_str) == Some("client") {
        object.remove("execution");
    }
    if object.get("status").and_then(Value::as_str) == Some("completed") {
        object.remove("status");
    }
    if object.get("is_error").and_then(Value::as_bool) == Some(false) {
        object.remove("is_error");
    }
    if object.get("isError").and_then(Value::as_bool) == Some(false) {
        object.remove("isError");
    }

    if let Some(Value::String(arguments)) = object.get("arguments") {
        let parsed = serde_json::from_str(arguments).ok()?;
        object.insert("arguments".to_string(), parsed);
    }

    if object.contains_key("tool") {
        if let Some(state) = object.remove("state") {
            let mut state = state.as_object()?.clone();
            if state.get("status").and_then(Value::as_str) == Some("completed") {
                state.remove("status");
            }
            state.remove("time");
            for (field, value) in state {
                if object.insert(field, value).is_some() {
                    return None;
                }
            }
        }
    }

    if object.is_empty() {
        return None;
    }
    if object.len() == 1 {
        let (field, value) = object.iter().next()?;
        if matches!(
            field.as_str(),
            "content" | "name" | "output" | "result" | "tool"
        ) && value.is_string()
        {
            return Some(value.clone());
        }
    }

    Some(Value::Object(object))
}

fn pretty_json(value: &Value) -> String {
    serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string())
}

/// Wrap an optional single parsed session into `Provider::parse_sessions` format,
/// filtering by an optional requested `session_id`.
pub(crate) fn single_session_result(
    session: Option<ChatSession>,
    session_id: Option<&str>,
) -> Vec<Result<ChatSession>> {
    match session {
        Some(session) if session_id.is_none_or(|id| session.session_id == id) => vec![Ok(session)],
        _ => Vec::new(),
    }
}

/// Extract all bodies enclosed by matching `(open, close)` delimiters in order.
pub(crate) fn extract_tag_bodies(
    text: &str,
    open: &str,
    close: &str,
    trim_body: bool,
) -> Vec<String> {
    let mut results = Vec::new();
    let mut remaining = text;
    while let Some((_, rest)) = remaining.split_once(open) {
        let Some((body, tail)) = rest.split_once(close) else {
            break;
        };
        let body = if trim_body { body.trim() } else { body };
        if !trim_body || !body.is_empty() {
            results.push(body.to_string());
        }
        remaining = tail;
    }
    results
}

pub(crate) fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Decode all length-delimited (wire type 2) payloads for `target_field` from a protobuf message.
pub(crate) fn protobuf_bytes_fields(buf: &[u8], target_field: u64) -> Option<Vec<&[u8]>> {
    let mut out = Vec::new();
    let mut pos = 0;
    while pos < buf.len() {
        let (tag, next) = decode_proto_varint(buf, pos)?;
        pos = next;
        let field = tag >> 3;
        let wire_type = tag & 0x07;
        if field == 0 {
            return None;
        }
        match wire_type {
            0 => {
                let (_, next) = decode_proto_varint(buf, pos)?;
                pos = next;
            }
            1 => pos = pos.checked_add(8).filter(|&end| end <= buf.len())?,
            2 => {
                let (len, next) = decode_proto_varint(buf, pos)?;
                let len = usize::try_from(len).ok()?;
                let end = next.checked_add(len).filter(|&end| end <= buf.len())?;
                if field == target_field {
                    out.push(&buf[next..end]);
                }
                pos = end;
            }
            5 => pos = pos.checked_add(4).filter(|&end| end <= buf.len())?,
            _ => return None,
        }
    }
    Some(out)
}

fn decode_proto_varint(buf: &[u8], mut pos: usize) -> Option<(u64, usize)> {
    let mut value = 0u64;
    let mut shift = 0u32;
    while pos < buf.len() && shift < 64 {
        let byte = buf[pos];
        pos += 1;
        value |= u64::from(byte & 0x7F) << shift;
        if byte & 0x80 == 0 {
            return Some((value, pos));
        }
        shift += 7;
    }
    None
}

/// Metadata describing one record in a tree-structured JSONL transcript (`claude`/`qoder`/`pi`).
pub(crate) struct BranchNode<'a> {
    pub id: Option<&'a str>,
    pub parent: Option<&'a str>,
    pub active_leaf: Option<&'a str>,
    pub is_leaf_candidate: bool,
    pub bridges_to_prev: bool,
}

/// Resolve the single active linear branch of a tree-structured transcript using
/// append-only file order as causal truth:
/// 1. Return `None` (no pruning) unless a real fork exists (>=2 leaf-path children cite
///    the same parent) or a selected `active_leaf` points behind the last leaf candidate.
/// 2. Pick the leaf in reverse file order as the last valid `active_leaf` or tree-connected
///    leaf candidate (parent present in index), falling back to the last leaf candidate.
/// 3. Bridge non-null dangling parents mid-branch via predecessor with a warning instead
///    of silently truncating earlier turns.
pub(crate) fn select_active_branch_indices(
    nodes: &[BranchNode<'_>],
) -> Option<std::collections::HashSet<usize>> {
    use std::collections::{HashMap, HashSet};

    let mut index_by_id: HashMap<&str, usize> = HashMap::new();
    let mut prev_id_for: Vec<Option<usize>> = Vec::with_capacity(nodes.len());
    let mut last_id_index: Option<usize> = None;
    for (index, node) in nodes.iter().enumerate() {
        prev_id_for.push(last_id_index);
        if let Some(id) = node.id {
            index_by_id.insert(id, index);
            last_id_index = Some(index);
        }
    }

    // Mark nodes reachable from leaf candidates so non-dialogue side events do not look like forks.
    let mut on_leaf_path = vec![false; nodes.len()];
    for (index, node) in nodes.iter().enumerate() {
        if !node.is_leaf_candidate {
            continue;
        }
        let mut current = Some(index);
        while let Some(idx) = current {
            if on_leaf_path[idx] {
                break;
            }
            on_leaf_path[idx] = true;
            current = if let Some(parent) = nodes[idx].parent {
                index_by_id.get(parent).copied()
            } else if nodes[idx].bridges_to_prev {
                prev_id_for[idx]
            } else {
                None
            };
        }
    }

    let mut child_count_by_parent: HashMap<&str, usize> = HashMap::new();
    for (index, node) in nodes.iter().enumerate() {
        if on_leaf_path[index] {
            if let Some(parent) = node.parent {
                *child_count_by_parent.entry(parent).or_insert(0) += 1;
            }
        }
    }
    let has_fork = child_count_by_parent.values().any(|&count| count >= 2);

    let last_leaf_idx = nodes.iter().rposition(|node| node.is_leaf_candidate);
    let selected = nodes.iter().enumerate().rev().find_map(|(idx, node)| {
        if let Some(leaf_id) = node.active_leaf {
            return index_by_id
                .get(leaf_id)
                .copied()
                .map(|target| (target, true));
        }
        if node.is_leaf_candidate && node.parent.is_some_and(|p| index_by_id.contains_key(p)) {
            return Some((idx, false));
        }
        None
    });

    let (leaf_index, from_active_leaf) =
        selected.or_else(|| last_leaf_idx.map(|idx| (idx, false)))?;

    let active_leaf_rewound =
        from_active_leaf && last_leaf_idx.is_some_and(|last| leaf_index != last);
    if !has_fork && !active_leaf_rewound {
        return None;
    }

    let mut active = HashSet::new();
    let mut current = Some(leaf_index);
    while let Some(index) = current {
        if !active.insert(index) {
            break;
        }
        current = if let Some(parent) = nodes[index].parent {
            if let Some(&parent_idx) = index_by_id.get(parent) {
                Some(parent_idx)
            } else if let Some(prev_idx) = prev_id_for[index] {
                tracing::warn!(
                    parent_id = parent,
                    "Dangling parent link in transcript branch; continuing via preceding record"
                );
                Some(prev_idx)
            } else {
                None
            }
        } else if nodes[index].bridges_to_prev {
            prev_id_for[index]
        } else {
            None
        };
    }

    Some(active)
}

/// Converts one provider's discovered or supplied history into chat sessions.
#[async_trait]
#[allow(
    clippy::double_must_use,
    reason = "async_trait adds must_use to boxed futures"
)]
pub trait Provider: Send + Sync {
    /// Get the provider name (e.g., "codex", "claude", "gemini")
    fn name(&self) -> &str;

    /// Whether session discovery is limited to a project path.
    #[allow(dead_code)]
    fn is_project_scoped(&self) -> bool {
        true
    }

    /// Find one session by its provider session ID.
    async fn find_session(&self, project_path: &Path, session_id: &str) -> Result<Option<PathBuf>> {
        for session_path in self.get_all_sessions(project_path).await? {
            let sessions = self.parse_sessions(&session_path, Some(session_id)).await?;
            for session in sessions {
                if session?.session_id == session_id {
                    return Ok(Some(session_path));
                }
            }
        }
        Ok(None)
    }

    /// Parse a session file and return a chat session
    async fn parse_session(&self, file_path: &Path) -> Result<ChatSession>;

    /// Expand selected conversations, isolating session failures from artifact failures.
    async fn parse_sessions(
        &self,
        file_path: &Path,
        session_id: Option<&str>,
    ) -> Result<Vec<Result<ChatSession>>> {
        let session = self.parse_session(file_path).await;
        if session
            .as_ref()
            .is_ok_and(|session| session_id.is_some_and(|id| session.session_id != id))
        {
            return Ok(Vec::new());
        }
        Ok(vec![session])
    }

    /// Select native artifacts from a supplied directory tree, excluding auxiliary files
    /// and obsolete generations. A supplied single file bypasses this selection.
    async fn select_source_paths(&self, paths: Vec<PathBuf>) -> Result<Vec<PathBuf>> {
        Ok(paths
            .into_iter()
            .filter(|path| {
                path.extension()
                    .is_some_and(|extension| extension == "jsonl")
            })
            .collect())
    }

    /// Get all session files for a specific project
    async fn get_all_sessions(&self, project_path: &Path) -> Result<Vec<PathBuf>>;

    /// Get all locally stored session files across all projects
    async fn get_all_local_sessions(&self) -> Result<Vec<PathBuf>>;

    /// Check whether provider history is available.
    fn has_history(&self) -> bool;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn joins_neighbouring_text_but_keeps_a_later_message_in_place() {
        let items = vec![
            serde_json::json!({"type": "text", "text": "<system-reminder>"}),
            serde_json::json!({"type": "text", "text": "the real request"}),
            serde_json::json!({"type": "tool_use", "id": "call-1", "name": "read"}),
            serde_json::json!({"type": "text", "text": "steer: stop waiting"}),
        ];

        let joined = join_consecutive_text(items, &["text"]);

        assert_eq!(joined.len(), 3);
        assert_eq!(joined[0]["text"], "<system-reminder>\n\nthe real request");
        assert_eq!(joined[1]["type"], "tool_use");
        // A text block after other content keeps its own position.
        assert_eq!(joined[2]["text"], "steer: stop waiting");
    }

    #[test]
    fn tool_detection_matches_protocol_tokens_not_substrings() {
        assert!(is_tool_payload(&serde_json::json!({
            "type": "future_tool_action"
        })));
        assert!(is_tool_payload(&serde_json::json!({
            "type": "function_call"
        })));
        assert!(is_tool_payload(&serde_json::json!({
            "type": "function",
            "function": {"name": "read", "arguments": "{}"}
        })));
        assert!(!is_tool_payload(&serde_json::json!({
            "type": "recall"
        })));
        assert!(!is_tool_payload(&serde_json::json!({
            "name": "report",
            "output": "ordinary data"
        })));
    }

    #[test]
    fn invalid_argument_json_falls_back_to_the_complete_payload() {
        let payload = serde_json::json!({
            "type": "function_call",
            "call_id": "call-1",
            "name": "broken",
            "arguments": "not json"
        });

        let message = ChatMessage::tool(None, payload.clone());

        assert_eq!(
            serde_json::from_str::<Value>(&message.content).unwrap(),
            payload
        );
    }

    #[test]
    fn opencode_state_drops_only_fixed_wrappers() {
        let payload = serde_json::json!({
            "type": "tool",
            "tool": "read",
            "callID": "call-1",
            "state": {
                "status": "completed",
                "time": {"start": 1, "end": 2},
                "input": {"path": "src/main.rs"},
                "output": "contents",
                "metadata": {"truncated": false}
            }
        });

        let message = ChatMessage::tool(None, payload);

        assert_eq!(
            serde_json::from_str::<Value>(&message.content).unwrap(),
            serde_json::json!({
                "tool": "read",
                "input": {"path": "src/main.rs"},
                "output": "contents",
                "metadata": {"truncated": false}
            })
        );
    }

    #[test]
    fn unfamiliar_wrapper_values_are_preserved() {
        let payload = serde_json::json!({
            "type": "tool_search_call",
            "call_id": "call-1",
            "execution": "server",
            "status": "pending",
            "arguments": {"query": "read"}
        });

        let message = ChatMessage::tool(None, payload);

        assert_eq!(
            serde_json::from_str::<Value>(&message.content).unwrap(),
            serde_json::json!({
                "execution": "server",
                "status": "pending",
                "arguments": {"query": "read"}
            })
        );
    }

    #[test]
    fn tool_detection_excludes_developer_and_additional_tool_declarations() {
        assert!(!is_tool_payload(&serde_json::json!({
            "type": "additional_tools",
            "id": "at_1",
            "role": "developer",
            "tools": [{"type": "namespace", "name": "functions", "tools": []}]
        })));
        assert!(!is_tool_payload(&serde_json::json!({
            "role": "developer",
            "tools": [{"name": "exec"}]
        })));
        assert!(is_tool_payload(&serde_json::json!({
            "type": "toolCall",
            "id": "toolu_1",
            "name": "bash",
            "arguments": {"command": "ls"}
        })));
        assert!(is_tool_payload(&serde_json::json!({
            "role": "toolResult",
            "toolCallId": "toolu_1",
            "toolName": "bash",
            "content": [{"type": "text", "text": "ok"}],
            "isError": false
        })));
    }

    #[test]
    fn extracts_structured_tool_metadata_across_provider_shapes() {
        let ag = ChatMessage::tool(
            None,
            serde_json::json!({"name": "run_command", "args": {"CommandLine": "ls"}}),
        );
        assert_eq!(ag.metadata.tool_call_id, None);
        assert_eq!(
            ag.metadata.tool,
            Some(ToolMetadata {
                tool_name: Some("run_command".to_string()),
                arguments: Some(serde_json::json!({"CommandLine": "ls"})),
                result: None,
                is_error: None,
                status: None,
            })
        );

        let codex_ws = ChatMessage::tool(
            None,
            serde_json::json!({
                "type": "web_search_call",
                "id": "ws_1",
                "status": "completed",
                "action": {"type": "search", "query": "rust"}
            }),
        );
        assert_eq!(codex_ws.metadata.tool_call_id.as_deref(), Some("ws_1"));
        assert_eq!(
            codex_ws.metadata.tool,
            Some(ToolMetadata {
                tool_name: Some("web_search".to_string()),
                arguments: Some(serde_json::json!({"type": "search", "query": "rust"})),
                result: None,
                is_error: None,
                status: None,
            })
        );

        assert_eq!(status_is_error("DONE"), Some(false));
        assert_eq!(status_is_error("ERROR"), Some(true));
        assert_eq!(status_is_error("CANCELED"), Some(true));
        assert_eq!(status_is_error("INVALID"), Some(true));
        assert_eq!(status_is_error("RUNNING"), None);
        assert!(status_is_running("RUNNING"));
        assert!(status_is_running("in_progress"));
        assert!(status_is_running("executing"));
        assert!(!status_is_running("pending"));
        assert!(!status_is_running("scheduled"));
        assert!(!status_is_running("DONE"));

        let qoder_call = ChatMessage::tool(
            None,
            serde_json::json!({
                "type": "tool_use",
                "id": "fc_123",
                "callId": "call_other",
                "name": "Grep",
                "input": {"pattern": "TODO"}
            }),
        );
        // Must pick `id` (`fc_123`), matching Qoder `tool_result.tool_use_id`, rather than `callId`.
        assert_eq!(qoder_call.metadata.tool_call_id.as_deref(), Some("fc_123"));
        assert_eq!(
            qoder_call.metadata.tool,
            Some(ToolMetadata {
                tool_name: Some("Grep".to_string()),
                arguments: Some(serde_json::json!({"pattern": "TODO"})),
                result: None,
                is_error: None,
                status: None,
            })
        );

        let empty_call_id_fallback = ChatMessage::tool(
            None,
            serde_json::json!({
                "type": "tool_use",
                "call_id": "",
                "id": "fallback-id",
                "name": "Read"
            }),
        );
        assert_eq!(
            empty_call_id_fallback.metadata.tool_call_id.as_deref(),
            Some("fallback-id")
        );
    }
}
