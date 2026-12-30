use std::path::Path;
use std::process::{Command, Output};

fn run_waylog(current_dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_waylog"))
        .args(args)
        .current_dir(current_dir)
        .output()
        .expect("waylog should run")
}

fn write_qoder_session(path: &Path, session_id: &str, project: &Path, response: &str) {
    let events = [
        serde_json::json!({
            "type": "user",
            "sessionId": session_id,
            "cwd": project,
            "timestamp": "2026-07-20T07:00:00.000Z",
            "uuid": format!("{session_id}-user"),
            "message": {"role": "user", "content": [{"type": "text", "text": "hello"}]}
        }),
        serde_json::json!({
            "type": "assistant",
            "sessionId": session_id,
            "cwd": project,
            "timestamp": "2026-07-20T07:00:01.000Z",
            "uuid": format!("{session_id}-assistant"),
            "message": {"role": "assistant", "content": [
                {"type": "text", "text": response},
                {"type": "tool_use", "id": format!("{session_id}-tool"), "name": "Read", "input": {"file_path": "src/main.rs"}}
            ]}
        }),
        serde_json::json!({
            "type": "user",
            "sessionId": session_id,
            "cwd": project,
            "timestamp": "2026-07-20T07:00:02.000Z",
            "uuid": format!("{session_id}-tool-result"),
            "message": {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": format!("{session_id}-tool"), "content": "file contents"}
            ]}
        }),
    ];
    std::fs::write(
        path,
        events
            .into_iter()
            .map(|event| event.to_string())
            .collect::<Vec<_>>()
            .join("\n"),
    )
    .unwrap();
}

fn pull_qoder_source(current_dir: &Path, source: &Path, output_dir: &Path) -> Output {
    let output = run_waylog(
        current_dir,
        &[
            "pull",
            "--provider",
            "qoder",
            "--source",
            source.to_str().unwrap(),
            "--output-dir",
            output_dir.to_str().unwrap(),
        ],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

#[test]
fn help_and_version_succeed() {
    let current_dir = tempfile::tempdir().unwrap();

    assert!(run_waylog(current_dir.path(), &["--help"]).status.success());
    assert!(run_waylog(current_dir.path(), &["--version"])
        .status
        .success());
}

#[test]
fn command_errors_return_usage_exit_code() {
    let current_dir = tempfile::tempdir().unwrap();

    assert_eq!(
        run_waylog(
            current_dir.path(),
            &["pull", "--provider", "invalid_provider"],
        )
        .status
        .code(),
        Some(64)
    );
}

#[test]
fn json_error_output_is_valid() {
    let current_dir = tempfile::tempdir().unwrap();
    let output = run_waylog(
        current_dir.path(),
        &["--output", "json", "pull", "--provider", "invalid_provider"],
    );

    assert_eq!(output.status.code(), Some(64));
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["level"], "error");
    assert_eq!(
        value["message"],
        "'invalid_provider' is not a recognized provider."
    );
}

#[test]
fn source_parses_one_file_or_a_provider_tree_without_local_discovery() {
    let current_dir = tempfile::tempdir().unwrap();
    let source_dir = current_dir.path().join("raw");
    std::fs::create_dir(&source_dir).unwrap();
    let first = source_dir.join("first.jsonl");
    let contributor_dir = source_dir.join("contributor");
    std::fs::create_dir(&contributor_dir).unwrap();
    let second = contributor_dir.join("second.jsonl");
    write_qoder_session(
        &first,
        "session-first",
        current_dir.path(),
        "first response",
    );
    write_qoder_session(
        &second,
        "session-second",
        current_dir.path(),
        "second response",
    );

    let single_output = current_dir.path().join("single-output");
    pull_qoder_source(current_dir.path(), &first, &single_output);
    assert_eq!(std::fs::read_dir(&single_output).unwrap().count(), 1);

    write_qoder_session(
        &first,
        "session-first",
        current_dir.path(),
        "updated response",
    );
    pull_qoder_source(current_dir.path(), &first, &single_output);
    let first_markdown = std::fs::read_dir(&single_output)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let first_content = std::fs::read_to_string(&first_markdown).unwrap();
    assert!(first_content.contains("updated response"));
    assert!(!first_content.contains("first response"));

    pull_qoder_source(current_dir.path(), &second, &single_output);
    assert_eq!(std::fs::read_dir(&single_output).unwrap().count(), 2);
    assert_eq!(
        std::fs::read_to_string(&first_markdown).unwrap(),
        first_content
    );
    assert!(std::fs::read_dir(&single_output).unwrap().any(|entry| {
        std::fs::read_to_string(entry.unwrap().path())
            .unwrap()
            .contains("second response")
    }));

    let output = run_waylog(
        current_dir.path(),
        &[
            "pull",
            "--provider",
            "qoder",
            "--source",
            first.to_str().unwrap(),
            "--output-dir",
            single_output.to_str().unwrap(),
            "--include-tool-calls",
        ],
    );
    assert!(output.status.success());
    let markdown_with_tools = std::fs::read_to_string(&first_markdown).unwrap();
    assert_eq!(markdown_with_tools.matches("### 🛠️ Tool").count(), 1);
    assert!(!markdown_with_tools.contains("```json"));
    assert!(markdown_with_tools.contains("src/main.rs"));
    assert!(markdown_with_tools.contains("file contents"));

    pull_qoder_source(current_dir.path(), &first, &single_output);
    assert!(!std::fs::read_to_string(&first_markdown)
        .unwrap()
        .contains("🛠️ Tool"));

    let batch_output = current_dir.path().join("batch-output");
    let output = pull_qoder_source(current_dir.path(), &source_dir, &batch_output);
    assert!(String::from_utf8(output.stdout)
        .unwrap()
        .contains(&format!("History: {}", batch_output.display())));
    assert_eq!(std::fs::read_dir(batch_output).unwrap().count(), 2);

    let empty_source = current_dir.path().join("empty");
    let empty_output = current_dir.path().join("empty-output");
    std::fs::create_dir(&empty_source).unwrap();
    let output = run_waylog(
        current_dir.path(),
        &[
            "pull",
            "--provider",
            "qoder",
            "--source",
            empty_source.to_str().unwrap(),
            "--output-dir",
            empty_output.to_str().unwrap(),
            "--quiet",
        ],
    );
    assert!(
        !output.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn pull_uses_the_invocation_waylog_and_reports_its_history_directory() {
    let workspace = tempfile::tempdir().unwrap();
    let project = workspace.path().join("project");
    let source = workspace.path().join("session.jsonl");
    std::fs::create_dir_all(workspace.path().join(".waylog")).unwrap();
    std::fs::create_dir_all(project.join(".waylog")).unwrap();
    write_qoder_session(&source, "session-current", &project, "response");

    let output = run_waylog(
        &project,
        &[
            "pull",
            "--provider",
            "qoder",
            "--source",
            source.to_str().unwrap(),
        ],
    );
    let history_dir = project.canonicalize().unwrap().join(".waylog/history");

    assert!(output.status.success());
    assert_eq!(std::fs::read_dir(&history_dir).unwrap().count(), 1);
    assert!(!workspace.path().join(".waylog/history").exists());
    let reported_history = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .find_map(|line| line.strip_prefix("History: "))
        .unwrap()
        .to_owned();
    assert_eq!(
        Path::new(&reported_history).canonicalize().unwrap(),
        history_dir.canonicalize().unwrap()
    );
}

#[test]
fn json_format_exports_structured_records_beside_markdown() {
    let current_dir = tempfile::tempdir().unwrap();
    let source_dir = current_dir.path().join("raw");
    std::fs::create_dir(&source_dir).unwrap();
    let session = source_dir.join("session.jsonl");
    write_qoder_session(&session, "session-json", current_dir.path(), "the answer");
    let output_dir = current_dir.path().join("out");

    let output = run_waylog(
        current_dir.path(),
        &[
            "pull",
            "--provider",
            "qoder",
            "--source",
            session.to_str().unwrap(),
            "--output-dir",
            output_dir.to_str().unwrap(),
            "--format",
            "json",
            "--include-tool-calls",
        ],
    );
    assert!(output.status.success());

    let exported = std::fs::read_dir(&output_dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect::<Vec<_>>();
    assert_eq!(exported.len(), 1);
    assert_eq!(exported[0].extension().unwrap(), "json");

    let document: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&exported[0]).unwrap()).unwrap();
    assert_eq!(document["provider"], "qoder");
    assert_eq!(document["session_id"], "session-json");
    assert_eq!(document["include_tool_calls"], true);
    assert_eq!(document["message_count"], 4);

    let turns = document["turns"].as_array().unwrap();
    let roles = turns
        .iter()
        .map(|turn| turn["role"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(roles, ["user", "assistant"]);
    assert_eq!(turns[0]["content"], "hello");

    // Every kind of model output is nested inside the one assistant turn.
    let kinds = turns[1]["parts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|part| part["kind"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(kinds, ["message", "tool"]);
    assert_eq!(turns[1]["parts"][0]["content"], "the answer");
    // A call and the result carrying its id are one step, while message_count above still
    // counts both records, because that is what the provider recorded.
    assert_eq!(turns[1]["parts"][1]["tool_call_id"], "session-json-tool");
    assert_eq!(turns[1]["parts"][1]["result"], "file contents");

    // Markdown into the same directory leaves the structured export in place.
    pull_qoder_source(current_dir.path(), &session, &output_dir);
    assert_eq!(std::fs::read_dir(&output_dir).unwrap().count(), 2);
    assert!(
        serde_json::from_slice::<serde_json::Value>(&std::fs::read(&exported[0]).unwrap()).is_ok()
    );
}

#[test]
fn a_pull_never_adopts_or_overwrites_a_file_it_did_not_write() {
    for (format, unrelated_name, unrelated_body) in [
        (
            "markdown",
            "my-notes.md",
            "---\nsession_id: session-shared\n---\n\nMy own notes.\n",
        ),
        (
            "json",
            "my-notes.json",
            "{\n  \"session_id\": \"session-shared\",\n  \"mine\": true\n}\n",
        ),
    ] {
        let current_dir = tempfile::tempdir().unwrap();
        let source_dir = current_dir.path().join("raw");
        std::fs::create_dir(&source_dir).unwrap();
        let session = source_dir.join("session.jsonl");
        write_qoder_session(&session, "session-shared", current_dir.path(), "answer");
        let output_dir = current_dir.path().join("out");
        std::fs::create_dir(&output_dir).unwrap();
        let unrelated = output_dir.join(unrelated_name);
        std::fs::write(&unrelated, unrelated_body).unwrap();

        let output = run_waylog(
            current_dir.path(),
            &[
                "pull",
                "--provider",
                "qoder",
                "--source",
                session.to_str().unwrap(),
                "--output-dir",
                output_dir.to_str().unwrap(),
                "--format",
                format,
            ],
        );
        assert!(output.status.success());

        // The unrelated file survives untouched and WayLog wrote its own export beside it.
        assert_eq!(std::fs::read_to_string(&unrelated).unwrap(), unrelated_body);
        assert_eq!(std::fs::read_dir(&output_dir).unwrap().count(), 2);
    }
}

#[test]
fn codex_source_exports_a_live_tail_and_models_but_rejects_committed_corruption() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("rollout.jsonl");
    let output_dir = dir.path().join("out");
    let records = [
        serde_json::json!({"type":"session_meta","payload":{"id":"session-live","cwd":dir.path()}}),
        serde_json::json!({"type":"turn_context","payload":{"model":"recorded-model"}}),
        serde_json::json!({"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"request"}]}}),
        serde_json::json!({"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"answer"}]}}),
    ];
    let complete = records
        .iter()
        .map(serde_json::Value::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    let live = format!("{complete}\n{{\"type\":");
    std::fs::write(&source, &live).unwrap();
    let args = [
        "pull",
        "--provider",
        "codex",
        "--source",
        source.to_str().unwrap(),
        "--output-dir",
        output_dir.to_str().unwrap(),
        "--format",
        "json",
    ];
    let output = run_waylog(dir.path(), &args);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(std::fs::read_to_string(&source).unwrap(), live);
    let exported = std::fs::read_dir(&output_dir)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let bytes = std::fs::read(&exported).unwrap();
    let document: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(document["turns"][1]["parts"][0]["model"], "recorded-model");
    assert_eq!(document["message_count"], 2);

    // An isolated malformed committed line is skipped so the valid records still export.
    std::fs::write(&source, format!("{live}\n")).unwrap();
    assert!(run_waylog(dir.path(), &args).status.success());
    assert_eq!(std::fs::read(&exported).unwrap(), bytes);

    // A file with zero valid records and parse errors still fails and preserves the export.
    std::fs::write(&source, "{\"type\":\n").unwrap();
    assert!(!run_waylog(dir.path(), &args).status.success());
    assert_eq!(std::fs::read(exported).unwrap(), bytes);
}

#[test]
fn gemini_source_replays_edits_and_clears_an_existing_export_on_rewind() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("session.jsonl");
    let output_dir = dir.path().join("out");
    let records = [
        serde_json::json!({"sessionId":"gemini-live","projectHash":"opaque","startTime":"invalid"}),
        serde_json::json!({"id":"u","type":"user","content":"ask"}),
        serde_json::json!({"id":"a","type":"gemini","content":"old answer"}),
        serde_json::json!({"$patch":{"id":"a","content":"revised answer"}}),
    ];
    let complete = records
        .iter()
        .map(serde_json::Value::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(&source, &complete).unwrap();
    let args = [
        "pull",
        "--provider",
        "gemini",
        "--source",
        source.to_str().unwrap(),
        "--output-dir",
        output_dir.to_str().unwrap(),
        "--format",
        "json",
    ];
    assert!(run_waylog(dir.path(), &args).status.success());
    let exported = std::fs::read_dir(&output_dir)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let document: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&exported).unwrap()).unwrap();
    assert_eq!(document["project"], serde_json::Value::Null);
    assert_eq!(document["started_at"], serde_json::Value::Null);
    assert_eq!(
        document["turns"][1]["parts"][0]["content"],
        "revised answer"
    );
    std::fs::write(
        &source,
        format!("{complete}\n{}", serde_json::json!({"$rewindTo":"u"})),
    )
    .unwrap();
    assert!(run_waylog(dir.path(), &args).status.success());
    let cleared: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&exported).unwrap()).unwrap();
    assert_eq!(cleared["message_count"], 0);
    assert!(cleared["turns"].as_array().unwrap().is_empty());
    assert_eq!(std::fs::read_dir(output_dir).unwrap().count(), 1);
}

#[test]
fn grok_source_directory_ignores_summary_and_replays_updates() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("source");
    std::fs::create_dir(&source).unwrap();
    std::fs::write(
        source.join("summary.json"),
        r#"{"info":{"id":"grok-one","cwd":"/recorded/project"}}"#,
    )
    .unwrap();
    let event = serde_json::json!({"method":"session/update","params":{"sessionId":"grok-one","update":{"sessionUpdate":"user_message_chunk","content":{"type":"text","text":"keep this answer  "},"_meta":{"promptIndex":0}}}});
    std::fs::write(source.join("updates.jsonl"), format!("{event}\n")).unwrap();
    let output = dir.path().join("out");
    let result = run_waylog(
        dir.path(),
        &[
            "pull",
            "--provider",
            "grok",
            "--source",
            source.to_str().unwrap(),
            "--format",
            "json",
            "--output-dir",
            output.to_str().unwrap(),
        ],
    );
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let files: Vec<_> = std::fs::read_dir(output)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(files.len(), 1);
    let json: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&files[0]).unwrap()).unwrap();
    assert_eq!(json["turns"][0]["content"], "keep this answer  ");
}

#[test]
fn dsh_source_directory_selects_latest_compressed_generation() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("source");
    std::fs::create_dir(&source).unwrap();
    let header = serde_json::json!({"type":"session","id":"dsh-one","cwd":"/recorded/project"});
    for (name, text) in [
        ("session.jsonl", "obsolete"),
        ("session.v2.jsonl.zstd", "current"),
    ] {
        let event = serde_json::json!({"type":"user/message","data":{"content":[{"type":"text","text":text}]}});
        let bytes = format!("{header}\n{event}\n").into_bytes();
        let bytes = if name.ends_with("zstd") {
            zstd::stream::encode_all(bytes.as_slice(), 1).unwrap()
        } else {
            bytes
        };
        std::fs::write(source.join(name), bytes).unwrap();
    }
    let output = dir.path().join("out");
    let result = run_waylog(
        dir.path(),
        &[
            "pull",
            "--provider",
            "dsh",
            "--source",
            source.to_str().unwrap(),
            "--format",
            "json",
            "--output-dir",
            output.to_str().unwrap(),
        ],
    );
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let files: Vec<_> = std::fs::read_dir(output)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(files.len(), 1);
    let json: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&files[0]).unwrap()).unwrap();
    assert_eq!(json["turns"][0]["content"], "current");
}

#[test]
fn cursor_database_source_exports_multiple_conversations_and_native_tool_turns() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("state.vscdb");
    let connection = rusqlite::Connection::open(&source).unwrap();
    connection
        .execute_batch("CREATE TABLE cursorDiskKV(key TEXT PRIMARY KEY,value TEXT);")
        .unwrap();
    let records = [
        (
            "composerData:first",
            serde_json::json!({"fullConversationHeadersOnly":[{"bubbleId":"user"},{"bubbleId":"tool"},{"bubbleId":"answer"}]}),
        ),
        (
            "bubbleId:first:answer",
            serde_json::json!({"type":2,"text":"final answer  "}),
        ),
        (
            "bubbleId:first:tool",
            serde_json::json!({"type":2,"thinking":{"text":"recorded reasoning"},"toolFormerData":{"name":"read_file","toolCallId":"call-one","params":"{}","status":"completed","result":"returned content"}}),
        ),
        (
            "bubbleId:first:user",
            serde_json::json!({"type":1,"text":"question","modelInfo":{"modelName":"native-model"}}),
        ),
        (
            "bubbleId:second:user",
            serde_json::json!({"type":1,"text":"other question"}),
        ),
    ];
    for (key, value) in records {
        connection
            .execute(
                "INSERT INTO cursorDiskKV VALUES (?1, ?2)",
                rusqlite::params![key, value.to_string()],
            )
            .unwrap();
    }
    drop(connection);
    let original = std::fs::read(&source).unwrap();
    let out = dir.path().join("all");
    let output = run_waylog(
        dir.path(),
        &[
            "pull",
            "--provider",
            "cursor",
            "--source",
            source.to_str().unwrap(),
            "--format",
            "json",
            "--include-tool-calls",
            "--output-dir",
            out.to_str().unwrap(),
        ],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let documents: Vec<serde_json::Value> = std::fs::read_dir(&out)
        .unwrap()
        .map(|entry| {
            serde_json::from_slice(&std::fs::read(entry.unwrap().path()).unwrap()).unwrap()
        })
        .collect();
    assert_eq!(documents.len(), 2);
    let first = documents
        .iter()
        .find(|value| value["session_id"] == "first")
        .unwrap();
    assert_eq!(first["turns"][0]["role"], "user");
    let parts = first["turns"][1]["parts"].as_array().unwrap();
    assert_eq!(parts.len(), 3);
    assert_eq!(parts[0]["kind"], "reasoning");
    assert_eq!(parts[1]["kind"], "tool");
    assert_eq!(parts[1]["tool_call_id"], "call-one");
    assert!(parts[1]["result"].to_string().contains("returned content"));
    assert_eq!(parts[2]["content"], "final answer  ");
    assert_eq!(parts[2]["model"], "native-model");
    let selected = dir.path().join("selected");
    let output = run_waylog(
        dir.path(),
        &[
            "pull",
            "--provider",
            "cursor",
            "--source",
            source.to_str().unwrap(),
            "--session",
            "second",
            "--output-dir",
            selected.to_str().unwrap(),
        ],
    );
    assert!(output.status.success());
    assert_eq!(std::fs::read_dir(selected).unwrap().count(), 1);
    let missing = run_waylog(
        dir.path(),
        &[
            "pull",
            "--provider",
            "cursor",
            "--source",
            source.to_str().unwrap(),
            "--session",
            "absent",
            "--output-dir",
            out.to_str().unwrap(),
        ],
    );
    assert!(!missing.status.success());
    assert_eq!(std::fs::read_dir(&out).unwrap().count(), 2);
    assert_eq!(std::fs::read(source).unwrap(), original);
}

#[test]
fn claude_source_directory_excludes_native_subagent_tree() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("source");
    std::fs::create_dir_all(source.join("main/subagents")).unwrap();
    write_qoder_session(
        &source.join("main.jsonl"),
        "same-native-id",
        dir.path(),
        "main answer",
    );
    write_qoder_session(
        &source.join("main/subagents/agent.jsonl"),
        "same-native-id",
        dir.path(),
        "child answer",
    );
    std::fs::write(source.join("readme.txt"), "auxiliary").unwrap();
    let out = dir.path().join("out");
    let output = run_waylog(
        dir.path(),
        &[
            "pull",
            "--provider",
            "claude",
            "--source",
            source.to_str().unwrap(),
            "--output-dir",
            out.to_str().unwrap(),
        ],
    );
    assert!(output.status.success());
    let files: Vec<_> = std::fs::read_dir(out)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(files.len(), 1);
    let text = std::fs::read_to_string(&files[0]).unwrap();
    assert!(text.contains("main answer"));
    assert!(!text.contains("child answer"));
}

#[test]
fn database_imports_isolate_corrupt_sessions_and_select_before_parsing() {
    for case in [
        "opencode",
        "cursor-header",
        "cursor-state",
        "cursor-bubble",
        "cursor-rich-text",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let provider = if case == "opencode" {
            "opencode"
        } else {
            "cursor"
        };
        let source = dir.path().join("history.db");
        let connection = rusqlite::Connection::open(&source).unwrap();
        if provider == "opencode" {
            connection.execute_batch("CREATE TABLE session(id TEXT,directory TEXT,time_created INTEGER,time_updated INTEGER); CREATE TABLE message(id TEXT,session_id TEXT,time_created INTEGER,data TEXT); CREATE TABLE part(id TEXT,message_id TEXT,session_id TEXT,data TEXT);").unwrap();
            for (id, data) in [("good", r#"{"role":"user"}"#), ("bad", "not json")] {
                connection
                    .execute(
                        "INSERT INTO session VALUES (?1,'/project',1700000000000,1700000000001)",
                        [id],
                    )
                    .unwrap();
                connection
                    .execute(
                        "INSERT INTO message VALUES (?1,?1,1700000000000,?2)",
                        [id, data],
                    )
                    .unwrap();
                connection
                    .execute(
                        "INSERT INTO part VALUES (?1,?1,?1,?2)",
                        [id, r#"{"type":"text","text":"valid question"}"#],
                    )
                    .unwrap();
            }
        } else {
            connection.execute_batch("CREATE TABLE cursorDiskKV(key TEXT PRIMARY KEY,value TEXT); CREATE TABLE composerHeaders(composerId TEXT,value TEXT,isSubagent INTEGER);").unwrap();
            for id in ["good", "bad"] {
                let bubble = if id == "bad" && case == "cursor-bubble" {
                    "not json"
                } else if id == "bad" && case == "cursor-rich-text" {
                    r#"{"type":1,"richText":"not json"}"#
                } else {
                    r#"{"type":1,"text":"valid question"}"#
                };
                connection
                    .execute(
                        "INSERT INTO cursorDiskKV VALUES (?1,?2)",
                        [format!("bubbleId:{id}:user"), bubble.to_string()],
                    )
                    .unwrap();
                if case == "cursor-state" {
                    connection
                        .execute(
                            "INSERT INTO cursorDiskKV VALUES (?1,?2)",
                            [
                                format!("composerData:{id}"),
                                if id == "bad" {
                                    "not json".to_string()
                                } else {
                                    "{}".to_string()
                                },
                            ],
                        )
                        .unwrap();
                }
                if case == "cursor-header" {
                    connection
                        .execute(
                            "INSERT INTO composerHeaders VALUES (?1,?2,0)",
                            [id, if id == "bad" { "not json" } else { "{}" }],
                        )
                        .unwrap();
                }
            }
        }
        drop(connection);
        let original = std::fs::read(&source).unwrap();
        let all = dir.path().join("all");
        let output = run_waylog(
            dir.path(),
            &[
                "pull",
                "--provider",
                provider,
                "--source",
                source.to_str().unwrap(),
                "--format",
                "json",
                "--output-dir",
                all.to_str().unwrap(),
            ],
        );
        assert!(
            output.status.success(),
            "{case}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("session bad"),
            "{case} must report failed conversation"
        );
        let files = std::fs::read_dir(&all)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect::<Vec<_>>();
        assert_eq!(files.len(), 1, "{case}");
        let document: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&files[0]).unwrap()).unwrap();
        assert_eq!(document["session_id"], "good", "{case}");
        assert_eq!(document["turns"][0]["content"], "valid question", "{case}");
        for id in ["good", "bad", "missing"] {
            let selected = dir.path().join(id);
            let output = run_waylog(
                dir.path(),
                &[
                    "pull",
                    "--provider",
                    provider,
                    "--source",
                    source.to_str().unwrap(),
                    "--session",
                    id,
                    "--format",
                    "json",
                    "--output-dir",
                    selected.to_str().unwrap(),
                ],
            );
            assert_eq!(
                output.status.success(),
                id == "good",
                "{case}/{id}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            if id == "good" {
                assert_eq!(std::fs::read_dir(&selected).unwrap().count(), 1);
                assert!(!String::from_utf8_lossy(&output.stderr).contains("session bad"));
            } else {
                assert_eq!(
                    std::fs::read_dir(&selected)
                        .map(|entries| entries.count())
                        .unwrap_or(0),
                    0
                );
                if id == "missing" {
                    assert!(String::from_utf8_lossy(&output.stderr).contains("missing"));
                }
            }
        }
        assert_eq!(std::fs::read(&source).unwrap(), original, "{case}");
    }
}

#[test]
fn explicit_sidechain_import_cannot_overwrite_parent_export() {
    let dir = tempfile::tempdir().unwrap();
    let parent = dir.path().join("parent.jsonl");
    let child = dir.path().join("subagents/child.jsonl");
    let relocated = dir.path().join("relocated-child.jsonl");
    std::fs::create_dir_all(child.parent().unwrap()).unwrap();
    write_qoder_session(&parent, "parent-id", dir.path(), "parent answer");
    write_qoder_session(&child, "parent-id", dir.path(), "child answer");
    std::fs::write(&relocated, serde_json::json!({"type":"user","sessionId":"parent-id","isSidechain":true,"message":{"content":"relocated child"}}).to_string()).unwrap();
    for provider in ["claude", "qoder", "qoderwork"] {
        let out = dir.path().join(provider);
        let output = run_waylog(
            dir.path(),
            &[
                "pull",
                "--provider",
                provider,
                "--source",
                parent.to_str().unwrap(),
                "--output-dir",
                out.to_str().unwrap(),
            ],
        );
        assert!(output.status.success());
        let files = std::fs::read_dir(&out)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect::<Vec<_>>();
        assert_eq!(files.len(), 1);
        let original = std::fs::read(&files[0]).unwrap();
        for source in [&child, &relocated] {
            let output = run_waylog(
                dir.path(),
                &[
                    "pull",
                    "--provider",
                    provider,
                    "--source",
                    source.to_str().unwrap(),
                    "--output-dir",
                    out.to_str().unwrap(),
                ],
            );
            assert!(!output.status.success(), "{provider}");
            assert!(
                String::from_utf8_lossy(&output.stderr).contains("independent session identity")
            );
            assert_eq!(std::fs::read_dir(&out).unwrap().count(), 1);
            assert_eq!(std::fs::read(&files[0]).unwrap(), original);
        }
    }
}

#[test]
fn gemini_and_antigravity_export_source_trees_and_selected_transcripts_without_project_metadata() {
    for provider in ["gemini", "antigravity"] {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source");
        for id in ["one", "two"] {
            let file = if provider == "gemini" {
                source.join(format!("project/chats/session-{id}.jsonl"))
            } else {
                source.join(format!(
                    "brain/{id}/.system_generated/logs/transcript_full.jsonl"
                ))
            };
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            let records = if provider == "gemini" {
                vec![
                    serde_json::json!({"sessionId":id,"projectHash":"opaque"}),
                    serde_json::json!({"id":"u","type":"user","content":format!("question-{id}")}),
                    serde_json::json!({"id":"a","type":"gemini","content":format!("answer-{id}")}),
                ]
            } else {
                vec![
                    serde_json::json!({"type":"USER_INPUT","source":"USER_EXPLICIT","content":format!("question-{id}")}),
                    serde_json::json!({"type":"PLANNER_RESPONSE","source":"MODEL","content":format!("answer-{id}")}),
                ]
            };
            std::fs::write(
                file,
                records
                    .iter()
                    .map(serde_json::Value::to_string)
                    .collect::<Vec<_>>()
                    .join("\n"),
            )
            .unwrap();
        }
        if provider != "gemini" {
            std::fs::write(source.join("conversation_summaries.db"), "not sqlite").unwrap();
        }
        for (selection, expected) in [(None, 2), (Some("two"), 1)] {
            let out = dir.path().join(if selection.is_some() {
                "selected"
            } else {
                "all"
            });
            let mut args = vec![
                "pull",
                "--provider",
                provider,
                "--source",
                source.to_str().unwrap(),
                "--output-dir",
                out.to_str().unwrap(),
            ];
            if let Some(id) = selection {
                args.extend(["--session", id]);
            }
            let result = run_waylog(dir.path(), &args);
            assert!(
                result.status.success(),
                "{}",
                String::from_utf8_lossy(&result.stderr)
            );
            let files: Vec<_> = std::fs::read_dir(&out)
                .unwrap()
                .map(|e| e.unwrap().path())
                .collect();
            assert_eq!(files.len(), expected);
            let text = files
                .iter()
                .map(|f| std::fs::read_to_string(f).unwrap())
                .collect::<Vec<_>>()
                .join("\n");
            assert!(text.contains("question-two") && text.contains("answer-two"));
            if selection.is_some() {
                assert!(!text.contains("question-one") && !text.contains("answer-one"));
            } else {
                assert!(text.contains("question-one") && text.contains("answer-one"));
            }
        }
        let result = run_waylog(
            dir.path(),
            &[
                "pull",
                "--provider",
                provider,
                "--source",
                source.to_str().unwrap(),
                "--session",
                "missing",
                "--output-dir",
                dir.path().join("missing").to_str().unwrap(),
            ],
        );
        assert!(!result.status.success());
    }
}

#[test]
fn source_pull_is_incremental_and_honors_force() {
    for format in ["markdown", "json"] {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("session.jsonl");
        let output_dir = dir.path().join("out");
        write_qoder_session(&source, "session-inc", dir.path(), "initial response");

        let base_args = [
            "pull",
            "--provider",
            "qoder",
            "--source",
            source.to_str().unwrap(),
            "--output-dir",
            output_dir.to_str().unwrap(),
            "--format",
            format,
        ];

        // First pull exports the session.
        let first = run_waylog(dir.path(), &base_args);
        assert!(
            first.status.success(),
            "{format}: {}",
            String::from_utf8_lossy(&first.stderr)
        );
        assert!(
            String::from_utf8_lossy(&first.stdout).contains("1 sessions updated, 0 up to date.")
        );

        let exported = std::fs::read_dir(&output_dir)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let initial_bytes = std::fs::read(&exported).unwrap();
        let pinned = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
        std::fs::File::options()
            .write(true)
            .open(&exported)
            .unwrap()
            .set_modified(pinned)
            .unwrap();

        // Second pull without --force sees identical content and leaves the file untouched.
        let second = run_waylog(dir.path(), &base_args);
        assert!(
            second.status.success(),
            "{format}: {}",
            String::from_utf8_lossy(&second.stderr)
        );
        assert!(
            String::from_utf8_lossy(&second.stdout).contains("0 sessions updated, 1 up to date.")
        );
        assert_eq!(std::fs::read(&exported).unwrap(), initial_bytes);
        assert_eq!(
            std::fs::metadata(&exported).unwrap().modified().unwrap(),
            pinned
        );

        // Passing --force rewrites even when content is unchanged.
        let mut forced_args = base_args.to_vec();
        forced_args.push("--force");
        let forced = run_waylog(dir.path(), &forced_args);
        assert!(
            forced.status.success(),
            "{format}: {}",
            String::from_utf8_lossy(&forced.stderr)
        );
        assert!(
            String::from_utf8_lossy(&forced.stdout).contains("1 sessions updated, 0 up to date.")
        );
        assert!(std::fs::metadata(&exported).unwrap().modified().unwrap() > pinned);

        // Editing source content (same message count) updates the export without --force.
        std::fs::File::options()
            .write(true)
            .open(&exported)
            .unwrap()
            .set_modified(pinned)
            .unwrap();
        write_qoder_session(&source, "session-inc", dir.path(), "updated response");
        let updated = run_waylog(dir.path(), &base_args);
        assert!(
            updated.status.success(),
            "{format}: {}",
            String::from_utf8_lossy(&updated.stderr)
        );
        assert!(
            String::from_utf8_lossy(&updated.stdout).contains("1 sessions updated, 0 up to date.")
        );
        assert!(std::fs::metadata(&exported).unwrap().modified().unwrap() > pinned);
        let content = std::fs::read_to_string(&exported).unwrap();
        assert!(content.contains("updated response"));
        assert!(!content.contains("initial response"));
    }
}

#[cfg(unix)]
#[test]
fn all_pull_exports_multi_project_local_history_and_supports_session_filter() {
    let dir = tempfile::tempdir().unwrap();
    let fake_home = dir.path().join("home");
    let workdir = dir.path().join("unrelated-workdir");
    std::fs::create_dir_all(&workdir).unwrap();

    // Codex: active + archived across two different projects
    let codex_active = fake_home.join(".codex/sessions/2026/04/01");
    let codex_archive = fake_home.join(".codex/archived_sessions");
    std::fs::create_dir_all(&codex_active).unwrap();
    std::fs::create_dir_all(&codex_archive).unwrap();
    let codex_lines = |id: &str, cwd: &str, text: &str| {
        [
            serde_json::json!({"type":"session_meta","payload":{"id":id,"cwd":cwd}}),
            serde_json::json!({"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":text}]}}),
        ]
        .iter()
        .map(serde_json::Value::to_string)
        .collect::<Vec<_>>()
        .join("\n")
    };
    std::fs::write(
        codex_active.join("rollout-a.jsonl"),
        codex_lines("codex-a", "/proj/a", "codex active request"),
    )
    .unwrap();
    std::fs::write(
        codex_archive.join("rollout-b.jsonl"),
        codex_lines("codex-b", "/proj/b", "codex archived request"),
    )
    .unwrap();

    // Claude: one main session and one nested subagent
    let claude_proj = fake_home.join(".claude/projects/-proj-c");
    std::fs::create_dir_all(claude_proj.join("subagents")).unwrap();
    write_qoder_session(
        &claude_proj.join("claude-c.jsonl"),
        "claude-c",
        Path::new("/proj/c"),
        "claude main answer",
    );
    write_qoder_session(
        &claude_proj.join("subagents/child.jsonl"),
        "claude-child",
        Path::new("/proj/c"),
        "claude child answer",
    );

    // OpenCode: two sessions from different projects
    let opencode_dir = fake_home.join(".local/share/opencode");
    std::fs::create_dir_all(&opencode_dir).unwrap();
    let conn = rusqlite::Connection::open(opencode_dir.join("opencode.db")).unwrap();
    conn.execute_batch(
        "CREATE TABLE session(id TEXT PRIMARY KEY, directory TEXT NOT NULL, time_created INTEGER NOT NULL, time_updated INTEGER NOT NULL);
         CREATE TABLE message(id TEXT PRIMARY KEY, session_id TEXT NOT NULL, time_created INTEGER NOT NULL, data TEXT NOT NULL);
         CREATE TABLE part(id TEXT PRIMARY KEY, message_id TEXT NOT NULL, session_id TEXT NOT NULL, data TEXT NOT NULL);",
    )
    .unwrap();
    for (id, project, text, updated) in [
        ("ses_d", "/proj/d", "opencode proj d", 1_700_000_001_000_i64),
        ("ses_e", "/proj/e", "opencode proj e", 1_700_000_002_000_i64),
    ] {
        conn.execute(
            "INSERT INTO session VALUES (?1, ?2, 1700000000000, ?3)",
            rusqlite::params![id, project, updated],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO message VALUES (?1, ?2, 1700000000000, ?3)",
            rusqlite::params![format!("msg_{id}"), id, r#"{"role":"user"}"#],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO part VALUES (?1, ?2, ?3, ?4)",
            rusqlite::params![
                format!("prt_{id}"),
                format!("msg_{id}"),
                id,
                serde_json::json!({"type":"text","text":text}).to_string()
            ],
        )
        .unwrap();
    }
    drop(conn);

    let run_with_home = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_waylog"))
            .args(args)
            .current_dir(&workdir)
            .env_remove("CLAUDE_CONFIG_DIR")
            .env("HOME", &fake_home)
            .env("XDG_DATA_HOME", fake_home.join(".local/share"))
            .env("XDG_CONFIG_HOME", fake_home.join(".config"))
            .output()
            .expect("waylog should run")
    };

    let out_all = dir.path().join("out-all");
    let output = run_with_home(&["pull", "--all", "--output-dir", out_all.to_str().unwrap()]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("Pulling all local chat history across all projects"));

    let exported: Vec<_> = std::fs::read_dir(&out_all)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(exported.len(), 5);
    let combined: String = exported
        .iter()
        .map(|path| std::fs::read_to_string(path).unwrap())
        .collect::<Vec<_>>()
        .join("\n");
    for expected in [
        "codex active request",
        "codex archived request",
        "claude main answer",
        "opencode proj d",
        "opencode proj e",
    ] {
        assert!(combined.contains(expected), "missing {expected}");
    }
    assert!(!combined.contains("claude child answer"));

    // JSON terminal output reports pull_start coherently.
    let json_output = run_with_home(&[
        "--output",
        "json",
        "pull",
        "--all",
        "--output-dir",
        out_all.to_str().unwrap(),
    ]);
    assert!(json_output.status.success());
    let first_line = String::from_utf8_lossy(&json_output.stdout)
        .lines()
        .next()
        .unwrap()
        .to_string();
    let event: serde_json::Value = serde_json::from_str(&first_line).unwrap();
    assert_eq!(event["level"], "pull_start");
    assert_eq!(
        event["message"],
        "Pulling all local chat history across all projects"
    );

    // --all + --provider + --session exports only the matching session and fails when missing.
    let out_one = dir.path().join("out-one");
    let selected = run_with_home(&[
        "pull",
        "--all",
        "--provider",
        "codex",
        "--session",
        "codex-b",
        "--output-dir",
        out_one.to_str().unwrap(),
    ]);
    assert!(
        selected.status.success(),
        "{}",
        String::from_utf8_lossy(&selected.stderr)
    );
    let selected_files: Vec<_> = std::fs::read_dir(&out_one)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(selected_files.len(), 1);
    assert!(std::fs::read_to_string(&selected_files[0])
        .unwrap()
        .contains("codex archived request"));

    let missing = run_with_home(&[
        "pull",
        "--all",
        "--provider",
        "codex",
        "--session",
        "does-not-exist",
        "--output-dir",
        dir.path().join("out-missing").to_str().unwrap(),
    ]);
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("does-not-exist"));
}

#[test]
fn partial_failure_summary_reports_failed_count_in_text_and_json() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("source");
    std::fs::create_dir(&source).unwrap();
    write_qoder_session(&source.join("valid.jsonl"), "valid-id", dir.path(), "ok");
    std::fs::write(source.join("broken.jsonl"), "not valid json\n").unwrap();

    let out_text = dir.path().join("out-text");
    let text_run = run_waylog(
        dir.path(),
        &[
            "pull",
            "--provider",
            "qoder",
            "--source",
            source.to_str().unwrap(),
            "--output-dir",
            out_text.to_str().unwrap(),
        ],
    );
    assert!(
        text_run.status.success(),
        "{}",
        String::from_utf8_lossy(&text_run.stderr)
    );
    let stdout = String::from_utf8_lossy(&text_run.stdout);
    assert!(
        stdout.contains("1 sessions updated, 0 up to date, 1 failed."),
        "unexpected stdout: {stdout}"
    );

    let out_json = dir.path().join("out-json");
    let json_run = run_waylog(
        dir.path(),
        &[
            "--output",
            "json",
            "pull",
            "--provider",
            "qoder",
            "--source",
            source.to_str().unwrap(),
            "--output-dir",
            out_json.to_str().unwrap(),
        ],
    );
    assert!(
        json_run.status.success(),
        "{}",
        String::from_utf8_lossy(&json_run.stderr)
    );
    let summary_line = String::from_utf8_lossy(&json_run.stdout)
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .find(|value| value["level"] == "summary")
        .expect("summary JSON event");
    assert!(
        summary_line["message"]
            .as_str()
            .unwrap()
            .starts_with("1 synced, 0 up to date, 1 failed; history:"),
        "unexpected json summary: {summary_line}"
    );
}

#[cfg(unix)]
#[test]
fn recursive_pull_under_hidden_ancestor_matches_all_providers_with_structured_tools() {
    let dir = tempfile::tempdir().unwrap();
    let fake_home = dir.path().join("home");
    let raft_agents = fake_home.join(".raft/agents");
    let ag_project = raft_agents.join("agent-ag");
    let codex_project = raft_agents.join("agent-codex");
    let pi_project = raft_agents.join("agent-pi");
    let qoder_project = raft_agents.join("agent-qoder");
    let hidden_child = raft_agents.join(".hidden-agent");
    let waylog_child = raft_agents.join(".waylog/nested");
    let outside_project = fake_home.join("outside-project");
    for path in [
        &ag_project,
        &codex_project,
        &pi_project,
        &qoder_project,
        &hidden_child,
        &waylog_child,
        &outside_project,
    ] {
        std::fs::create_dir_all(path).unwrap();
    }

    // 1. Antigravity: workspace_uris in conversation_summaries.db + tool_calls
    let ag_root = fake_home.join(".gemini/antigravity-cli");
    let ag_logs = ag_root.join("brain/ag-session/.system_generated/logs");
    std::fs::create_dir_all(&ag_logs).unwrap();
    std::fs::write(
        ag_logs.join("transcript_full.jsonl"),
        [
            serde_json::json!({"type":"USER_INPUT","source":"USER_EXPLICIT","created_at":"2026-12-20T01:00:00Z","content":"check status"}),
            serde_json::json!({
                "type": "PLANNER_RESPONSE",
                "source": "MODEL",
                "created_at": "2026-12-20T01:00:01Z",
                "content": "Checking.",
                "tool_calls": [{"name": "run_command", "args": {"CommandLine": "uptime"}}]
            }),
            serde_json::json!({
                "type": "GENERIC",
                "source": "MODEL",
                "status": "DONE",
                "exit_code": 0,
                "created_at": "2026-12-20T01:00:02Z",
                "content": "up 5 days"
            }),
        ]
        .iter()
        .map(serde_json::Value::to_string)
        .collect::<Vec<_>>()
        .join("\n"),
    )
    .unwrap();
    let ag_db = rusqlite::Connection::open(ag_root.join("conversation_summaries.db")).unwrap();
    ag_db
        .execute_batch("CREATE TABLE conversation_summaries (conversation_id TEXT PRIMARY KEY, workspace_uris TEXT);")
        .unwrap();
    ag_db
        .execute(
            "INSERT INTO conversation_summaries VALUES (?1, ?2)",
            [
                "ag-session",
                &serde_json::json!([format!("file://{}", ag_project.display())]).to_string(),
            ],
        )
        .unwrap();
    drop(ag_db);

    // 2. Codex: includes developer additional_tools declaration + real custom_tool_call/output
    let codex_dir = fake_home.join(".codex/sessions/2026/12/20");
    std::fs::create_dir_all(&codex_dir).unwrap();
    std::fs::write(
        codex_dir.join("rollout-codex.jsonl"),
        [
            serde_json::json!({"type":"session_meta","payload":{"id":"codex-sess","cwd":codex_project}}),
            serde_json::json!({"type":"turn_context","payload":{"model":"gpt-5.4"}}),
            serde_json::json!({
                "type": "response_item",
                "timestamp": "2026-12-20T02:00:00Z",
                "payload": {"type": "additional_tools", "id": "at_1", "role": "developer", "tools": [{"name": "exec"}]}
            }),
            serde_json::json!({
                "type": "response_item",
                "timestamp": "2026-12-20T02:00:01Z",
                "payload": {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "run"}]}
            }),
            serde_json::json!({
                "type": "response_item",
                "timestamp": "2026-12-20T02:00:02Z",
                "payload": {"type": "custom_tool_call", "status": "completed", "call_id": "call_1", "name": "exec", "input": "echo hi"}
            }),
            serde_json::json!({
                "type": "response_item",
                "timestamp": "2026-12-20T02:00:03Z",
                "payload": {"type": "custom_tool_call_output", "call_id": "call_1", "output": [{"type": "input_text", "text": "hi"}]}
            }),
        ]
        .iter()
        .map(serde_json::Value::to_string)
        .collect::<Vec<_>>()
        .join("\n"),
    )
    .unwrap();

    // 3. Pi: visible child under .raft/agents + hidden child + outside project
    let write_pi = |dir_name: &str, id: &str, cwd: &Path, text: &str| {
        let session_dir = fake_home.join(".pi/agent/sessions").join(dir_name);
        std::fs::create_dir_all(&session_dir).unwrap();
        std::fs::write(
            session_dir.join(format!("2026-12-20T03-00-00-000Z_{id}.jsonl")),
            [
                serde_json::json!({"type":"session","version":3,"id":id,"timestamp":"2026-12-20T03:00:00.000Z","cwd":cwd}),
                serde_json::json!({"type":"message","id":"u1","timestamp":"2026-12-20T03:00:01.000Z","message":{"role":"user","content":[{"type":"text","text":text}]}}),
                serde_json::json!({
                    "type": "message",
                    "id": "a1",
                    "timestamp": "2026-12-20T03:00:02.000Z",
                    "message": {
                        "role": "assistant",
                        "model": "deepseek-v4",
                        "content": [{"type": "toolCall", "id": "pi_call_1", "name": "bash", "arguments": {"command": "pwd"}}]
                    }
                }),
                serde_json::json!({
                    "type": "message",
                    "id": "tr1",
                    "timestamp": "2026-12-20T03:00:03.000Z",
                    "message": {
                        "role": "toolResult",
                        "toolCallId": "pi_call_1",
                        "toolName": "bash",
                        "content": [{"type": "text", "text": cwd.to_string_lossy()}],
                        "isError": false
                    }
                }),
            ]
            .iter()
            .map(serde_json::Value::to_string)
            .collect::<Vec<_>>()
            .join("\n"),
        )
        .unwrap();
    };
    write_pi("--visible-pi--", "pi-visible", &pi_project, "pi visible");
    write_pi("--hidden-pi--", "pi-hidden", &hidden_child, "pi hidden");
    write_pi("--waylog-pi--", "pi-waylog", &waylog_child, "pi waylog");
    write_pi(
        "--outside-pi--",
        "pi-outside",
        &outside_project,
        "pi outside",
    );

    // 4. Qoder CLI: encoded with `.` -> `-`, with workspace-directories + cwd + tool_use/tool_result
    let qoder_encoded: String = qoder_project
        .to_string_lossy()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let qoder_dir = fake_home.join(".qoder/projects").join(qoder_encoded);
    std::fs::create_dir_all(&qoder_dir).unwrap();
    std::fs::write(
        qoder_dir.join("qoder-sess.jsonl"),
        [
            serde_json::json!({"type":"workspace-directories","sessionId":"qoder-sess","directories":[qoder_project]}),
            serde_json::json!({"type":"user","sessionId":"qoder-sess","cwd":qoder_project,"timestamp":"2026-12-20T04:00:00.000Z","isSidechain":false,"message":{"role":"user","content":[{"type":"text","text":"search"}]}}),
            serde_json::json!({"type":"assistant","sessionId":"qoder-sess","cwd":qoder_project,"timestamp":"2026-12-20T04:00:01.000Z","isSidechain":false,"message":{"role":"assistant","model":"ultimate","content":[{"type":"tool_use","id":"fc_q1","callId":"call_q1","name":"Grep","input":{"pattern":"err"}}]}}),
            serde_json::json!({"type":"user","sessionId":"qoder-sess","cwd":qoder_project,"timestamp":"2026-12-20T04:00:02.000Z","isSidechain":false,"message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"fc_q1","content":"not found","is_error":true}]}}),
        ]
        .iter()
        .map(serde_json::Value::to_string)
        .collect::<Vec<_>>()
        .join("\n"),
    )
    .unwrap();

    let run_in = |cwd: &Path, args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_waylog"))
            .args(args)
            .current_dir(cwd)
            .env_remove("CLAUDE_CONFIG_DIR")
            .env("HOME", &fake_home)
            .env("XDG_DATA_HOME", fake_home.join(".local/share"))
            .env("XDG_CONFIG_HOME", fake_home.join(".config"))
            .output()
            .expect("waylog should run")
    };

    // Pull recursively from ~/.raft/agents WITHOUT --hidden: must match all 4 visible children.
    let out_default = dir.path().join("out-default");
    let res = run_in(
        &raft_agents,
        &[
            "pull",
            "--recursive",
            "--format",
            "json",
            "--include-tool-calls",
            "--output-dir",
            out_default.to_str().unwrap(),
        ],
    );
    assert!(
        res.status.success(),
        "{}",
        String::from_utf8_lossy(&res.stderr)
    );

    let docs: Vec<serde_json::Value> = std::fs::read_dir(&out_default)
        .unwrap()
        .map(|entry| {
            serde_json::from_slice(&std::fs::read(entry.unwrap().path()).unwrap()).unwrap()
        })
        .collect();
    assert_eq!(
        docs.len(),
        4,
        "expected 4 visible child sessions, got {docs:?}"
    );

    let by_provider = |name: &str| {
        docs.iter()
            .find(|doc| doc["provider"] == name)
            .unwrap_or_else(|| panic!("missing provider {name}"))
    };

    let ag_doc = by_provider("antigravity");
    assert_eq!(ag_doc["project"], ag_project.to_string_lossy().as_ref());
    let ag_tool = &ag_doc["turns"][1]["parts"][1];
    assert_eq!(ag_tool["kind"], "tool");
    assert_eq!(ag_tool["tool_name"], "run_command");
    assert_eq!(
        ag_tool["arguments"],
        serde_json::json!({"CommandLine": "uptime"})
    );
    assert_eq!(ag_tool["result"], "up 5 days");
    assert_eq!(ag_tool["is_error"], false);
    assert_eq!(ag_tool["tool_call_id"], serde_json::Value::Null);

    let codex_doc = by_provider("codex");
    assert_eq!(
        codex_doc["project"],
        codex_project.to_string_lossy().as_ref()
    );
    let codex_tools: Vec<_> = codex_doc["turns"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|t| t["parts"].as_array().into_iter().flatten())
        .filter(|p| p["kind"] == "tool")
        .collect();
    assert_eq!(codex_tools.len(), 1);
    assert_eq!(codex_tools[0]["tool_name"], "exec");
    assert_eq!(codex_tools[0]["arguments"], "echo hi");
    assert_eq!(codex_tools[0]["result"], "hi");
    assert_eq!(codex_tools[0]["is_error"], serde_json::Value::Null);
    assert_eq!(codex_tools[0]["tool_call_id"], "call_1");

    let pi_doc = by_provider("pi");
    assert_eq!(pi_doc["session_id"], "pi-visible");
    assert_eq!(pi_doc["project"], pi_project.to_string_lossy().as_ref());
    let pi_tool = &pi_doc["turns"][1]["parts"][0];
    assert_eq!(pi_tool["kind"], "tool");
    assert_eq!(pi_tool["tool_name"], "bash");
    assert_eq!(pi_tool["arguments"], serde_json::json!({"command": "pwd"}));
    assert_eq!(pi_tool["result"], pi_project.to_string_lossy().as_ref());
    assert_eq!(pi_tool["is_error"], false);
    assert_eq!(pi_tool["tool_call_id"], "pi_call_1");

    let qoder_doc = by_provider("qoder");
    assert_eq!(qoder_doc["session_id"], "qoder-sess");
    assert_eq!(
        qoder_doc["project"],
        qoder_project.to_string_lossy().as_ref()
    );
    let qoder_tool = &qoder_doc["turns"][1]["parts"][0];
    assert_eq!(qoder_tool["kind"], "tool");
    assert_eq!(qoder_tool["tool_name"], "Grep");
    assert_eq!(
        qoder_tool["arguments"],
        serde_json::json!({"pattern": "err"})
    );
    assert_eq!(qoder_tool["result"], "not found");
    assert_eq!(qoder_tool["is_error"], true);
    assert_eq!(qoder_tool["tool_call_id"], "fc_q1");

    // Passing --hidden includes `.hidden-agent` while still excluding `.waylog` and outside.
    let out_hidden = dir.path().join("out-hidden");
    let res_hidden = run_in(
        &raft_agents,
        &[
            "pull",
            "--recursive",
            "--hidden",
            "--format",
            "json",
            "--output-dir",
            out_hidden.to_str().unwrap(),
        ],
    );
    assert!(res_hidden.status.success());
    assert_eq!(std::fs::read_dir(&out_hidden).unwrap().count(), 5);

    // Direct non-recursive project pull for both `-p qoder` and `-p pi` inside hidden ancestor.
    let out_qoder = dir.path().join("out-qoder-single");
    let res_qoder = run_in(
        &qoder_project,
        &[
            "pull",
            "-p",
            "qoder",
            "--format",
            "json",
            "--include-tool-calls",
            "--output-dir",
            out_qoder.to_str().unwrap(),
        ],
    );
    assert!(res_qoder.status.success());
    assert_eq!(std::fs::read_dir(&out_qoder).unwrap().count(), 1);

    let out_pi = dir.path().join("out-pi-single");
    let res_pi = run_in(
        &pi_project,
        &[
            "pull",
            "-p",
            "pi",
            "--format",
            "json",
            "--include-tool-calls",
            "--output-dir",
            out_pi.to_str().unwrap(),
        ],
    );
    assert!(res_pi.status.success());
    assert_eq!(std::fs::read_dir(&out_pi).unwrap().count(), 1);
}

#[test]
fn cursor_cli_and_workbuddy_sources_export_cleanly_with_tools() {
    let dir = tempfile::tempdir().unwrap();

    // 1. Cursor CLI store.db source
    let cursor_session_dir = dir.path().join("cursor-src/ws-hash/cli-ses-1");
    std::fs::create_dir_all(&cursor_session_dir).unwrap();
    let store_path = cursor_session_dir.join("store.db");
    {
        use sha2::{Digest, Sha256};
        let conn = rusqlite::Connection::open(&store_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT);
             CREATE TABLE blobs (id TEXT PRIMARY KEY, data BLOB);",
        )
        .unwrap();
        let hex = |bytes: &[u8]| -> String { bytes.iter().map(|b| format!("{b:02x}")).collect() };
        let insert_blob = |data: &[u8]| -> Vec<u8> {
            let mut h = Sha256::new();
            h.update(data);
            let digest = h.finalize().to_vec();
            conn.execute(
                "INSERT INTO blobs VALUES (?1, ?2)",
                rusqlite::params![hex(&digest), data],
            )
            .unwrap();
            digest
        };
        let u = insert_blob(
            serde_json::json!({
                "role": "user",
                "content": [{"type": "text", "text": "<user_query>List files</user_query>"}]
            })
            .to_string()
            .as_bytes(),
        );
        let a = insert_blob(
            serde_json::json!({
                "role": "assistant",
                "content": [
                    {"type": "tool-call", "toolCallId": "c1", "toolName": "ls", "args": {"dir": "."}},
                    {"type": "text", "text": "Done."}
                ]
            })
            .to_string()
            .as_bytes(),
        );
        let t = insert_blob(
            serde_json::json!({
                "role": "tool",
                "content": [
                    {"type": "tool-result", "toolCallId": "c1", "toolName": "ls", "result": "Cargo.toml", "isError": false}
                ]
            })
            .to_string()
            .as_bytes(),
        );
        let mut root_proto = Vec::new();
        for digest in [&u, &a, &t] {
            root_proto.push((1 << 3) | 2);
            root_proto.push(32);
            root_proto.extend_from_slice(digest);
        }
        let root_hash = insert_blob(&root_proto);
        let meta0 = serde_json::json!({
            "createdAt": 1_780_000_000_000_i64,
            "latestRootBlobId": hex(&root_hash)
        });
        conn.execute(
            "INSERT INTO meta VALUES ('0', ?1)",
            [hex(meta0.to_string().as_bytes())],
        )
        .unwrap();
    }
    std::fs::write(
        cursor_session_dir.join("meta.json"),
        serde_json::json!({"cwd": "/workspace/demo", "createdAtMs": 1_780_000_000_000_i64})
            .to_string(),
    )
    .unwrap();

    let out_cursor_cli = dir.path().join("out-cursor-cli");
    let res = run_waylog(
        dir.path(),
        &[
            "pull",
            "--provider",
            "cursor-cli",
            "--source",
            dir.path().join("cursor-src").to_str().unwrap(),
            "--format",
            "json",
            "--include-tool-calls",
            "--output-dir",
            out_cursor_cli.to_str().unwrap(),
        ],
    );
    assert!(
        res.status.success(),
        "{}",
        String::from_utf8_lossy(&res.stderr)
    );
    let exported: Vec<_> = std::fs::read_dir(&out_cursor_cli)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(exported.len(), 1);
    let doc: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&exported[0]).unwrap()).unwrap();
    assert_eq!(doc["provider"], "cursor-cli");
    assert_eq!(doc["session_id"], "cli-ses-1");
    assert_eq!(doc["project"], "/workspace/demo");
    assert_eq!(doc["turns"][0]["content"], "List files");
    assert_eq!(doc["turns"][1]["parts"][0]["tool_name"], "ls");
    assert_eq!(doc["turns"][1]["parts"][0]["result"], "Cargo.toml");

    // 2. WorkBuddy source directory with deleted task filtered by workbuddy.db
    let wb_root = dir.path().join("workbuddy-src");
    let wb_proj = wb_root.join("projects/-workspace-demo");
    std::fs::create_dir_all(&wb_proj).unwrap();
    let active_id = "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa";
    let deleted_id = "bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb";
    std::fs::write(
        wb_proj.join(format!("{active_id}.jsonl")),
        [
            serde_json::json!({
                "type": "message",
                "role": "user",
                "sessionId": active_id,
                "cwd": "/workspace/demo",
                "timestamp": 1_780_000_000_000_i64,
                "content": [{"type": "input_text", "text": "<system-reminder>ctx</system-reminder><user_query>hello wb</user_query>"}]
            }),
            serde_json::json!({
                "type": "message",
                "role": "assistant",
                "sessionId": active_id,
                "timestamp": 1_780_000_001_000_i64,
                "providerData": {"model": "hunyuan-t1"},
                "content": [{"type": "output_text", "text": "hi from wb"}]
            }),
        ]
        .iter()
        .map(serde_json::Value::to_string)
        .collect::<Vec<_>>()
        .join("\n"),
    )
    .unwrap();
    std::fs::write(
        wb_proj.join(format!("{deleted_id}.jsonl")),
        serde_json::json!({
            "type": "message",
            "role": "user",
            "sessionId": deleted_id,
            "cwd": "/workspace/demo",
            "timestamp": 1_780_000_000_000_i64,
            "content": [{"type": "input_text", "text": "<user_query>deleted</user_query>"}]
        })
        .to_string(),
    )
    .unwrap();
    {
        let conn = rusqlite::Connection::open(wb_root.join("workbuddy.db")).unwrap();
        conn.execute_batch(
            "CREATE TABLE sessions (id TEXT PRIMARY KEY, deleted_at INTEGER);
             INSERT INTO sessions VALUES ('aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa', NULL);
             INSERT INTO sessions VALUES ('bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb', 1780000099999);",
        )
        .unwrap();
    }

    let out_wb = dir.path().join("out-wb");
    let res_wb = run_waylog(
        dir.path(),
        &[
            "pull",
            "--provider",
            "workbuddy",
            "--source",
            wb_root.to_str().unwrap(),
            "--format",
            "json",
            "--output-dir",
            out_wb.to_str().unwrap(),
        ],
    );
    assert!(
        res_wb.status.success(),
        "{}",
        String::from_utf8_lossy(&res_wb.stderr)
    );
    let wb_files: Vec<_> = std::fs::read_dir(&out_wb)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(wb_files.len(), 1);
    let wb_doc: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&wb_files[0]).unwrap()).unwrap();
    assert_eq!(wb_doc["provider"], "workbuddy");
    assert_eq!(wb_doc["session_id"], active_id);
    assert_eq!(wb_doc["turns"][0]["content"], "hello wb");
    assert_eq!(wb_doc["turns"][1]["parts"][0]["content"], "hi from wb");
}

#[test]
fn include_subagents_flag_applies_to_opencode_and_gemini() {
    let dir = tempfile::tempdir().unwrap();

    // OpenCode DB with one parent and one child session
    let db = dir.path().join("opencode.db");
    {
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE session (id TEXT PRIMARY KEY, directory TEXT NOT NULL, parent_id TEXT, time_created INTEGER NOT NULL, time_updated INTEGER NOT NULL);
             CREATE TABLE message (id TEXT PRIMARY KEY, session_id TEXT NOT NULL, time_created INTEGER NOT NULL, data TEXT NOT NULL);
             CREATE TABLE part (id TEXT PRIMARY KEY, message_id TEXT NOT NULL, session_id TEXT NOT NULL, data TEXT NOT NULL);
             INSERT INTO session VALUES ('ses_main', '/proj', NULL, 1700000000000, 1700000001000);
             INSERT INTO session VALUES ('ses_sub', '/proj', 'ses_main', 1700000000000, 1700000002000);
             INSERT INTO message VALUES ('m1', 'ses_main', 1700000000000, '{\"role\":\"user\"}');
             INSERT INTO message VALUES ('m2', 'ses_sub', 1700000000000, '{\"role\":\"user\"}');
             INSERT INTO part VALUES ('p1', 'm1', 'ses_main', '{\"type\":\"text\",\"text\":\"main\"}');
             INSERT INTO part VALUES ('p2', 'm2', 'ses_sub', '{\"type\":\"text\",\"text\":\"sub\"}');",
        )
        .unwrap();
    }

    let out_default = dir.path().join("oc-default");
    let res = run_waylog(
        dir.path(),
        &[
            "pull",
            "--provider",
            "opencode",
            "--source",
            db.to_str().unwrap(),
            "--output-dir",
            out_default.to_str().unwrap(),
        ],
    );
    assert!(res.status.success());
    assert_eq!(std::fs::read_dir(&out_default).unwrap().count(), 1);

    let out_sub = dir.path().join("oc-sub");
    let res_sub = run_waylog(
        dir.path(),
        &[
            "pull",
            "--provider",
            "opencode",
            "--source",
            db.to_str().unwrap(),
            "--include-subagents",
            "--output-dir",
            out_sub.to_str().unwrap(),
        ],
    );
    assert!(res_sub.status.success());
    assert_eq!(std::fs::read_dir(&out_sub).unwrap().count(), 2);

    // Gemini source directory with one main and one subagent recording:
    // turning --include-subagents off after exporting must never wipe the existing subagent file.
    let gemini_dir = dir.path().join("gemini-chats");
    std::fs::create_dir_all(&gemini_dir).unwrap();
    let main_log = gemini_dir.join("main.jsonl");
    let sub_log = gemini_dir.join("sub.jsonl");
    std::fs::write(
        &main_log,
        concat!(
            r#"{"sessionId":"gem-main","kind":"main"}"#,
            "\n",
            r#"{"id":"u1","type":"user","content":"main prompt"}"#,
            "\n"
        ),
    )
    .unwrap();
    std::fs::write(
        &sub_log,
        concat!(
            r#"{"sessionId":"gem-sub","kind":"subagent"}"#,
            "\n",
            r#"{"id":"u2","type":"user","content":"subagent prompt"}"#,
            "\n"
        ),
    )
    .unwrap();

    let out_gem = dir.path().join("gem-out");
    let gem_with_sub = run_waylog(
        dir.path(),
        &[
            "pull",
            "--provider",
            "gemini",
            "--source",
            gemini_dir.to_str().unwrap(),
            "--include-subagents",
            "--output-dir",
            out_gem.to_str().unwrap(),
        ],
    );
    assert!(gem_with_sub.status.success());
    let exported_with_sub: Vec<_> = std::fs::read_dir(&out_gem)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(exported_with_sub.len(), 2);
    let sub_export_path = exported_with_sub
        .iter()
        .find(|p| p.file_name().unwrap().to_string_lossy().contains("gem-sub"))
        .unwrap()
        .clone();
    let sub_before = std::fs::read_to_string(&sub_export_path).unwrap();
    assert!(sub_before.contains("subagent prompt"));

    // Re-running without --include-subagents (both directory and direct file --source)
    // must leave the previously exported subagent file completely intact.
    for source_path in [&gemini_dir, &sub_log] {
        let gem_without_sub = run_waylog(
            dir.path(),
            &[
                "pull",
                "--provider",
                "gemini",
                "--source",
                source_path.to_str().unwrap(),
                "--output-dir",
                out_gem.to_str().unwrap(),
            ],
        );
        assert!(gem_without_sub.status.success());
        assert_eq!(
            std::fs::read_to_string(&sub_export_path).unwrap(),
            sub_before
        );
    }
}

#[test]
fn antigravity_all_pull_discovers_all_active_roots_and_rejects_removed_surface_names() {
    let dir = tempfile::tempdir().unwrap();
    let fake_home = dir.path().join("home");
    let workdir = dir.path().join("workdir");
    std::fs::create_dir_all(&fake_home).unwrap();
    std::fs::create_dir_all(&workdir).unwrap();

    #[cfg(target_os = "macos")]
    let app_data = fake_home.join("Library/Application Support");
    #[cfg(target_os = "windows")]
    let app_data = fake_home.join("AppData/Roaming");
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let app_data = fake_home.join(".config");

    let write_agy = |root: &Path, id: &str, text: &str| {
        let logs = root.join("brain").join(id).join(".system_generated/logs");
        std::fs::create_dir_all(&logs).unwrap();
        std::fs::write(
            logs.join("transcript_full.jsonl"),
            format!(
                concat!(
                    r#"{{"type":"USER_INPUT","source":"USER_EXPLICIT","created_at":"2026-12-30T01:00:00Z","content":"{}"}}"#,
                    "\n",
                    r#"{{"type":"PLANNER_RESPONSE","source":"MODEL","created_at":"2026-12-30T01:00:01Z","content":"reply-{}"}}"#,
                    "\n"
                ),
                text, id
            ),
        )
        .unwrap();
    };

    write_agy(
        &fake_home.join(".gemini/antigravity-cli"),
        "cli-session",
        "hello from cli",
    );
    write_agy(
        &fake_home.join(".gemini/antigravity"),
        "app-session",
        "hello from app",
    );
    write_agy(
        &app_data.join("orca/agy-sessions/9d97d24b"),
        "orca-session",
        "hello from orca",
    );

    let run_isolated = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_waylog"))
            .args(args)
            .current_dir(&workdir)
            .env("HOME", &fake_home)
            .env("USERPROFILE", &fake_home)
            .env("XDG_CONFIG_HOME", &app_data)
            .env("APPDATA", &app_data)
            .output()
            .expect("waylog should run")
    };

    let out_agy = dir.path().join("out-agy");
    let agy = run_isolated(&[
        "pull",
        "--provider",
        "antigravity",
        "--all",
        "--format",
        "json",
        "--output-dir",
        out_agy.to_str().unwrap(),
    ]);
    assert!(
        agy.status.success(),
        "{}",
        String::from_utf8_lossy(&agy.stderr)
    );
    let docs: Vec<serde_json::Value> = std::fs::read_dir(&out_agy)
        .unwrap()
        .map(|e| {
            serde_json::from_str(&std::fs::read_to_string(e.unwrap().path()).unwrap()).unwrap()
        })
        .collect();
    assert_eq!(docs.len(), 3);
    let mut ids: Vec<&str> = docs
        .iter()
        .map(|doc| {
            assert_eq!(doc["provider"], "antigravity");
            doc["session_id"].as_str().unwrap()
        })
        .collect();
    ids.sort();
    assert_eq!(ids, vec!["app-session", "cli-session", "orca-session"]);

    for removed in ["antigravity-2", "antigravity-2.0", "antigravity-ide"] {
        let out_removed = dir.path().join(format!("out-{removed}"));
        let res = run_isolated(&[
            "pull",
            "--provider",
            removed,
            "--all",
            "--output-dir",
            out_removed.to_str().unwrap(),
        ]);
        assert_eq!(res.status.code(), Some(64), "{removed} should be rejected");
        assert!(
            String::from_utf8_lossy(&res.stderr).contains("not a recognized provider"),
            "unexpected stderr for {removed}: {}",
            String::from_utf8_lossy(&res.stderr)
        );
    }
}

#[test]
fn antigravity_source_directory_deduplicates_duplicate_session_ids_by_newest_mtime() {
    use std::time::{Duration, UNIX_EPOCH};

    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("collected");

    // Lexicographically earlier root (`a-app`) holds a NEWER transcript than later root (`z-cli`).
    let write_root = |root_name: &str, text: &str, mtime_secs: u64| {
        let logs = source
            .join(root_name)
            .join("brain/shared-session/.system_generated/logs");
        std::fs::create_dir_all(&logs).unwrap();
        let path = logs.join("transcript_full.jsonl");
        let file = std::fs::File::create(&path).unwrap();
        std::io::Write::write_all(
            &mut &file,
            format!(
                concat!(
                    r#"{{"type":"USER_INPUT","source":"USER_EXPLICIT","created_at":"2026-12-30T01:00:00Z","content":"{}"}}"#,
                    "\n"
                ),
                text
            )
            .as_bytes(),
        )
        .unwrap();
        file.set_modified(UNIX_EPOCH + Duration::from_secs(mtime_secs))
            .unwrap();
    };

    write_root("a-app", "newer app copy", 1_700_000_200);
    write_root("z-cli", "older cli copy", 1_700_000_100);

    for (out_name, session_flag) in [("out-all", None), ("out-one", Some("shared-session"))] {
        let out = dir.path().join(out_name);
        let mut args = vec![
            "pull",
            "--provider",
            "antigravity",
            "--source",
            source.to_str().unwrap(),
            "--format",
            "json",
            "--output-dir",
            out.to_str().unwrap(),
        ];
        if let Some(id) = session_flag {
            args.extend(["--session", id]);
        }
        let res = run_waylog(dir.path(), &args);
        assert!(
            res.status.success(),
            "{out_name}: {}",
            String::from_utf8_lossy(&res.stderr)
        );
        let files: Vec<_> = std::fs::read_dir(&out)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(files.len(), 1);
        let doc: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&files[0]).unwrap()).unwrap();
        assert_eq!(doc["session_id"], "shared-session");
        assert_eq!(doc["turns"][0]["content"], "newer app copy");
    }
}
