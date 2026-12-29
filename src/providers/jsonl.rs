use crate::error::{Result, WaylogError};
use serde::de::DeserializeOwned;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use tokio::fs::File;
use tokio::io::{AsyncBufReadExt, BufReader};

/// Reads newline-delimited JSON records at the byte level, skipping isolated malformed
/// lines and tolerating an unfinished final record (including truncated multibyte UTF-8
/// at EOF) while still failing files that have zero valid records and parse errors.
pub(super) struct JsonlReader {
    reader: BufReader<File>,
    buf: Vec<u8>,
    source: PathBuf,
    line_number: usize,
    valid_records: usize,
    first_error: Option<WaylogError>,
}

enum LineOutcome<T> {
    Record(T),
    Skip,
    UnfinishedEof,
}

fn parse_jsonl_line<T: DeserializeOwned>(
    raw: &[u8],
    source: &Path,
    line_number: usize,
    valid_records: &mut usize,
    first_error: &mut Option<WaylogError>,
) -> LineOutcome<T> {
    let ends_with_newline = raw.ends_with(b"\n");
    let text = match std::str::from_utf8(raw) {
        Ok(text) => text,
        Err(error) => {
            let unfinished_eof = !ends_with_newline && error.error_len().is_none();
            tracing::warn!(
                path = %source.display(),
                line = line_number,
                %error,
                "Skipping invalid UTF-8 JSONL line"
            );
            if first_error.is_none() {
                *first_error = Some(WaylogError::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    error,
                )));
            }
            return if unfinished_eof {
                LineOutcome::UnfinishedEof
            } else {
                LineOutcome::Skip
            };
        }
    };

    if text.trim().is_empty() {
        return LineOutcome::Skip;
    }

    match serde_json::from_str(text) {
        Ok(record) => {
            *valid_records += 1;
            LineOutcome::Record(record)
        }
        Err(error) => {
            let unfinished_eof = error.is_eof() && !ends_with_newline;
            tracing::warn!(
                path = %source.display(),
                line = line_number,
                %error,
                "Skipping malformed JSONL line"
            );
            if first_error.is_none() {
                *first_error = Some(error.into());
            }
            if unfinished_eof {
                LineOutcome::UnfinishedEof
            } else {
                LineOutcome::Skip
            }
        }
    }
}

/// Synchronously parse JSONL records from an in-memory byte buffer using the same
/// recovery and error semantics as [`JsonlReader`].
pub(super) fn parse_jsonl_bytes<T: DeserializeOwned>(
    bytes: &[u8],
    source: &Path,
) -> Result<Vec<T>> {
    let mut records = Vec::new();
    let mut valid_records = 0;
    let mut first_error = None;

    for (index, raw_line) in bytes.split_inclusive(|&byte| byte == b'\n').enumerate() {
        match parse_jsonl_line(
            raw_line,
            source,
            index + 1,
            &mut valid_records,
            &mut first_error,
        ) {
            LineOutcome::Record(record) => records.push(record),
            LineOutcome::Skip => {}
            LineOutcome::UnfinishedEof => break,
        }
    }

    if valid_records == 0 {
        if let Some(error) = first_error {
            return Err(error);
        }
    }
    Ok(records)
}

/// Scan up to `max_lines` non-empty UTF-8 lines of a JSONL file for lightweight header
/// probing, skipping isolated invalid UTF-8 lines without failing the probe.
pub(super) async fn probe_jsonl(
    path: &Path,
    max_lines: usize,
    mut visit: impl FnMut(&str) -> ControlFlow<()>,
) -> Result<()> {
    let mut reader = BufReader::new(File::open(path).await?);
    let mut buf = Vec::new();
    let mut checked = 0;

    while checked < max_lines {
        buf.clear();
        if reader.read_until(b'\n', &mut buf).await? == 0 {
            break;
        }
        let Ok(text) = std::str::from_utf8(&buf) else {
            checked += 1;
            continue;
        };
        if text.trim().is_empty() {
            continue;
        }
        checked += 1;
        if visit(text).is_break() {
            break;
        }
    }
    Ok(())
}

impl JsonlReader {
    pub(super) async fn open(path: &Path) -> Result<Self> {
        Ok(Self {
            reader: BufReader::new(File::open(path).await?),
            buf: Vec::new(),
            source: path.to_path_buf(),
            line_number: 0,
            valid_records: 0,
            first_error: None,
        })
    }

    pub(super) async fn next<T: DeserializeOwned>(&mut self) -> Result<Option<T>> {
        loop {
            self.buf.clear();
            if self.reader.read_until(b'\n', &mut self.buf).await? == 0 {
                if self.valid_records == 0 {
                    if let Some(error) = self.first_error.take() {
                        return Err(error);
                    }
                }
                return Ok(None);
            }
            self.line_number += 1;
            match parse_jsonl_line(
                &self.buf,
                &self.source,
                self.line_number,
                &mut self.valid_records,
                &mut self.first_error,
            ) {
                LineOutcome::Record(record) => return Ok(Some(record)),
                LineOutcome::Skip => continue,
                LineOutcome::UnfinishedEof => {
                    if self.valid_records == 0 {
                        if let Some(previous) = self.first_error.take() {
                            return Err(previous);
                        }
                    }
                    return Ok(None);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    use tempfile::TempDir;

    #[tokio::test]
    async fn accepts_complete_unterminated_record_and_retries_a_growing_tail() {
        let dir = TempDir::new().unwrap();
        let file = dir.path().join("live.jsonl");
        tokio::fs::write(&file, "{\"id\":1}\n{\"id\":")
            .await
            .unwrap();
        let mut reader = JsonlReader::open(&file).await.unwrap();
        assert_eq!(reader.next::<Value>().await.unwrap().unwrap()["id"], 1);
        assert!(reader.next::<Value>().await.unwrap().is_none());
        tokio::fs::write(&file, "{\"id\":1}\n{\"id\":2}")
            .await
            .unwrap();
        let mut reader = JsonlReader::open(&file).await.unwrap();
        reader.next::<Value>().await.unwrap();
        assert_eq!(reader.next::<Value>().await.unwrap().unwrap()["id"], 2);
    }

    #[tokio::test]
    async fn skips_isolated_malformed_lines_and_keeps_valid_records() {
        let dir = TempDir::new().unwrap();
        let file = dir.path().join("partial.jsonl");
        let content = concat!(
            "{\"id\":\n",
            "{\"id\":1}\n",
            "{\"text\":\"unescaped newline\n",
            "continuation\"}\n",
            "{\"id\":2}\n",
        );
        tokio::fs::write(&file, content).await.unwrap();
        let mut reader = JsonlReader::open(&file).await.unwrap();
        let mut ids = Vec::new();
        while let Some(record) = reader.next::<Value>().await.unwrap() {
            ids.push(record["id"].as_i64().unwrap());
        }
        assert_eq!(ids, vec![1, 2]);
    }

    #[tokio::test]
    async fn skips_invalid_utf8_lines_and_tolerates_truncated_multibyte_utf8_at_eof() {
        let dir = TempDir::new().unwrap();
        let file = dir.path().join("utf8-tail.jsonl");
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"{\"id\":1}\n");
        bytes.extend_from_slice(b"\xff\xfe\n");
        bytes.extend_from_slice(b"{\"id\":2}\n");
        // Truncated 3-byte Chinese UTF-8 character at EOF (no newline).
        bytes.extend_from_slice(b"{\"text\":\"\xe4\xb8");
        tokio::fs::write(&file, &bytes).await.unwrap();

        let mut reader = JsonlReader::open(&file).await.unwrap();
        let mut ids = Vec::new();
        while let Some(record) = reader.next::<Value>().await.unwrap() {
            ids.push(record["id"].as_i64().unwrap());
        }
        assert_eq!(ids, vec![1, 2]);

        let sync_records: Vec<Value> = parse_jsonl_bytes(&bytes, &file).unwrap();
        assert_eq!(
            sync_records
                .iter()
                .map(|r| r["id"].as_i64().unwrap())
                .collect::<Vec<_>>(),
            vec![1, 2]
        );
    }

    #[tokio::test]
    async fn rejects_files_with_zero_valid_records_and_parse_errors() {
        let dir = TempDir::new().unwrap();
        let file = dir.path().join("bad.jsonl");
        for content in [
            b"{\"id\":\n".as_slice(),
            b"{\"id\":",
            b"{\"text\":\"\xe4\xb8",
            b"not json",
            b"{\"id\":false,}",
            b"bad line 1\nbad line 2\n",
            b"not json\n{\"id\":",
            b"\xff\xfe\n",
            b"\x00\x00\x00\n",
        ] {
            tokio::fs::write(&file, content).await.unwrap();
            assert!(
                JsonlReader::open(&file)
                    .await
                    .unwrap()
                    .next::<Value>()
                    .await
                    .is_err(),
                "expected error for {content:?}"
            );
            assert!(
                parse_jsonl_bytes::<Value>(content, &file).is_err(),
                "expected sync error for {content:?}"
            );
        }
    }

    #[tokio::test]
    async fn accepts_empty_file_without_errors() {
        let dir = TempDir::new().unwrap();
        let file = dir.path().join("empty.jsonl");
        tokio::fs::write(&file, "\n   \n").await.unwrap();
        assert!(JsonlReader::open(&file)
            .await
            .unwrap()
            .next::<Value>()
            .await
            .unwrap()
            .is_none());
        assert!(parse_jsonl_bytes::<Value>(b"\n   \n", &file)
            .unwrap()
            .is_empty());
    }
}
