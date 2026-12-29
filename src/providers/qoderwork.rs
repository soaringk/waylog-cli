use crate::error::Result;
use crate::providers::base::{ChatSession, Provider};
use crate::providers::claude::{
    child_directories, is_main_session, main_session_files, parse_jsonl_session,
    probe_jsonl_session, select_main_source_paths,
};
use crate::utils::path;
use async_trait::async_trait;
use std::path::{Path, PathBuf};

pub struct QoderWorkProvider {
    data_dir: Option<PathBuf>,
}

impl QoderWorkProvider {
    pub fn new() -> Self {
        Self { data_dir: None }
    }

    #[cfg(test)]
    fn with_data_dir(data_dir: PathBuf) -> Self {
        Self {
            data_dir: Some(data_dir),
        }
    }

    fn data_dir(&self) -> Result<PathBuf> {
        self.data_dir.clone().map_or_else(
            || Ok(path::home_dir()?.join(".qoderwork").join("projects")),
            Ok,
        )
    }

    async fn session_directories(&self) -> Result<Vec<PathBuf>> {
        child_directories(&self.data_dir()?).await
    }
}

#[async_trait]
impl Provider for QoderWorkProvider {
    fn name(&self) -> &str {
        "qoderwork"
    }

    fn is_project_scoped(&self) -> bool {
        false
    }

    async fn find_session(
        &self,
        _project_path: &Path,
        session_id: &str,
    ) -> Result<Option<PathBuf>> {
        let dirs = self.session_directories().await?;
        let mut fallback = Vec::new();
        for directory in &dirs {
            if !directory.is_dir() {
                continue;
            }
            let mut entries = tokio::fs::read_dir(directory).await?;
            while let Some(entry) = entries.next_entry().await? {
                let session_path = entry.path();
                if session_path.extension().and_then(|e| e.to_str()) != Some("jsonl")
                    || !session_path.is_file()
                {
                    continue;
                }
                if session_path.file_stem().and_then(|s| s.to_str()) == Some(session_id) {
                    if is_main_session(&session_path).await.unwrap_or(false) {
                        return Ok(Some(session_path));
                    }
                    continue;
                }
                fallback.push(session_path);
            }
        }
        for session_path in fallback {
            if let Ok(probe) = probe_jsonl_session(&session_path).await {
                if probe.is_main && probe.session_id.as_deref() == Some(session_id) {
                    return Ok(Some(session_path));
                }
            }
        }
        Ok(None)
    }

    async fn parse_session(&self, file_path: &Path) -> Result<ChatSession> {
        parse_jsonl_session(file_path, self.name()).await
    }

    async fn select_source_paths(&self, paths: Vec<PathBuf>) -> Result<Vec<PathBuf>> {
        select_main_source_paths(paths).await
    }

    async fn get_all_sessions(&self, _project_path: &Path) -> Result<Vec<PathBuf>> {
        main_session_files(&self.session_directories().await?).await
    }

    async fn get_all_local_sessions(&self) -> Result<Vec<PathBuf>> {
        self.get_all_sessions(Path::new("")).await
    }

    fn has_history(&self) -> bool {
        self.data_dir().is_ok_and(|directory| directory.exists())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;
    use tempfile::TempDir;

    fn write_session(path: &Path, session_id: &str, project_path: &Path) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let events = [
            json!({
                "type": "user",
                "sessionId": session_id,
                "cwd": project_path,
                "timestamp": "2026-07-20T07:00:00.000Z",
                "uuid": "user-1",
                "isSidechain": false,
                "message": {"role": "user", "content": [{"type": "text", "text": "hello"}]}
            }),
            json!({
                "type": "assistant",
                "sessionId": session_id,
                "cwd": project_path,
                "timestamp": "2026-07-20T07:00:01.000Z",
                "uuid": "assistant-1",
                "isSidechain": false,
                "message": {"role": "assistant", "content": [{"type": "text", "text": "hi"}], "model": "test-model"}
            }),
        ];
        fs::write(
            path,
            events
                .into_iter()
                .map(|event| event.to_string())
                .collect::<Vec<_>>()
                .join("\n"),
        )
        .unwrap();
    }

    #[tokio::test]
    async fn discovers_global_direct_sessions_and_ignores_nested_files() {
        let temp = TempDir::new().unwrap();
        let provider = QoderWorkProvider::with_data_dir(temp.path().to_path_buf());
        let workspace_a = temp.path().join("internal-workspace-a");
        let workspace_b = temp.path().join("legacy-project-b");
        let direct_a = workspace_a.join("session-a.jsonl");
        let direct_b = workspace_b.join("session-b.jsonl");
        let nested = workspace_a.join("subagents/sidechain.jsonl");
        write_session(&direct_a, "session-a", Path::new("/internal/a"));
        write_session(&direct_b, "session-b", Path::new("/legacy/b"));
        write_session(&nested, "sidechain", Path::new("/internal/a"));

        let sessions = provider
            .get_all_sessions(Path::new("/unrelated/project"))
            .await
            .unwrap();
        assert_eq!(sessions.len(), 2);
        assert!(sessions.contains(&direct_a));
        assert!(sessions.contains(&direct_b));
        assert!(!sessions.contains(&nested));
        assert!(!provider.is_project_scoped());
        assert_eq!(
            provider
                .find_session(Path::new("/another/project"), "session-b")
                .await
                .unwrap(),
            Some(direct_b.clone())
        );

        let parsed = provider.parse_session(&direct_b).await.unwrap();
        assert_eq!(parsed.provider, "qoderwork");
        assert_eq!(parsed.session_id, "session-b");
        assert_eq!(parsed.messages.len(), 2);
    }
}
