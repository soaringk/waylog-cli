use crate::error::Result;
use crate::providers::base::{ChatSession, Provider};
use crate::providers::claude::{
    child_directories, main_session_files, parse_jsonl_session, probe_jsonl_session,
    select_main_source_paths,
};
use crate::utils::path;
use async_trait::async_trait;
use std::path::{Path, PathBuf};
use tokio::fs;

pub struct QoderProvider {
    data_dir: Option<PathBuf>,
}

impl QoderProvider {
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
        self.data_dir
            .clone()
            .map_or_else(|| Ok(path::home_dir()?.join(".qoder").join("projects")), Ok)
    }

    async fn matching_sessions(
        &self,
        project_path: &Path,
    ) -> Result<Vec<(PathBuf, Option<String>)>> {
        let project_dirs = child_directories(&self.data_dir()?).await?;
        let mut candidates = Vec::new();

        for project_dir in project_dirs {
            let dir_matches = matches_encoded_project_dir(&project_dir, project_path);
            for directory in [project_dir.clone(), project_dir.join("transcript")] {
                if !directory.is_dir() {
                    continue;
                }
                let mut entries = fs::read_dir(&directory).await?;
                while let Some(entry) = entries.next_entry().await? {
                    let session_path = entry.path();
                    if !session_path.is_file()
                        || session_path.extension().and_then(|value| value.to_str())
                            != Some("jsonl")
                    {
                        continue;
                    }

                    let probe = match probe_jsonl_session(&session_path).await {
                        Ok(probe) => probe,
                        Err(error) => {
                            tracing::warn!(
                                path = %session_path.display(),
                                %error,
                                "Skipping unreadable Qoder session candidate"
                            );
                            continue;
                        }
                    };
                    if !probe.is_main {
                        continue;
                    }

                    let recorded_project = probe.cwd.or(probe.workspace_dir);
                    let matches = match recorded_project {
                        Some(recorded) => path::paths_equivalent(&recorded, project_path).await,
                        None => dir_matches,
                    };
                    if !matches {
                        continue;
                    }

                    if let Ok(modified) = fs::metadata(&session_path)
                        .await
                        .and_then(|metadata| metadata.modified())
                    {
                        candidates.push((session_path, probe.session_id, modified));
                    }
                }
            }
        }

        candidates.sort_by_key(|candidate| std::cmp::Reverse(candidate.2));
        Ok(candidates
            .into_iter()
            .map(|(path, session_id, _)| (path, session_id))
            .collect())
    }
}

#[async_trait]
impl Provider for QoderProvider {
    fn name(&self) -> &str {
        "qoder"
    }

    async fn find_session(&self, project_path: &Path, session_id: &str) -> Result<Option<PathBuf>> {
        for (session_path, probed_id) in self.matching_sessions(project_path).await? {
            if probed_id.as_deref() == Some(session_id) {
                return Ok(Some(session_path));
            }
            if probed_id.is_none()
                && session_path.file_stem().and_then(|stem| stem.to_str()) == Some(session_id)
            {
                return Ok(Some(session_path));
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

    async fn get_all_sessions(&self, project_path: &Path) -> Result<Vec<PathBuf>> {
        Ok(self
            .matching_sessions(project_path)
            .await?
            .into_iter()
            .map(|(path, _)| path)
            .collect())
    }

    async fn get_all_local_sessions(&self) -> Result<Vec<PathBuf>> {
        let mut directories = Vec::new();
        for project_dir in child_directories(&self.data_dir()?).await? {
            directories.push(project_dir.clone());
            directories.push(project_dir.join("transcript"));
        }
        main_session_files(&directories).await
    }

    fn has_history(&self) -> bool {
        self.data_dir().is_ok_and(|directory| directory.exists())
    }
}

/// Qoder encodes `/` and `.` (and other non-alphanumeric chars) as `-`, matching Claude Code.
fn matches_encoded_project_dir(project_dir: &Path, project_path: &Path) -> bool {
    project_dir
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|dir_name| dir_name == path::encode_path_claude(project_path))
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
    async fn finds_direct_and_transcript_sessions_for_dotted_project_path() {
        let temp = TempDir::new().unwrap();
        let project_path = PathBuf::from("/workspace/qoder.project");
        let provider = QoderProvider::with_data_dir(temp.path().to_path_buf());
        let session_dir = temp.path().join(path::encode_path_claude(&project_path));
        assert_eq!(session_dir.file_name().unwrap(), "-workspace-qoder-project");

        let direct = session_dir.join("direct.jsonl");
        let transcript = session_dir.join("transcript/transcript.jsonl");
        write_session(&direct, "direct", &project_path);
        write_session(&transcript, "transcript", &project_path);

        let sessions = provider.get_all_sessions(&project_path).await.unwrap();
        assert_eq!(sessions.len(), 2);
        assert!(sessions.contains(&direct));
        assert!(sessions.contains(&transcript));
        assert_eq!(
            provider
                .find_session(&project_path, "transcript")
                .await
                .unwrap(),
            Some(transcript.clone())
        );

        let parsed = provider.parse_session(&transcript).await.unwrap();
        assert_eq!(parsed.provider, "qoder");
        assert_eq!(parsed.session_id, "transcript");
        assert_eq!(parsed.project_path, project_path);
        assert_eq!(parsed.messages.len(), 2);
    }

    #[tokio::test]
    async fn discovers_qoder_cli_sessions_under_hidden_encoded_paths_and_matches_by_cwd() {
        let temp = TempDir::new().unwrap();
        let project_path = temp
            .path()
            .join(".raft/agents/6d3b7ae9-5171-4d43-a141-9617632884cb");
        let other_project = temp.path().join("other");
        fs::create_dir_all(&project_path).unwrap();
        fs::create_dir_all(&other_project).unwrap();

        let data_dir = temp.path().join("qoder-projects");
        let provider = QoderProvider::with_data_dir(data_dir.clone());

        // Qoder CLI replaces both `/` and `.` with `-`, producing `--raft-agents-...`.
        let encoded_dir = data_dir.join(path::encode_path_claude(&project_path));
        assert!(encoded_dir
            .file_name()
            .unwrap()
            .to_string_lossy()
            .contains("--raft-agents-6d3b7ae9-5171-4d43-a141-9617632884cb"));
        let cli_session = encoded_dir.join("cae87134.jsonl");
        fs::create_dir_all(&encoded_dir).unwrap();
        let events = [
            json!({
                "type": "workspace-directories",
                "sessionId": "cae87134",
                "directories": [project_path]
            }),
            json!({
                "type": "runtime-config",
                "sessionId": "cae87134",
                "model": "ultimate"
            }),
            json!({
                "type": "user",
                "sessionId": "cae87134",
                "cwd": project_path,
                "timestamp": "2026-12-23T08:59:55.775Z",
                "isSidechain": false,
                "message": {"role": "user", "content": [{"type": "text", "text": "check inbox"}]}
            }),
            json!({
                "type": "assistant",
                "sessionId": "cae87134",
                "cwd": project_path,
                "timestamp": "2026-12-23T08:59:56.000Z",
                "isSidechain": false,
                "message": {
                    "role": "assistant",
                    "model": "ultimate",
                    "content": [
                        {
                            "type": "tool_use",
                            "id": "fc_1",
                            "callId": "call_1",
                            "name": "Bash",
                            "input": {"command": "raft inbox check"}
                        },
                        {
                            "type": "tool_use",
                            "id": "fc_2",
                            "callId": "call_2",
                            "name": "Read",
                            "input": {"file_path": "README.md"}
                        }
                    ]
                }
            }),
            json!({
                "type": "user",
                "sessionId": "cae87134",
                "cwd": project_path,
                "timestamp": "2026-12-23T08:59:57.000Z",
                "isSidechain": false,
                "message": {
                    "role": "user",
                    "content": [
                        {
                            "type": "tool_result",
                            "tool_use_id": "fc_1",
                            "content": "Exit code 1",
                            "is_error": true
                        },
                        {
                            "type": "tool_result",
                            "tool_use_id": "fc_2",
                            "content": "# WayLog"
                        }
                    ]
                }
            }),
        ];
        fs::write(
            &cli_session,
            events
                .iter()
                .map(serde_json::Value::to_string)
                .collect::<Vec<_>>()
                .join("\n"),
        )
        .unwrap();

        // A session in an unrelated directory whose JSONL `cwd` still matches must be found.
        let relocated = data_dir.join("-unrelated/relocated.jsonl");
        write_session(&relocated, "relocated", &project_path);

        // An empty root session with workspace-directories=["/"] must not match project_path
        // and must retain project_path="/" instead of becoming unscoped.
        let empty_root = data_dir.join("-/empty.jsonl");
        fs::create_dir_all(empty_root.parent().unwrap()).unwrap();
        fs::write(
            &empty_root,
            json!({
                "type": "workspace-directories",
                "sessionId": "empty",
                "directories": ["/"]
            })
            .to_string(),
        )
        .unwrap();

        // Another project's session must be excluded.
        let other = data_dir.join("-other/other.jsonl");
        write_session(&other, "other", &other_project);

        let sessions = provider.get_all_sessions(&project_path).await.unwrap();
        assert_eq!(sessions.len(), 2);
        assert!(sessions.contains(&cli_session));
        assert!(sessions.contains(&relocated));
        assert_eq!(
            provider
                .find_session(&project_path, "cae87134")
                .await
                .unwrap(),
            Some(cli_session.clone())
        );

        let parsed = provider.parse_session(&cli_session).await.unwrap();
        assert_eq!(parsed.session_id, "cae87134");
        assert_eq!(parsed.project_path, project_path);

        let exported: serde_json::Value =
            serde_json::from_str(&crate::exporter::json::generate(&parsed, true).unwrap()).unwrap();
        let tool_part = &exported["turns"][1]["parts"][0];
        assert_eq!(tool_part["kind"], "tool");
        assert_eq!(tool_part["tool_name"], "Bash");
        assert_eq!(
            tool_part["arguments"],
            json!({"command": "raft inbox check"})
        );
        assert_eq!(tool_part["result"], "Exit code 1");
        assert_eq!(tool_part["is_error"], true);
        assert_eq!(tool_part["tool_call_id"], "fc_1");
        assert_eq!(tool_part["model"], "ultimate");

        let ok_part = &exported["turns"][1]["parts"][1];
        assert_eq!(ok_part["kind"], "tool");
        assert_eq!(ok_part["tool_name"], "Read");
        assert_eq!(ok_part["arguments"], json!({"file_path": "README.md"}));
        assert_eq!(ok_part["result"], "# WayLog");
        assert_eq!(ok_part["is_error"], false);
        assert!(ok_part.get("status").is_none());
        assert_eq!(ok_part["tool_call_id"], "fc_2");
        assert_eq!(ok_part["model"], "ultimate");

        let parsed_empty = provider.parse_session(&empty_root).await.unwrap();
        assert_eq!(parsed_empty.project_path, PathBuf::from("/"));
    }

    #[tokio::test]
    async fn discovers_all_local_direct_and_transcript_sessions_across_projects() {
        let temp = TempDir::new().unwrap();
        let provider = QoderProvider::with_data_dir(temp.path().to_path_buf());
        let project_a = PathBuf::from("/workspace/a");
        let project_b = PathBuf::from("/workspace/b");
        let dir_a = temp.path().join(path::encode_path_claude(&project_a));
        let dir_b = temp.path().join(path::encode_path_claude(&project_b));

        let direct_a = dir_a.join("direct-a.jsonl");
        let transcript_b = dir_b.join("transcript/transcript-b.jsonl");
        let subagent = dir_a.join("subagents/child.jsonl");
        let sidechain = dir_b.join("sidechain.jsonl");
        write_session(&direct_a, "direct-a", &project_a);
        write_session(&transcript_b, "transcript-b", &project_b);
        write_session(&subagent, "child", &project_a);
        fs::write(
            &sidechain,
            json!({
                "type": "user",
                "sessionId": "sidechain",
                "isSidechain": true,
                "message": {"role": "user", "content": [{"type": "text", "text": "skip"}]}
            })
            .to_string(),
        )
        .unwrap();

        let sessions = provider.get_all_local_sessions().await.unwrap();
        assert_eq!(sessions.len(), 2);
        assert!(sessions.contains(&direct_a));
        assert!(sessions.contains(&transcript_b));
        assert!(!sessions.contains(&subagent));
        assert!(!sessions.contains(&sidechain));

        let missing = QoderProvider::with_data_dir(temp.path().join("missing"));
        assert!(missing.get_all_local_sessions().await.unwrap().is_empty());
    }
}
