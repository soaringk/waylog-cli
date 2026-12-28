use crate::error::{Result, WaylogError};
use crate::exporter::ExportOptions;
use crate::output::Output;
use crate::providers::base::Provider;
use crate::synchronizer::SyncStatus;
use crate::{providers, session, synchronizer};
use std::collections::HashSet;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use tracing::debug;
use walkdir::{DirEntry, WalkDir};

pub struct PullOptions {
    pub provider_name: Option<String>,
    pub force: bool,
    pub all: bool,
    pub recursive: bool,
    pub include_hidden: bool,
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
    let providers_to_sync = if let Some(ref name) = options.provider_name {
        vec![providers::get_provider(name)?]
    } else {
        providers::list_providers()
            .into_iter()
            .map(providers::get_provider)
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
        session_id,
        source,
        output_dir,
        export,
        verbose,
    } = options;
    output.pull_start(&project_path, all, recursive, include_hidden)?;

    let project_paths = if all || source.is_some() {
        Vec::new()
    } else if recursive {
        collect_project_paths(&project_path, include_hidden)
    } else {
        vec![project_path.clone()]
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
        } else if all {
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
            collect_session_paths(provider.clone(), &project_paths).await?
        };

        let results = synchronizer
            .sync_selected_paths(session_paths, force, session_id.as_deref())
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

fn collect_project_paths(root: &Path, include_hidden: bool) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    let walker = WalkDir::new(root)
        .follow_links(false)
        .into_iter()
        .filter_entry(|entry| should_visit_directory(entry, include_hidden));

    for entry in walker {
        let entry = match entry {
            Ok(entry) => entry,
            Err(err) => {
                debug!("Skipping unreadable path during recursive pull: {}", err);
                continue;
            }
        };

        if entry.file_type().is_dir() {
            paths.push(entry.into_path());
        }
    }

    paths
}

fn should_visit_directory(entry: &DirEntry, include_hidden: bool) -> bool {
    if entry.depth() == 0 {
        return true;
    }

    if !entry.file_type().is_dir() {
        return true;
    }

    let name = entry.file_name().to_string_lossy();
    if name == crate::init::WAYLOG_DIR {
        return false;
    }

    include_hidden || !name.starts_with('.')
}

async fn collect_session_paths(
    provider: Arc<dyn Provider>,
    project_paths: &[PathBuf],
) -> Result<Vec<PathBuf>> {
    if !provider.is_project_scoped() {
        return match project_paths.first() {
            Some(project_path) => provider.get_all_sessions(project_path).await,
            None => Ok(Vec::new()),
        };
    }

    let mut session_paths = Vec::new();
    let mut seen = HashSet::new();

    for project_path in project_paths {
        for session_path in provider.get_all_sessions(project_path).await? {
            if seen.insert(session_path.clone()) {
                session_paths.push(session_path);
            }
        }
    }

    Ok(session_paths)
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
            let fixed_time = chrono::DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
                .unwrap()
                .with_timezone(&Utc);
            Ok(ChatSession {
                session_id,
                provider: self.name().to_string(),
                project_path: PathBuf::from("/project"),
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

    #[test]
    fn collect_project_paths_skips_hidden_directories_by_default() {
        let temp_dir = TempDir::new().unwrap();
        let root = temp_dir.path();
        fs::create_dir_all(root.join("visible").join("nested")).unwrap();
        fs::create_dir_all(root.join(".hidden")).unwrap();
        fs::create_dir_all(root.join(".waylog").join("history")).unwrap();

        let paths = collect_project_paths(root, false);

        assert!(paths.contains(&root.to_path_buf()));
        assert!(paths.contains(&root.join("visible")));
        assert!(paths.contains(&root.join("visible").join("nested")));
        assert!(!paths.contains(&root.join(".hidden")));
        assert!(!paths.contains(&root.join(".waylog")));
    }

    #[test]
    fn collect_project_paths_includes_hidden_directories_except_waylog() {
        let temp_dir = TempDir::new().unwrap();
        let root = temp_dir.path();
        fs::create_dir_all(root.join("visible")).unwrap();
        fs::create_dir_all(root.join(".hidden").join("nested")).unwrap();
        fs::create_dir_all(root.join(".waylog").join("history")).unwrap();

        let paths = collect_project_paths(root, true);

        assert!(paths.contains(&root.to_path_buf()));
        assert!(paths.contains(&root.join("visible")));
        assert!(paths.contains(&root.join(".hidden")));
        assert!(paths.contains(&root.join(".hidden").join("nested")));
        assert!(!paths.contains(&root.join(".waylog")));
        assert!(!paths.contains(&root.join(".waylog").join("history")));
    }

    #[test]
    fn collect_project_paths_keeps_nested_projects_but_skips_their_waylog_dirs() {
        let temp_dir = TempDir::new().unwrap();
        let root = temp_dir.path();
        let nested_project = root.join("nested-project");
        let nested_waylog = nested_project.join(".waylog");

        fs::create_dir_all(nested_waylog.join("history")).unwrap();
        fs::create_dir_all(nested_project.join("src")).unwrap();

        let paths = collect_project_paths(root, false);

        assert!(paths.contains(&root.to_path_buf()));
        assert!(paths.contains(&nested_project));
        assert!(paths.contains(&nested_project.join("src")));
        assert!(!paths.contains(&nested_waylog));
        assert!(!paths.contains(&nested_waylog.join("history")));
    }

    #[tokio::test]
    async fn collect_session_paths_deduplicates_across_project_paths() {
        let temp_dir = TempDir::new().unwrap();
        let project_a = temp_dir.path().join("a");
        let project_b = temp_dir.path().join("b");
        let shared = temp_dir.path().join("shared.jsonl");
        let unique = temp_dir.path().join("unique.jsonl");

        let provider = Arc::new(MockProvider {
            sessions_by_project: HashMap::from([
                (project_a.clone(), vec![shared.clone(), unique.clone()]),
                (project_b.clone(), vec![shared.clone()]),
            ]),
            local_sessions: Vec::new(),
            history_available: true,
            project_scoped: true,
            get_all_calls: AtomicUsize::new(0),
            get_all_local_calls: AtomicUsize::new(0),
        });

        let sessions = collect_session_paths(provider.clone(), &[project_a, project_b])
            .await
            .unwrap();

        assert_eq!(sessions, vec![shared, unique]);
        assert_eq!(provider.get_all_calls.load(Ordering::Relaxed), 2);
    }

    #[tokio::test]
    async fn collect_session_paths_scans_global_provider_once() {
        let temp_dir = TempDir::new().unwrap();
        let project_a = temp_dir.path().join("a");
        let project_b = temp_dir.path().join("b");
        let session = temp_dir.path().join("global.jsonl");
        let provider = Arc::new(MockProvider {
            sessions_by_project: HashMap::from([(project_a.clone(), vec![session.clone()])]),
            local_sessions: Vec::new(),
            history_available: true,
            project_scoped: false,
            get_all_calls: AtomicUsize::new(0),
            get_all_local_calls: AtomicUsize::new(0),
        });

        let sessions = collect_session_paths(provider.clone(), &[project_a, project_b])
            .await
            .unwrap();

        assert_eq!(sessions, vec![session]);
        assert_eq!(provider.get_all_calls.load(Ordering::Relaxed), 1);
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
