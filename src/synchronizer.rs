use crate::error::Result;
use crate::exporter::{self, ExportOptions};
use crate::providers::base::Provider;
use crate::session::SessionTracker;
use crate::utils::path;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use tracing::debug;

/// Filters parsed sessions during `--recursive` pulls against a root directory.
///
/// Sessions without a recorded `project_path` are preserved. Sessions with a
/// recorded path must equal `root` or sit under it, excluding `.waylog` and,
/// unless `include_hidden` is set, any `.`-prefixed descendant component.
#[derive(Debug, Clone)]
pub(crate) struct RecursiveScope {
    root: PathBuf,
    include_hidden: bool,
}

impl RecursiveScope {
    pub(crate) fn new(root: &Path, include_hidden: bool) -> Self {
        Self {
            root: normalize_scope_path(root),
            include_hidden,
        }
    }

    pub(crate) fn matches(&self, project_path: &Path) -> bool {
        if project_path.as_os_str().is_empty() {
            return true;
        }

        let normalized = normalize_scope_path(project_path);
        let Ok(relative) = normalized.strip_prefix(&self.root) else {
            return false;
        };

        for component in relative.components() {
            if let Component::Normal(name) = component {
                let name = name.to_string_lossy();
                if name == crate::init::WAYLOG_DIR {
                    return false;
                }
                if !self.include_hidden && name.starts_with('.') {
                    return false;
                }
            }
        }

        true
    }
}

fn lexical_clean(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => out.push(prefix.as_os_str()),
            Component::RootDir => out.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => match out.components().next_back() {
                Some(Component::Normal(_)) => {
                    out.pop();
                }
                Some(Component::RootDir) | Some(Component::Prefix(_)) => {}
                None | Some(Component::ParentDir) | Some(Component::CurDir) => {
                    out.push(component.as_os_str());
                }
            },
            Component::Normal(part) => out.push(part),
        }
    }
    out
}

fn normalize_scope_path(path: &Path) -> PathBuf {
    let cleaned = lexical_clean(path);
    if let Ok(canonical) = std::fs::canonicalize(&cleaned) {
        return canonical;
    }

    let mut tail = Vec::new();
    let mut cursor = cleaned.as_path();
    while let Some(name) = cursor.file_name() {
        tail.push(name.to_os_string());
        let Some(parent) = cursor.parent() else {
            break;
        };
        if parent.as_os_str().is_empty() {
            break;
        }
        if let Ok(mut canonical) = std::fs::canonicalize(parent) {
            for segment in tail.into_iter().rev() {
                canonical.push(segment);
            }
            return canonical;
        }
        cursor = parent;
    }

    cleaned
}

/// Synchronizes parsed provider conversations with their local exports.
pub(crate) struct Synchronizer {
    provider: Arc<dyn Provider>,
    history_dir: PathBuf,
    tracker: Arc<SessionTracker>,
    options: ExportOptions,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum SyncStatus {
    Synced { new_messages: usize },
    UpToDate,
    Skipped,
    Failed(String),
}

impl Synchronizer {
    pub(crate) fn new(
        provider: Arc<dyn Provider>,
        history_dir: PathBuf,
        tracker: Arc<SessionTracker>,
        options: ExportOptions,
    ) -> Self {
        Self {
            provider,
            history_dir,
            tracker,
            options,
        }
    }

    pub(crate) async fn sync_selected_paths(
        &self,
        session_paths: Vec<PathBuf>,
        force: bool,
        session_id: Option<&str>,
        recursive_scope: Option<&RecursiveScope>,
    ) -> Vec<(PathBuf, SyncStatus)> {
        let mut results = Vec::new();
        for session_path in session_paths {
            match self
                .provider
                .parse_sessions(&session_path, session_id)
                .await
            {
                Ok(sessions) => {
                    for session in sessions {
                        match session {
                            Ok(session) => {
                                if let Some(scope) = recursive_scope {
                                    if !scope.matches(&session.project_path) {
                                        continue;
                                    }
                                }
                                let status = match self.sync_parsed_session(session, force).await {
                                    Ok(status) => status,
                                    Err(error) => SyncStatus::Failed(error.to_string()),
                                };
                                results.push((session_path.clone(), status));
                            }
                            Err(error) => results.push((
                                session_path.clone(),
                                SyncStatus::Failed(format!("Parse error: {error}")),
                            )),
                        }
                    }
                }
                Err(error) => results.push((
                    session_path,
                    SyncStatus::Failed(format!("Parse error: {error}")),
                )),
            }
        }
        results
    }

    async fn sync_parsed_session(
        &self,
        session: crate::providers::base::ChatSession,
        force: bool,
    ) -> Result<SyncStatus> {
        let previous = self.tracker.get_session(&session.session_id).await;
        if session.messages.is_empty() && previous.is_none() {
            return Ok(SyncStatus::Skipped);
        }

        // 2. Check state
        let (export_path, mut synced_count, previous_include_tool_calls) =
            if let Some(state) = previous {
                (
                    state.export_path,
                    state.synced_message_count,
                    state.include_tool_calls,
                )
            } else {
                (
                    self.history_dir.join(session_export_filename(
                        &session,
                        self.provider.name(),
                        self.options.format,
                    )),
                    0,
                    self.options.include_tool_calls,
                )
            };

        // 3. Handle force/missing file
        if force
            || previous_include_tool_calls != self.options.include_tool_calls
            || (!export_path.exists() && synced_count > 0)
        {
            synced_count = 0;
        }

        // A provider can replace content or metadata without changing the record count.
        let total_messages = exporter::message_count(&session, self.options.include_tool_calls);
        if !force && synced_count == total_messages {
            match tokio::fs::read_to_string(&export_path).await {
                Ok(existing) if existing == exporter::generate_session(&session, self.options)? => {
                    return Ok(SyncStatus::UpToDate);
                }
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        let new_messages = total_messages.saturating_sub(synced_count);

        // 5. Write to file
        if let Some(parent) = export_path.parent() {
            path::ensure_dir_exists(parent)?;
        }

        exporter::write_session(&export_path, &session, self.options).await?;

        // 6. Update state
        self.tracker
            .update_session(
                session.session_id.clone(),
                export_path.clone(),
                total_messages,
                self.options.include_tool_calls,
            )
            .await;

        // Log purely for debug, UI is handled by caller
        debug!(
            "Synced {} messages to {}",
            new_messages,
            export_path.display()
        );

        Ok(SyncStatus::Synced { new_messages })
    }
}

pub(crate) fn session_export_filename(
    session: &crate::providers::base::ChatSession,
    provider_name: &str,
    format: exporter::ExportFormat,
) -> String {
    let slug = session
        .messages
        .iter()
        .find(|m| m.role == crate::providers::base::MessageRole::User)
        .map(|m| crate::utils::string::slugify(&m.content))
        .unwrap_or_else(|| crate::utils::string::slugify(&session.session_id));
    let session_id = session_id_filename_component(&session.session_id);
    let timestamp = session
        .started_at
        .as_ref()
        .map(|value| value.format("%Y-%m-%d_%H-%M-%SZ").to_string())
        .unwrap_or_else(|| "unknown-time".to_string());

    format!(
        "{}-{}-{}-{}.{}",
        timestamp,
        provider_name,
        session_id,
        slug,
        format.extension()
    )
}

fn session_id_filename_component(session_id: &str) -> String {
    session_id
        .bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' => {
                (byte as char).to_string()
            }
            _ => format!("%{byte:02X}"),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exporter::ExportFormat;
    use crate::providers::base::{
        AssistantOutput, ChatMessage, ChatSession, MessageMetadata, MessageRole, Provider,
    };
    use async_trait::async_trait;
    use chrono::{TimeZone, Utc};
    use std::path::Path;
    use tempfile::TempDir;

    struct MockProvider {
        session_path: PathBuf,
        session: ChatSession,
    }

    fn two_message_session(
        session_id: &str,
        project_path: PathBuf,
        timestamp: chrono::DateTime<Utc>,
    ) -> ChatSession {
        ChatSession {
            session_id: session_id.to_string(),
            provider: "mock".to_string(),
            project_path,
            started_at: Some(timestamp),
            updated_at: Some(timestamp),
            messages: vec![
                ChatMessage {
                    timestamp: Some(timestamp),
                    role: MessageRole::User,
                    content: "First message".to_string(),
                    metadata: MessageMetadata::default(),
                },
                ChatMessage {
                    timestamp: Some(timestamp),
                    role: MessageRole::Assistant(AssistantOutput::Message),
                    content: "Second message".to_string(),
                    metadata: MessageMetadata::default(),
                },
            ],
        }
    }

    #[test]
    fn missing_start_time_uses_an_explicit_filename_marker() {
        let session = ChatSession {
            session_id: "session-1".to_string(),
            provider: "mock".to_string(),
            project_path: PathBuf::from("/tmp/project"),
            started_at: None,
            updated_at: None,
            messages: vec![ChatMessage {
                timestamp: None,
                role: MessageRole::User,
                content: "First message".to_string(),
                metadata: MessageMetadata::default(),
            }],
        };

        assert_eq!(
            session_export_filename(&session, "mock", ExportFormat::Markdown),
            "unknown-time-mock-session-1-first-message.md"
        );
    }

    #[tokio::test]
    async fn equal_count_edits_and_a_rewind_to_empty_refresh_both_formats() {
        for format in [ExportFormat::Markdown, ExportFormat::Json] {
            let dir = TempDir::new().unwrap();
            let history = dir.path().join("out");
            let source = dir.path().join("session.jsonl");
            let options = ExportOptions {
                format,
                ..Default::default()
            };
            let timestamp = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
            let mut session = two_message_session("edited", dir.path().to_path_buf(), timestamp);
            for (content, expected) in [
                ("original answer", SyncStatus::Synced { new_messages: 2 }),
                ("replaced answer", SyncStatus::Synced { new_messages: 0 }),
                ("replaced answer", SyncStatus::UpToDate),
            ] {
                session.messages[1].content = content.to_string();
                let tracker =
                    Arc::new(SessionTracker::new(&history, "mock", format).await.unwrap());
                let provider = Arc::new(MockProvider {
                    session_path: source.clone(),
                    session: session.clone(),
                });
                let status = Synchronizer::new(provider, history.clone(), tracker, options)
                    .sync_selected_paths(vec![source.clone()], false, None, None)
                    .await
                    .pop()
                    .unwrap()
                    .1;
                assert_eq!(status, expected);
            }
            let file = history.join(session_export_filename(&session, "mock", format));
            let content = tokio::fs::read_to_string(&file).await.unwrap();
            assert!(content.contains("replaced answer"));
            assert!(!content.contains("original answer"));

            session.messages.clear();
            session.started_at = None;
            session.updated_at = None;
            let tracker = Arc::new(SessionTracker::new(&history, "mock", format).await.unwrap());
            let provider = Arc::new(MockProvider {
                session_path: source.clone(),
                session,
            });
            let status = Synchronizer::new(provider, history.clone(), tracker, options)
                .sync_selected_paths(vec![source.clone()], false, None, None)
                .await
                .pop()
                .unwrap()
                .1;
            assert_eq!(status, SyncStatus::Synced { new_messages: 0 });
            let content = tokio::fs::read_to_string(&file).await.unwrap();
            assert!(!content.contains("replaced answer"));
            let header = exporter::read_header(&file, format).await.unwrap();
            assert_eq!(header.message_count, Some(0));
            assert_eq!(std::fs::read_dir(history).unwrap().count(), 1);
        }
    }

    #[tokio::test]
    async fn equal_count_model_metadata_change_refreshes_json() {
        let dir = TempDir::new().unwrap();
        let history = dir.path().join("out");
        let source = dir.path().join("session.jsonl");
        let options = ExportOptions {
            format: ExportFormat::Json,
            ..Default::default()
        };
        let timestamp = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
        let mut session = two_message_session("metadata", dir.path().to_path_buf(), timestamp);
        for model in [None, Some("recorded-model")] {
            session.messages[1].metadata.model = model.map(str::to_string);
            let tracker = Arc::new(
                SessionTracker::new(&history, "mock", ExportFormat::Json)
                    .await
                    .unwrap(),
            );
            let provider = Arc::new(MockProvider {
                session_path: source.clone(),
                session: session.clone(),
            });
            let status = Synchronizer::new(provider, history.clone(), tracker, options)
                .sync_selected_paths(vec![source.clone()], false, None, None)
                .await
                .pop()
                .unwrap()
                .1;
            assert!(matches!(status, SyncStatus::Synced { .. }));
        }
        let file = history.join(session_export_filename(
            &session,
            "mock",
            ExportFormat::Json,
        ));
        let value: serde_json::Value =
            serde_json::from_slice(&tokio::fs::read(file).await.unwrap()).unwrap();
        assert_eq!(value["turns"][1]["parts"][0]["model"], "recorded-model");
    }

    #[async_trait]
    impl Provider for MockProvider {
        fn name(&self) -> &str {
            "mock"
        }

        async fn parse_session(&self, file_path: &Path) -> Result<ChatSession> {
            assert_eq!(file_path, self.session_path);
            Ok(self.session.clone())
        }

        async fn get_all_sessions(&self, _project_path: &Path) -> Result<Vec<PathBuf>> {
            Ok(vec![self.session_path.clone()])
        }

        async fn get_all_local_sessions(&self) -> Result<Vec<PathBuf>> {
            Ok(vec![self.session_path.clone()])
        }

        fn has_history(&self) -> bool {
            true
        }
    }

    #[tokio::test]
    async fn synchronization_replaces_stale_markdown() {
        let temp_dir = TempDir::new().unwrap();
        let tracking_root = temp_dir.path().join("tracking-root");
        let target_project = temp_dir.path().join("tracking-root").join("nested-project");
        let session_path = temp_dir.path().join("session.jsonl");
        let history_dir = path::get_waylog_dir(&tracking_root);
        let markdown_path = history_dir.join("old-session.md");

        tokio::fs::create_dir_all(&history_dir).await.unwrap();
        tokio::fs::create_dir_all(&target_project).await.unwrap();

        let now = Utc.with_ymd_and_hms(2026, 4, 7, 3, 39, 25).unwrap();
        let session = two_message_session("session-1", target_project.clone(), now);

        tokio::fs::write(
            &markdown_path,
            r#"---
provider: mock
session_id: session-1
project: /tmp/project
started_at: 2026-04-07T03:39:25Z
updated_at: 2026-04-07T03:39:25Z
message_count: 1
---

# First message

## 👤 User (2026-04-07 03:39:25 UTC)

First message

## 🤖 Assistant (2026-04-07 03:39:25 UTC)

Second message

## 🤖 Assistant (2026-04-07 03:39:25 UTC)

Second message
"#,
        )
        .await
        .unwrap();

        let provider = Arc::new(MockProvider {
            session_path: session_path.clone(),
            session,
        });
        let tracker = Arc::new(
            SessionTracker::new(&history_dir, provider.name(), ExportFormat::Markdown)
                .await
                .unwrap(),
        );
        let synchronizer = Synchronizer::new(
            provider,
            history_dir.clone(),
            tracker,
            ExportOptions::default(),
        );

        let status = synchronizer
            .sync_selected_paths(vec![session_path.clone()], false, None, None)
            .await
            .pop()
            .unwrap()
            .1;
        assert!(matches!(status, SyncStatus::Synced { new_messages: 1 }));

        let content = tokio::fs::read_to_string(&markdown_path).await.unwrap();
        assert!(content.contains("message_count: 2"));
        assert_eq!(content.matches("Second message").count(), 1);

        let tracker = Arc::new(
            SessionTracker::new(&history_dir, "mock", ExportFormat::Markdown)
                .await
                .unwrap(),
        );
        let provider = Arc::new(MockProvider {
            session_path: session_path.clone(),
            session: two_message_session("session-1", target_project.clone(), now),
        });
        let synchronizer =
            Synchronizer::new(provider, history_dir, tracker, ExportOptions::default());

        let status = synchronizer
            .sync_selected_paths(vec![session_path.clone()], false, None, None)
            .await
            .pop()
            .unwrap()
            .1;
        assert_eq!(status, SyncStatus::UpToDate);
    }

    #[tokio::test]
    async fn changing_tool_output_mode_rewrites_existing_markdown() {
        let temp_dir = TempDir::new().unwrap();
        let project = temp_dir.path().join("project");
        let session_path = temp_dir.path().join("session.jsonl");
        let history_dir = path::get_waylog_dir(&project);
        tokio::fs::create_dir_all(&project).await.unwrap();
        let now = Utc.with_ymd_and_hms(2026, 7, 22, 0, 0, 0).unwrap();
        let mut session = two_message_session("session-1", project.clone(), now);
        session.messages.insert(
            1,
            ChatMessage {
                timestamp: Some(now),
                role: MessageRole::Assistant(AssistantOutput::Tool),
                content: r#"{"name":"read","input":{"path":"src/main.rs"}}"#.to_string(),
                metadata: MessageMetadata::default(),
            },
        );

        let provider = Arc::new(MockProvider {
            session_path: session_path.clone(),
            session: session.clone(),
        });
        let tracker = Arc::new(
            SessionTracker::new(&history_dir, provider.name(), ExportFormat::Markdown)
                .await
                .unwrap(),
        );
        Synchronizer::new(
            provider,
            history_dir.clone(),
            tracker,
            ExportOptions::default(),
        )
        .sync_selected_paths(vec![session_path.clone()], false, None, None)
        .await
        .pop()
        .unwrap()
        .1;

        let markdown_path = tokio::fs::read_dir(&history_dir)
            .await
            .unwrap()
            .next_entry()
            .await
            .unwrap()
            .unwrap()
            .path();
        assert!(!tokio::fs::read_to_string(&markdown_path)
            .await
            .unwrap()
            .contains("🛠️ Tool"));

        let provider = Arc::new(MockProvider {
            session_path: session_path.clone(),
            session,
        });
        let tracker = Arc::new(
            SessionTracker::new(&history_dir, provider.name(), ExportFormat::Markdown)
                .await
                .unwrap(),
        );
        let status = Synchronizer::new(
            provider,
            history_dir,
            tracker,
            ExportOptions {
                include_tool_calls: true,
                ..Default::default()
            },
        )
        .sync_selected_paths(vec![session_path.clone()], false, None, None)
        .await
        .pop()
        .unwrap()
        .1;

        assert!(matches!(status, SyncStatus::Synced { new_messages: 3 }));
        let markdown = tokio::fs::read_to_string(markdown_path).await.unwrap();
        assert!(markdown.contains("include_tool_calls: true"));
        assert!(markdown.contains("🛠️ Tool"));
    }

    #[test]
    fn session_markdown_filename_includes_session_id() {
        let started_at = Utc.with_ymd_and_hms(2026, 4, 7, 3, 39, 25).unwrap();
        let session = ChatSession {
            session_id: "session-1".to_string(),
            provider: "mock".to_string(),
            project_path: PathBuf::from("/project"),
            started_at: Some(started_at),
            updated_at: Some(started_at),
            messages: vec![ChatMessage {
                timestamp: Some(started_at),
                role: MessageRole::User,
                content: "Same title".to_string(),
                metadata: MessageMetadata::default(),
            }],
        };

        assert_eq!(
            session_export_filename(&session, "mock", ExportFormat::Markdown),
            "2026-04-07_03-39-25Z-mock-session-1-same-title.md"
        );
    }

    #[test]
    fn session_id_filename_component_is_safe_and_not_truncated() {
        let session_id = "rollout-2026-07-20T11:41:43-019f7d9d-8583-7260-b494-56fb96900012";

        assert_eq!(
            session_id_filename_component(session_id),
            "rollout-2026-07-20T11%3A41%3A43-019f7d9d-8583-7260-b494-56fb96900012"
        );
    }

    #[test]
    fn recursive_scope_filters_paths_and_preserves_unscoped_sessions() {
        let temp_dir = TempDir::new().unwrap();
        let root = temp_dir.path().join("code");
        let visible = root.join("app").join("nested");
        let hidden = root.join(".worktree").join("app");
        let nested_hidden = root.join("app").join(".claude");
        let waylog = root.join(".waylog").join("history");
        let nested_waylog = root.join("app").join(".waylog");
        let sibling = temp_dir.path().join("code-other");
        let outside = temp_dir.path().join("elsewhere");
        std::fs::create_dir_all(&visible).unwrap();
        std::fs::create_dir_all(&hidden).unwrap();

        let default_scope = RecursiveScope::new(&root, false);
        assert!(default_scope.matches(Path::new("")));
        assert!(default_scope.matches(&root));
        assert!(default_scope.matches(&visible));
        assert!(default_scope.matches(&root.join("deleted-repo").join("sub")));
        assert!(!default_scope.matches(&hidden));
        assert!(!default_scope.matches(&nested_hidden));
        assert!(!default_scope.matches(&waylog));
        assert!(!default_scope.matches(&nested_waylog));
        assert!(!default_scope.matches(&sibling));
        assert!(!default_scope.matches(&outside));

        let hidden_scope = RecursiveScope::new(&root, true);
        assert!(hidden_scope.matches(Path::new("")));
        assert!(hidden_scope.matches(&root));
        assert!(hidden_scope.matches(&visible));
        assert!(hidden_scope.matches(&hidden));
        assert!(hidden_scope.matches(&nested_hidden));
        assert!(!hidden_scope.matches(&waylog));
        assert!(!hidden_scope.matches(&nested_waylog));
        assert!(!hidden_scope.matches(&outside));
    }

    #[test]
    fn recursive_scope_allows_root_under_hidden_ancestor() {
        let temp_dir = TempDir::new().unwrap();
        let hidden_root = temp_dir.path().join(".workspace").join("code");
        let visible_child = hidden_root.join("repo");
        let hidden_child = hidden_root.join(".hidden-repo");
        std::fs::create_dir_all(&visible_child).unwrap();

        let scope = RecursiveScope::new(&hidden_root, false);
        assert!(scope.matches(&hidden_root));
        assert!(scope.matches(&visible_child));
        assert!(!scope.matches(&hidden_child));
    }
}
