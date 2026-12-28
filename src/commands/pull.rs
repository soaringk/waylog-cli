use crate::error::{Result, WaylogError};
use crate::exporter::ExportOptions;
use crate::output::Output;
use crate::providers::base::Provider;
use crate::synchronizer::{RecursiveScope, SyncStatus};
use crate::{providers, session, synchronizer};
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use tracing::debug;
use walkdir::WalkDir;

pub struct PullOptions {
    pub provider_name: Option<String>,
    pub force: bool,
    pub all: bool,
    pub recursive: bool,
    pub include_hidden: bool,
    pub include_subagents: bool,
    pub include_auto_reviews: bool,
    pub session_id: Option<String>,
    pub source: Option<PathBuf>,
    pub output_dir: Option<PathBuf>,
    pub export: ExportOptions,
    pub verbose: bool,
}

pub async fn handle_pull(
    options: PullOptions,
    project_path: PathBuf,
    output: &mut Output,
) -> Result<()> {
    let provider_was_selected = options.provider_name.is_some();
    let discovery = providers::DiscoveryOptions {
        include_subagents: options.include_subagents,
        include_auto_reviews: options.include_auto_reviews,
    };
    let providers_to_sync = if let Some(ref name) = options.provider_name {
        vec![providers::get_provider_with_options(name, discovery)?]
    } else {
        providers::list_providers()
            .into_iter()
            .map(|name| providers::get_provider_with_options(name, discovery))
            .collect::<Result<Vec<_>>>()?
    };

    pull_with_providers(
        options,
        project_path,
        providers_to_sync,
        provider_was_selected,
        output,
    )
    .await
}

async fn pull_with_providers(
    options: PullOptions,
    project_path: PathBuf,
    providers_to_sync: Vec<Arc<dyn Provider>>,
    provider_was_selected: bool,
    output: &mut Output,
) -> Result<()> {
    let PullOptions {
        provider_name: _,
        force,
        all,
        recursive,
        include_hidden,
        include_subagents: _,
        include_auto_reviews: _,
        session_id,
        source,
        output_dir,
        export,
        verbose,
    } = options;
    output.pull_start(&project_path, all, recursive, include_hidden)?;

    let recursive_scope = if recursive && !all && source.is_none() {
        Some(RecursiveScope::new(&project_path, include_hidden))
    } else {
        None
    };
    let history_dir =
        output_dir.unwrap_or_else(|| crate::utils::path::get_waylog_dir(&project_path));

    let mut total_synced = 0;
    let mut total_uptodate = 0;
    let mut total_tasks = 0;
    let mut total_failed = 0;

    for provider in providers_to_sync {
        if !provider_was_selected && !provider.has_history() {
            debug!("Skipping {} (no local history)", provider.name());
            continue;
        }

        let tracker = Arc::new(
            session::SessionTracker::new(&history_dir, provider.name(), export.format).await?,
        );
        let synchronizer =
            synchronizer::Synchronizer::new(provider.clone(), history_dir.clone(), tracker, export);

        let session_paths = if let Some(source) = &source {
            let paths = collect_source_paths(source)?;
            if source.is_dir() {
                let paths = provider.select_source_paths(paths).await?;
                if paths.is_empty() {
                    return Err(WaylogError::PathError(format!(
                        "No {} history artifacts found in {}",
                        provider.name(),
                        source.display()
                    )));
                }
                paths
            } else {
                paths
            }
        } else if all || recursive {
            provider.get_all_local_sessions().await?
        } else if let Some(session_id) = &session_id {
            let session_path = provider
                .find_session(&project_path, session_id)
                .await?
                .ok_or_else(|| WaylogError::SessionNotFound {
                    provider: provider.name().to_string(),
                    session_id: session_id.clone(),
                })?;
            vec![session_path]
        } else {
            provider.get_all_sessions(&project_path).await?
        };

        let results = synchronizer
            .sync_selected_paths(
                session_paths,
                force,
                session_id.as_deref(),
                recursive_scope.as_ref(),
            )
            .await;
        if results.is_empty() {
            if let Some(session_id) = &session_id {
                return Err(WaylogError::SessionNotFound {
                    provider: provider.name().to_string(),
                    session_id: session_id.clone(),
                });
            }
        }
        total_tasks += results.len();

        output.provider_header(provider.name(), results.len())?;

        let mut provider_uptodate = 0;
        let mut provider_synced = 0;
        let mut provider_skipped = 0;

        for (path, status) in results {
            let filename = path.file_name().unwrap_or_default().to_string_lossy();
            match status {
                SyncStatus::Synced { new_messages } => {
                    output.synced(&filename, new_messages, verbose)?;
                    provider_synced += 1;
                }
                SyncStatus::UpToDate => {
                    output.up_to_date(&filename, verbose)?;
                    provider_uptodate += 1;
                }
                SyncStatus::Failed(e) => {
                    output.failed(&filename, &e)?;
                    total_failed += 1;
                }
                SyncStatus::Skipped => {
                    output.skipped(&filename, verbose)?;
                    provider_skipped += 1;
                }
            }
        }

        if !verbose {
            output.summary_compact(provider_synced, provider_uptodate)?;
        }
        if verbose && provider_skipped > 0 {
            output.skipped(&format!("{} sessions", provider_skipped), verbose)?;
        }

        total_synced += provider_synced;
        total_uptodate += provider_uptodate;
    }

    if all_tasks_failed(total_tasks, total_failed) {
        return Err(WaylogError::AllSessionsFailed(total_failed));
    }

    output.summary(total_synced, total_uptodate, total_failed, &history_dir)?;

    Ok(())
}

fn all_tasks_failed(total: usize, failed: usize) -> bool {
    total > 0 && failed == total
}

fn collect_source_paths(source: &Path) -> Result<Vec<PathBuf>> {
    if source.is_file() {
        return Ok(vec![source.to_path_buf()]);
    }
    if !source.is_dir() {
        return Err(WaylogError::PathError(format!(
            "Session source not found: {}",
            source.display()
        )));
    }

    let mut paths = Vec::new();
    for entry in WalkDir::new(source).follow_links(false) {
        let entry = entry.map_err(|error| WaylogError::PathError(error.to_string()))?;
        if entry.file_type().is_file() {
            paths.push(entry.into_path());
        }
    }
    paths.sort();

    if paths.is_empty() {
        return Err(WaylogError::PathError(format!(
            "Session source contains no files: {}",
            source.display()
        )));
    }
    Ok(paths)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::base::{
        ChatMessage, ChatSession, MessageMetadata, MessageRole, Provider,
    };
    use async_trait::async_trait;
    use chrono::Utc;
    use std::collections::HashMap;
    use std::fs;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tempfile::TempDir;

    struct MockProvider {
        sessions_by_project: HashMap<PathBuf, Vec<PathBuf>>,
        local_sessions: Vec<PathBuf>,
        session_projects: HashMap<PathBuf, PathBuf>,
        history_available: bool,
        project_scoped: bool,
        get_all_calls: AtomicUsize,
        get_all_local_calls: AtomicUsize,
    }

    #[async_trait]
    impl Provider for MockProvider {
        fn name(&self) -> &str {
            "mock"
        }

        fn is_project_scoped(&self) -> bool {
            self.project_scoped
        }

        async fn parse_session(&self, file_path: &Path) -> Result<ChatSession> {
            let session_id = file_path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .unwrap_or("mock")
                .to_string();
            let content = fs::read_to_string(file_path).unwrap_or_else(|_| "hello".to_string());
            let project_path = self
                .session_projects
                .get(file_path)
                .cloned()
                .unwrap_or_else(|| PathBuf::from("/project"));
            let fixed_time = chrono::DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
                .unwrap()
                .with_timezone(&Utc);
            Ok(ChatSession {
                session_id,
                provider: self.name().to_string(),
                project_path,
                started_at: Some(fixed_time),
                updated_at: Some(fixed_time),
                messages: vec![ChatMessage {
                    timestamp: Some(fixed_time),
                    role: MessageRole::User,
                    content,
                    metadata: MessageMetadata::default(),
                }],
            })
        }

        async fn get_all_sessions(&self, project_path: &Path) -> Result<Vec<PathBuf>> {
            self.get_all_calls.fetch_add(1, Ordering::Relaxed);
            Ok(self
                .sessions_by_project
                .get(project_path)
                .cloned()
                .unwrap_or_default())
        }

        async fn get_all_local_sessions(&self) -> Result<Vec<PathBuf>> {
            self.get_all_local_calls.fetch_add(1, Ordering::Relaxed);
            Ok(self.local_sessions.clone())
        }

        fn has_history(&self) -> bool {
            self.history_available
        }
    }

    #[tokio::test]
    async fn recursive_pull_filters_sessions_in_one_local_scan_and_respects_hidden() {
        let temp_dir = TempDir::new().unwrap();
        let root = temp_dir.path().join("workspace");
        let visible_dir = root.join("app").join("nested");
        let hidden_dir = root.join(".hidden").join("app");
        let waylog_dir = root.join(".waylog").join("history");
        let outside_dir = temp_dir.path().join("outside");
        fs::create_dir_all(&visible_dir).unwrap();
        fs::create_dir_all(&hidden_dir).unwrap();
        fs::create_dir_all(&waylog_dir).unwrap();
        fs::create_dir_all(&outside_dir).unwrap();

        let s_root = temp_dir.path().join("s-root.jsonl");
        let s_visible = temp_dir.path().join("s-visible.jsonl");
        let s_unscoped = temp_dir.path().join("s-unscoped.jsonl");
        let s_hidden = temp_dir.path().join("s-hidden.jsonl");
        let s_waylog = temp_dir.path().join("s-waylog.jsonl");
        let s_outside = temp_dir.path().join("s-outside.jsonl");
        for (path, body) in [
            (&s_root, "root session"),
            (&s_visible, "visible session"),
            (&s_unscoped, "unscoped session"),
            (&s_hidden, "hidden session"),
            (&s_waylog, "waylog session"),
            (&s_outside, "outside session"),
        ] {
            fs::write(path, body).unwrap();
        }

        let provider = Arc::new(MockProvider {
            sessions_by_project: HashMap::new(),
            local_sessions: vec![
                s_root.clone(),
                s_visible.clone(),
                s_unscoped.clone(),
                s_hidden.clone(),
                s_waylog.clone(),
                s_outside.clone(),
            ],
            session_projects: HashMap::from([
                (s_root.clone(), root.clone()),
                (s_visible.clone(), visible_dir.clone()),
                (s_unscoped.clone(), PathBuf::new()),
                (s_hidden.clone(), hidden_dir.clone()),
                (s_waylog.clone(), waylog_dir.clone()),
                (s_outside.clone(), outside_dir.clone()),
            ]),
            history_available: true,
            project_scoped: false,
            get_all_calls: AtomicUsize::new(0),
            get_all_local_calls: AtomicUsize::new(0),
        });

        let out_default = temp_dir.path().join("out-default");
        let mut output = Output::new(true, false);
        pull_with_providers(
            PullOptions {
                provider_name: Some("mock".to_string()),
                force: false,
                all: false,
                recursive: true,
                include_hidden: false,
                include_subagents: false,
                include_auto_reviews: false,
                session_id: None,
                source: None,
                output_dir: Some(out_default.clone()),
                export: ExportOptions::default(),
                verbose: false,
            },
            root.clone(),
            vec![provider.clone()],
            true,
            &mut output,
        )
        .await
        .unwrap();

        assert_eq!(provider.get_all_calls.load(Ordering::Relaxed), 0);
        assert_eq!(provider.get_all_local_calls.load(Ordering::Relaxed), 1);

        let exported_default: String = fs::read_dir(&out_default)
            .unwrap()
            .map(|entry| fs::read_to_string(entry.unwrap().path()).unwrap())
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(fs::read_dir(&out_default).unwrap().count(), 3);
        assert!(exported_default.contains("root session"));
        assert!(exported_default.contains("visible session"));
        assert!(exported_default.contains("unscoped session"));
        assert!(!exported_default.contains("hidden session"));
        assert!(!exported_default.contains("waylog session"));
        assert!(!exported_default.contains("outside session"));

        let out_hidden = temp_dir.path().join("out-hidden");
        pull_with_providers(
            PullOptions {
                provider_name: Some("mock".to_string()),
                force: false,
                all: false,
                recursive: true,
                include_hidden: true,
                include_subagents: false,
                include_auto_reviews: false,
                session_id: None,
                source: None,
                output_dir: Some(out_hidden.clone()),
                export: ExportOptions::default(),
                verbose: false,
            },
            root,
            vec![provider.clone()],
            true,
            &mut output,
        )
        .await
        .unwrap();

        assert_eq!(provider.get_all_calls.load(Ordering::Relaxed), 0);
        assert_eq!(provider.get_all_local_calls.load(Ordering::Relaxed), 2);
        let exported_hidden: String = fs::read_dir(&out_hidden)
            .unwrap()
            .map(|entry| fs::read_to_string(entry.unwrap().path()).unwrap())
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(fs::read_dir(&out_hidden).unwrap().count(), 4);
        assert!(exported_hidden.contains("hidden session"));
        assert!(!exported_hidden.contains("waylog session"));
        assert!(!exported_hidden.contains("outside session"));
    }

    #[test]
    fn pull_fails_only_when_every_attempted_session_failed() {
        assert!(all_tasks_failed(1, 1));
        assert!(all_tasks_failed(3, 3));
        assert!(!all_tasks_failed(3, 2));
        assert!(!all_tasks_failed(0, 0));
    }

    #[tokio::test]
    async fn all_mode_uses_global_local_discovery_and_supports_session_filtering() {
        let temp_dir = TempDir::new().unwrap();
        let project_a = temp_dir.path().join("project-a");
        let session_a = temp_dir.path().join("session-a.jsonl");
        let session_b = temp_dir.path().join("session-b.jsonl");
        fs::create_dir(&project_a).unwrap();
        fs::write(&session_a, "from project a").unwrap();
        fs::write(&session_b, "from project b").unwrap();

        let provider = Arc::new(MockProvider {
            sessions_by_project: HashMap::from([(project_a.clone(), vec![session_a.clone()])]),
            local_sessions: vec![session_a.clone(), session_b.clone()],
            session_projects: HashMap::new(),
            history_available: true,
            project_scoped: true,
            get_all_calls: AtomicUsize::new(0),
            get_all_local_calls: AtomicUsize::new(0),
        });

        let out_all = temp_dir.path().join("out-all");
        let mut output = Output::new(true, false);
        pull_with_providers(
            PullOptions {
                provider_name: Some("mock".to_string()),
                force: false,
                all: true,
                recursive: false,
                include_hidden: false,
                include_subagents: false,
                include_auto_reviews: false,
                session_id: None,
                source: None,
                output_dir: Some(out_all.clone()),
                export: ExportOptions::default(),
                verbose: false,
            },
            project_a.clone(),
            vec![provider.clone()],
            true,
            &mut output,
        )
        .await
        .unwrap();

        assert_eq!(provider.get_all_calls.load(Ordering::Relaxed), 0);
        assert_eq!(provider.get_all_local_calls.load(Ordering::Relaxed), 1);
        assert_eq!(fs::read_dir(&out_all).unwrap().count(), 2);

        let out_one = temp_dir.path().join("out-one");
        pull_with_providers(
            PullOptions {
                provider_name: Some("mock".to_string()),
                force: false,
                all: true,
                recursive: false,
                include_hidden: false,
                include_subagents: false,
                include_auto_reviews: false,
                session_id: Some("session-b".to_string()),
                source: None,
                output_dir: Some(out_one.clone()),
                export: ExportOptions::default(),
                verbose: false,
            },
            project_a.clone(),
            vec![provider.clone()],
            true,
            &mut output,
        )
        .await
        .unwrap();

        let exported: Vec<_> = fs::read_dir(&out_one)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        assert_eq!(exported.len(), 1);
        assert!(fs::read_to_string(&exported[0])
            .unwrap()
            .contains("from project b"));

        let missing = pull_with_providers(
            PullOptions {
                provider_name: Some("mock".to_string()),
                force: false,
                all: true,
                recursive: false,
                include_hidden: false,
                include_subagents: false,
                include_auto_reviews: false,
                session_id: Some("missing".to_string()),
                source: None,
                output_dir: Some(temp_dir.path().join("out-missing")),
                export: ExportOptions::default(),
                verbose: false,
            },
            project_a,
            vec![provider],
            true,
            &mut output,
        )
        .await;
        assert!(matches!(missing, Err(WaylogError::SessionNotFound { .. })));
    }

    #[tokio::test]
    async fn source_pull_skips_unchanged_exports_until_updated_or_forced() {
        let temp_dir = TempDir::new().unwrap();
        let source = temp_dir.path().join("session-one.jsonl");
        let output_dir = temp_dir.path().join("out");
        fs::write(&source, "initial content").unwrap();

        let provider = Arc::new(MockProvider {
            sessions_by_project: HashMap::new(),
            local_sessions: Vec::new(),
            session_projects: HashMap::new(),
            history_available: false,
            project_scoped: true,
            get_all_calls: AtomicUsize::new(0),
            get_all_local_calls: AtomicUsize::new(0),
        });

        let mut output = Output::new(true, false);
        let run = |force: bool| PullOptions {
            provider_name: Some("mock".to_string()),
            force,
            all: false,
            recursive: false,
            include_hidden: false,
            include_subagents: false,
            include_auto_reviews: false,
            session_id: None,
            source: Some(source.clone()),
            output_dir: Some(output_dir.clone()),
            export: ExportOptions::default(),
            verbose: false,
        };

        pull_with_providers(
            run(false),
            temp_dir.path().to_path_buf(),
            vec![provider.clone()],
            true,
            &mut output,
        )
        .await
        .unwrap();

        let exported = fs::read_dir(&output_dir)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let pinned = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
        fs::File::options()
            .write(true)
            .open(&exported)
            .unwrap()
            .set_modified(pinned)
            .unwrap();

        // Second pull without --force must leave the unchanged export untouched.
        pull_with_providers(
            run(false),
            temp_dir.path().to_path_buf(),
            vec![provider.clone()],
            true,
            &mut output,
        )
        .await
        .unwrap();
        assert_eq!(fs::metadata(&exported).unwrap().modified().unwrap(), pinned);

        // Passing --force rewrites the export even when content is unchanged.
        pull_with_providers(
            run(true),
            temp_dir.path().to_path_buf(),
            vec![provider.clone()],
            true,
            &mut output,
        )
        .await
        .unwrap();
        assert!(fs::metadata(&exported).unwrap().modified().unwrap() > pinned);

        // Modifying source content refreshes the export without --force.
        fs::File::options()
            .write(true)
            .open(&exported)
            .unwrap()
            .set_modified(pinned)
            .unwrap();
        fs::write(&source, "updated content").unwrap();
        pull_with_providers(
            run(false),
            temp_dir.path().to_path_buf(),
            vec![provider],
            true,
            &mut output,
        )
        .await
        .unwrap();
        assert!(fs::metadata(&exported).unwrap().modified().unwrap() > pinned);
        assert!(fs::read_to_string(&exported)
            .unwrap()
            .contains("updated content"));
    }
}
