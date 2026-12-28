use crate::error::{Result, WaylogError};
use serde::de::DeserializeOwned;
use std::path::{Path, PathBuf};
use tokio::fs::File;
use tokio::io::{AsyncBufReadExt, BufReader};

/// Reads newline-delimited JSON records, skipping isolated malformed lines while still
/// failing files that contain no valid records.
pub(super) struct JsonlReader {
    reader: BufReader<File>,
    source: PathBuf,
    line_number: usize,
    valid_records: usize,
    first_error: Option<WaylogError>,
}

impl JsonlReader {
    pub(super) async fn open(path: &Path) -> Result<Self> {
        Ok(Self {
            reader: BufReader::new(File::open(path).await?),
            source: path.to_path_buf(),
            line_number: 0,
            valid_records: 0,
            first_error: None,
        })
    }

    pub(super) async fn next<T: DeserializeOwned>(&mut self) -> Result<Option<T>> {
        let mut line = String::new();
        loop {
            line.clear();
            if self.reader.read_line(&mut line).await? == 0 {
                if self.valid_records == 0 {
                    if let Some(error) = self.first_error.take() {
                        return Err(error);
                    }
                }
                return Ok(None);
            }
            self.line_number += 1;
            if line.trim().is_empty() {
                continue;
            }
            match serde_json::from_str(&line) {
                Ok(record) => {
                    self.valid_records += 1;
                    return Ok(Some(record));
                }
                Err(error) if error.is_eof() && !line.ends_with('\n') => {
                    tracing::warn!(
                        path = %self.source.display(),
                        line = self.line_number,
                        "Ignoring unfinished final JSONL record"
                    );
                    if self.valid_records == 0 {
                        if let Some(previous) = self.first_error.take() {
                            return Err(previous);
                        }
                    }
                    return Ok(None);
                }
                Err(error) => {
                    tracing::warn!(
                        path = %self.source.display(),
                        line = self.line_number,
                        %error,
                        "Skipping malformed JSONL line"
                    );
                    if self.first_error.is_none() {
                        self.first_error = Some(error.into());
                    }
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
    async fn rejects_files_with_zero_valid_records_and_parse_errors() {
        let dir = TempDir::new().unwrap();
        let file = dir.path().join("bad.jsonl");
        for content in [
            "{\"id\":\n",
            "not json",
            "{\"id\":false,}",
            "bad line 1\nbad line 2\n",
            "not json\n{\"id\":",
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
    }
}
