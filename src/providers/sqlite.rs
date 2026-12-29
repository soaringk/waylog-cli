use rusqlite::{Connection, OpenFlags};
use std::collections::HashSet;
use std::path::Path;
use std::time::Duration;

/// Open a SQLite database strictly read-only.
///
/// Resolves symlinks before checking for `-wal`. Quiescent databases (no `-wal`)
/// open with `mode=ro&immutable=1` so SQLite never touches `-shm`/`-wal`; live
/// WAL databases open with `mode=ro`, `busy_timeout(5s)`, and `query_only = ON`.
pub(super) fn open_readonly(path: &Path) -> std::result::Result<Connection, rusqlite::Error> {
    let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let immutable = !wal_path(&resolved).is_file();
    let uri = sqlite_file_uri(&resolved, immutable);
    let connection = Connection::open_with_flags(
        uri,
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_URI
            | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    connection.busy_timeout(Duration::from_secs(5))?;
    if !immutable {
        connection.pragma_update(None, "query_only", "ON")?;
    }
    Ok(connection)
}

pub(super) fn table_exists(
    connection: &Connection,
    table: &str,
) -> std::result::Result<bool, rusqlite::Error> {
    connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
        [table],
        |row| row.get(0),
    )
}

pub(super) fn table_columns(
    connection: &Connection,
    table: &str,
) -> std::result::Result<HashSet<String>, rusqlite::Error> {
    let escaped = table.replace('"', "\"\"");
    let mut query = connection.prepare(&format!("PRAGMA table_info(\"{escaped}\")"))?;
    let rows = query.query_map([], |row| row.get::<_, String>(1))?;
    rows.collect()
}

fn wal_path(path: &Path) -> std::path::PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push("-wal");
    std::path::PathBuf::from(os)
}

fn sqlite_file_uri(path: &Path, immutable: bool) -> String {
    let raw = path.to_string_lossy();
    #[cfg(windows)]
    let normalized = raw.strip_prefix(r"\\?\").unwrap_or(&raw).replace('\\', "/");
    #[cfg(not(windows))]
    let normalized = raw.into_owned();

    encode_sqlite_file_uri(&normalized, immutable)
}

fn encode_sqlite_file_uri(normalized: &str, immutable: bool) -> String {
    let mut encoded = String::with_capacity(normalized.len() + 32);
    encoded.push_str("file:");
    if !normalized.starts_with('/') {
        encoded.push('/');
    }
    for ch in normalized.chars() {
        match ch {
            '%' => encoded.push_str("%25"),
            '?' => encoded.push_str("%3F"),
            '#' => encoded.push_str("%23"),
            ' ' => encoded.push_str("%20"),
            _ => encoded.push(ch),
        }
    }
    if immutable {
        encoded.push_str("?mode=ro&immutable=1");
    } else {
        encoded.push_str("?mode=ro");
    }
    encoded
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn opens_closed_wal_db_immutably_and_live_wal_db_with_wal_visibility_including_unicode_paths() {
        let dir = TempDir::new().unwrap();
        let special = dir.path().join("项目 空间 #1 %20");
        std::fs::create_dir_all(&special).unwrap();
        let db = special.join("test.db");

        // Create WAL-mode DB and cleanly close it (no -wal/-shm left).
        let writer = Connection::open(&db).unwrap();
        writer
            .execute_batch(
                "PRAGMA journal_mode=WAL;
                 CREATE TABLE kv (k TEXT PRIMARY KEY, v TEXT);
                 INSERT INTO kv VALUES ('a', 'committed');",
            )
            .unwrap();
        drop(writer);

        assert!(!wal_path(&db).exists());
        let ro = open_readonly(&db).unwrap();
        let value: String = ro
            .query_row("SELECT v FROM kv WHERE k = 'a'", [], |row| row.get(0))
            .unwrap();
        assert_eq!(value, "committed");
        assert!(table_exists(&ro, "kv").unwrap());
        assert!(!table_exists(&ro, "absent").unwrap());
        assert!(table_columns(&ro, "kv").unwrap().contains("v"));
        drop(ro);
        assert!(!wal_path(&db).exists());

        // Keep writer open with uncheckpointed rows in -wal.
        let writer = Connection::open(&db).unwrap();
        writer
            .execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;")
            .unwrap();
        writer
            .execute("INSERT INTO kv VALUES ('b', 'in-wal')", [])
            .unwrap();
        assert!(wal_path(&db).is_file());

        let ro_live = open_readonly(&db).unwrap();
        let live_val: String = ro_live
            .query_row("SELECT v FROM kv WHERE k = 'b'", [], |row| row.get(0))
            .unwrap();
        assert_eq!(live_val, "in-wal");
        drop(ro_live);

        #[cfg(unix)]
        {
            let link_dir = TempDir::new().unwrap();
            let symlink = link_dir.path().join("linked.db");
            std::os::unix::fs::symlink(&db, &symlink).unwrap();
            let ro_link = open_readonly(&symlink).unwrap();
            let linked_val: String = ro_link
                .query_row("SELECT v FROM kv WHERE k = 'b'", [], |row| row.get(0))
                .unwrap();
            assert_eq!(linked_val, "in-wal");
            drop(ro_link);
        }

        drop(writer);
    }

    #[cfg(not(windows))]
    #[test]
    fn opens_unix_paths_containing_question_mark_and_backslash() {
        let dir = TempDir::new().unwrap();
        let special = dir.path().join(r"dir?with\chars");
        std::fs::create_dir_all(&special).unwrap();
        let db = special.join("test.db");
        let writer = Connection::open(&db).unwrap();
        writer
            .execute_batch("CREATE TABLE kv (k TEXT); INSERT INTO kv VALUES ('ok');")
            .unwrap();
        drop(writer);

        let ro = open_readonly(&db).unwrap();
        let val: String = ro
            .query_row("SELECT k FROM kv", [], |row| row.get(0))
            .unwrap();
        assert_eq!(val, "ok");
    }

    #[test]
    fn encodes_special_and_unicode_uris_correctly() {
        assert_eq!(
            encode_sqlite_file_uri("C:/Users/中文 #1/dir?2/state.db", true),
            "file:/C:/Users/中文%20%231/dir%3F2/state.db?mode=ro&immutable=1"
        );
    }

    #[test]
    fn missing_database_is_never_created() {
        let dir = TempDir::new().unwrap();
        let missing = dir.path().join("does-not-exist.db");
        assert!(open_readonly(&missing).is_err());
        assert!(!missing.exists());
    }
}
