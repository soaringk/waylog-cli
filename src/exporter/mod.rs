pub mod json;
pub mod markdown;

use crate::error::Result;
use crate::providers::base::{AssistantOutput, ChatMessage, ChatSession, MessageRole};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::fs;
use tokio::io::AsyncWriteExt;

/// Representation one exported session is written in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ExportFormat {
    /// Markdown for people to read.
    #[default]
    Markdown,
    /// Structured records for programs to consume.
    Json,
}

impl ExportFormat {
    /// File extension identifying exports written in this format.
    pub fn extension(self) -> &'static str {
        match self {
            Self::Markdown => "md",
            Self::Json => "json",
        }
    }
}

/// Shape of the exported session, independent of which sessions are selected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ExportOptions {
    pub format: ExportFormat,
    pub include_tool_calls: bool,
}

/// Sync state recovered from an existing export.
#[derive(Debug, Clone, Default)]
pub struct ExportHeader {
    pub session_id: Option<String>,
    pub provider: Option<String>,
    pub message_count: Option<usize>,
    pub include_tool_calls: Option<bool>,
}

/// Read the sync state an existing export records about itself.
pub async fn read_header(path: &Path, format: ExportFormat) -> Result<ExportHeader> {
    match format {
        ExportFormat::Markdown => markdown::parse_frontmatter(path).await,
        ExportFormat::Json => json::parse_header(path).await,
    }
}

/// Write one session in the requested representation via a same-directory temporary file
/// and atomic rename so concurrent readers never observe partial exports.
pub async fn write_session(
    path: &Path,
    session: &ChatSession,
    options: ExportOptions,
) -> Result<()> {
    let content = generate_session(session, options)?;
    atomic_write(path, content.as_bytes()).await
}

async fn atomic_write(path: &Path, content: &[u8]) -> Result<()> {
    static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);

    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("export");
    let temp_id = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
    let temp_path = parent.join(format!(
        ".{file_name}.waylog-tmp-{}-{temp_id}",
        std::process::id()
    ));

    let write_result = async {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp_path)
            .await?;
        file.write_all(content).await?;
        file.flush().await?;
        drop(file);
        fs::rename(&temp_path, path).await?;
        Ok::<(), std::io::Error>(())
    }
    .await;

    if let Err(error) = write_result {
        let _ = fs::remove_file(&temp_path).await;
        return Err(error.into());
    }
    Ok(())
}

pub(crate) fn generate_session(session: &ChatSession, options: ExportOptions) -> Result<String> {
    match options.format {
        ExportFormat::Markdown => Ok(markdown::generate(session, options.include_tool_calls)),
        ExportFormat::Json => json::generate(session, options.include_tool_calls),
    }
}

/// The project a session belongs to, absent when the provider recorded none.
pub(crate) fn project(session: &ChatSession) -> Option<std::borrow::Cow<'_, str>> {
    (!session.project_path.as_os_str().is_empty()).then(|| session.project_path.to_string_lossy())
}

/// Count the records an export represents. Tool records are opt-in, so they only
/// count when they are written.
pub fn message_count(session: &ChatSession, include_tool_calls: bool) -> usize {
    exported_messages(session, include_tool_calls).count()
}

/// The records an export contains, in the order the provider recorded them.
fn exported_messages(
    session: &ChatSession,
    include_tool_calls: bool,
) -> impl Iterator<Item = &ChatMessage> {
    session.messages.iter().filter(move |message| {
        include_tool_calls || message.role != MessageRole::Assistant(AssistantOutput::Tool)
    })
}

/// One step of a conversation. Both formats render this same shape.
pub(crate) enum Entry<'a> {
    /// One record the user or the provider contributed, kept where it was recorded.
    Standalone(&'a ChatMessage),
    /// A run of model output. This is the only turn boundary a provider makes
    /// observable: everything until the conversation returns to the user.
    AssistantTurn(Vec<Part<'a>>),
}

/// One step of model output. A tool request and its result are one step, so both formats
/// present a call together with what it returned.
pub(crate) type Part<'a> = Vec<&'a ChatMessage>;

/// Split a session into entries in recorded order. Model output groups into a turn;
/// every other record stands where it is, so a later user input stays at the point it
/// changed the assistant's course.
pub(crate) fn entries(session: &ChatSession, include_tool_calls: bool) -> Vec<Entry<'_>> {
    let mut entries = Vec::new();
    for message in exported_messages(session, include_tool_calls) {
        match (&message.role, entries.last_mut()) {
            (MessageRole::Assistant(_), Some(Entry::AssistantTurn(parts))) => {
                push_output(parts, message)
            }
            (MessageRole::Assistant(_), _) => {
                entries.push(Entry::AssistantTurn(vec![vec![message]]))
            }
            _ => entries.push(Entry::Standalone(message)),
        }
    }
    entries
}

/// Add one record of model output to the turn being built. A tool result joins the call
/// that carries the same native id or internal pairing key; without a match a record
/// stands on its own, in the order it was recorded.
fn push_output<'a>(parts: &mut Vec<Part<'a>>, message: &'a ChatMessage) {
    if message.role == MessageRole::Assistant(AssistantOutput::Tool)
        && (message.metadata.tool_call_id.is_some() || message.metadata.tool_pair_id.is_some())
    {
        let call = parts.iter_mut().find(|part| {
            part.len() == 1
                && part[0].role == MessageRole::Assistant(AssistantOutput::Tool)
                && same_tool_exchange(part[0], message)
        });
        if let Some(call) = call {
            call.push(message);
            return;
        }
    }
    parts.push(vec![message]);
}

fn same_tool_exchange(call: &ChatMessage, candidate: &ChatMessage) -> bool {
    if call.metadata.tool_pair_id.is_some() || candidate.metadata.tool_pair_id.is_some() {
        return call.metadata.tool_pair_id == candidate.metadata.tool_pair_id;
    }
    matches!(
        (
            call.metadata.tool_call_id.as_deref(),
            candidate.metadata.tool_call_id.as_deref(),
        ),
        (Some(a), Some(b)) if a == b
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::base::MessageMetadata;

    fn message(role: MessageRole) -> ChatMessage {
        ChatMessage {
            timestamp: None,
            role,
            content: "content".to_string(),
            metadata: MessageMetadata::default(),
        }
    }

    fn session(roles: impl IntoIterator<Item = MessageRole>) -> ChatSession {
        ChatSession {
            session_id: "session".to_string(),
            provider: "provider".to_string(),
            project_path: std::path::PathBuf::new(),
            started_at: None,
            updated_at: None,
            messages: roles.into_iter().map(message).collect(),
        }
    }

    fn tool(call_id: Option<&str>, content: &str) -> ChatMessage {
        let mut message = message(MessageRole::Assistant(AssistantOutput::Tool));
        message.content = content.to_string();
        message.metadata.tool_call_id = call_id.map(str::to_string);
        message
    }

    fn steps(session: &ChatSession) -> Vec<Vec<&str>> {
        entries(session, true)
            .iter()
            .flat_map(|entry| match entry {
                Entry::Standalone(_) => Vec::new(),
                Entry::AssistantTurn(parts) => parts
                    .iter()
                    .map(|part| part.iter().map(|record| record.content.as_str()).collect())
                    .collect(),
            })
            .collect()
    }

    #[test]
    fn a_tool_result_joins_the_call_that_shares_its_id() {
        let mut session = session([MessageRole::User]);
        session.messages.extend([
            tool(Some("a"), "call a"),
            tool(Some("b"), "call b"),
            tool(Some("a"), "result a"),
            tool(Some("b"), "result b"),
        ]);

        // Providers batch parallel calls, so a result is matched by id rather than by
        // sitting next to its call.
        assert_eq!(
            steps(&session),
            vec![vec!["call a", "result a"], vec!["call b", "result b"],]
        );
    }

    #[test]
    fn tool_records_without_a_matching_id_stay_in_recorded_order() {
        let mut session = session([MessageRole::User]);
        session.messages.extend([
            tool(None, "first"),
            tool(None, "second"),
            tool(Some("a"), "call a"),
            tool(Some("b"), "unanswered call b"),
            tool(Some("a"), "result a"),
            tool(Some("a"), "late record reusing id a"),
        ]);

        // Nothing links an id-less record to a call, an unanswered call has no result, and
        // an id already answered does not absorb a third record.
        assert_eq!(
            steps(&session),
            vec![
                vec!["first"],
                vec!["second"],
                vec!["call a", "result a"],
                vec!["unanswered call b"],
                vec!["late record reusing id a"],
            ]
        );
    }

    #[test]
    fn internal_tool_pair_id_pairs_idless_calls_and_isolates_asymmetric_or_duplicate_call_ids() {
        let mut call_1 = tool(None, "call 1");
        call_1.metadata.tool_pair_id = Some(1);
        let mut call_2 = tool(Some("dup"), "call 2");
        call_2.metadata.tool_pair_id = Some(2);
        let mut result_1 = tool(None, "result 1");
        result_1.metadata.tool_pair_id = Some(1);
        // Asymmetric tool_pair_id (None vs Some(2)) must NOT fall through to matching tool_call_id.
        let orphan_same_call_id = tool(Some("dup"), "orphan dup");
        let mut call_3 = tool(Some("dup"), "call 3");
        call_3.metadata.tool_pair_id = Some(3);
        let mut result_3 = tool(Some("dup"), "result 3");
        result_3.metadata.tool_pair_id = Some(3);

        let mut session = session([MessageRole::User]);
        session.messages.extend([
            call_1,
            call_2,
            result_1,
            orphan_same_call_id,
            call_3,
            result_3,
        ]);

        assert_eq!(
            steps(&session),
            vec![
                vec!["call 1", "result 1"],
                vec!["call 2"],
                vec!["orphan dup"],
                vec!["call 3", "result 3"],
            ]
        );
    }

    #[test]
    fn each_format_owns_one_extension() {
        assert_eq!(ExportFormat::default(), ExportFormat::Markdown);
        assert_eq!(ExportFormat::Markdown.extension(), "md");
        assert_eq!(ExportFormat::Json.extension(), "json");
    }

    #[test]
    fn one_run_of_model_output_becomes_one_turn() {
        let session = session([
            MessageRole::User,
            MessageRole::Assistant(AssistantOutput::Reasoning),
            MessageRole::Assistant(AssistantOutput::Tool),
            MessageRole::Assistant(AssistantOutput::Message),
            MessageRole::User,
            MessageRole::Assistant(AssistantOutput::Message),
            MessageRole::System,
        ]);

        let shape = entries(&session, true)
            .iter()
            .map(|entry| match entry {
                Entry::Standalone(message) => format!("{:?}", message.role),
                Entry::AssistantTurn(parts) => format!("turn of {}", parts.len()),
            })
            .collect::<Vec<_>>();

        assert_eq!(shape, ["User", "turn of 3", "User", "turn of 1", "System"]);
    }

    #[test]
    fn excluded_tool_records_do_not_split_a_turn() {
        let session = session([
            MessageRole::Assistant(AssistantOutput::Reasoning),
            MessageRole::Assistant(AssistantOutput::Tool),
            MessageRole::Assistant(AssistantOutput::Message),
        ]);

        assert_eq!(message_count(&session, false), 2);
        match entries(&session, false).as_slice() {
            [Entry::AssistantTurn(parts)] => assert_eq!(parts.len(), 2),
            other => panic!("expected one turn, got {} entries", other.len()),
        }
    }

    #[tokio::test]
    async fn atomic_write_replaces_existing_file_and_cleans_up_temp_files() {
        let dir = tempfile::TempDir::new().unwrap();
        let target = dir.path().join("session.md");

        let mut first = session([MessageRole::User]);
        first.messages[0].content = "first version".to_string();
        write_session(&target, &first, ExportOptions::default())
            .await
            .unwrap();
        assert!(tokio::fs::read_to_string(&target)
            .await
            .unwrap()
            .contains("first version"));
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);

        let mut second = session([MessageRole::User]);
        second.messages[0].content = "second version".to_string();
        write_session(&target, &second, ExportOptions::default())
            .await
            .unwrap();
        let updated = tokio::fs::read_to_string(&target).await.unwrap();
        assert!(updated.contains("second version"));
        assert!(!updated.contains("first version"));
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);

        // Renaming over a directory fails and must clean up its temporary file.
        let blocking_dir = dir.path().join("occupied.md");
        std::fs::create_dir(&blocking_dir).unwrap();
        assert!(
            write_session(&blocking_dir, &second, ExportOptions::default())
                .await
                .is_err()
        );
        let entries: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(!entries.iter().any(|name| name.contains(".waylog-tmp-")));
    }
}
