use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use time::UtcOffset;

use crate::collector::opencode;
use crate::model::{Collection, Provider};

mod legacy_tasks;

pub fn collect(
    db_root: Option<&Path>,
    legacy_task_roots: &[PathBuf],
    mtime_floor: Option<SystemTime>,
    tool_floor: Option<SystemTime>,
    use_cache: bool,
    local_offset: UtcOffset,
) -> Collection {
    collect_with_db_override(
        db_root,
        std::env::var_os("KILO_DB"),
        legacy_task_roots,
        mtime_floor,
        tool_floor,
        use_cache,
        local_offset,
    )
}

fn collect_with_db_override(
    db_root: Option<&Path>,
    override_db: Option<OsString>,
    legacy_task_roots: &[PathBuf],
    mtime_floor: Option<SystemTime>,
    tool_floor: Option<SystemTime>,
    use_cache: bool,
    local_offset: UtcOffset,
) -> Collection {
    let override_db = override_db.filter(|value| !value.is_empty());
    let db_paths = if let Some(dir) = db_root {
        opencode::resolve_db_paths(dir, "kilo", override_db)
    } else if let Some(db) = override_db
        && db != *OsStr::new(":memory:")
    {
        let path = PathBuf::from(&db);
        if path.is_absolute() && path.exists() {
            vec![path]
        } else {
            Vec::new()
        }
    } else {
        Vec::new()
    };

    let root = db_root
        .map(Path::to_path_buf)
        .or_else(|| legacy_task_roots.first().cloned())
        .or_else(|| db_paths.first().cloned())
        .unwrap_or_default();
    let mut collection = Collection::new(Provider::Kilo, root);

    if !db_paths.is_empty() {
        opencode::collect_db_paths(
            &db_paths,
            mtime_floor,
            tool_floor,
            local_offset,
            &mut collection,
        );
    }

    legacy_tasks::collect_into(
        legacy_task_roots,
        mtime_floor,
        use_cache,
        local_offset,
        &mut collection,
    );

    collection.stats.usage_events = collection.usage_events.len();
    collection.stats.tool_events = collection.tool_events.len();
    collection.stats.duration_events = collection.duration_events.len();
    collection
}

#[cfg(test)]
mod tests {
    use rusqlite::{Connection, params};
    use tempfile::TempDir;

    use super::*;

    const V2_SCHEMA: &str = "CREATE TABLE session_v2 (id TEXT PRIMARY KEY, directory TEXT NOT NULL, fork_session_id TEXT, fork_boundary TEXT, time_created INTEGER NOT NULL);
        CREATE TABLE session_message (id TEXT PRIMARY KEY, session_id TEXT NOT NULL, type TEXT NOT NULL, seq INTEGER NOT NULL, time_created INTEGER NOT NULL, time_updated INTEGER NOT NULL, data TEXT NOT NULL);";

    fn write_kilo_v2_db(path: &Path, msg_id: &str, input: u64) {
        let conn = Connection::open(path).expect("open kilo db");
        conn.execute_batch(V2_SCHEMA).expect("create schema");
        conn.execute(
            "INSERT INTO session_v2 VALUES ('s1', '/somewhere/proj', NULL, NULL, 1781542000000)",
            [],
        )
        .expect("insert session");
        let data = format!(
            r#"{{"agent":"code","model":{{"id":"anthropic/claude-sonnet-4.5","providerID":"kilo"}},"content":[{{"type":"tool","id":"call-1","name":"read","time":{{"created":1781542363256}}}}],"finish":"stop","tokens":{{"input":{input},"output":20,"reasoning":5,"cache":{{"read":30,"write":10}}}},"time":{{"created":1781542363256,"completed":1781542364256}}}}"#
        );
        conn.execute(
            "INSERT INTO session_message VALUES (?1, 's1', 'assistant', 1, 1781542363256, 1781542364256, ?2)",
            params![msg_id, data],
        )
        .expect("insert message");
    }

    #[test]
    fn collects_kilo_sqlite_channels_and_override() {
        let dir = TempDir::new().expect("tempdir");
        write_kilo_v2_db(&dir.path().join("kilo.db"), "m1", 100);
        write_kilo_v2_db(&dir.path().join("kilo-dev.db"), "m2", 200);
        std::fs::write(dir.path().join("opencode.db"), b"").expect("unrelated db");

        let collection = collect_with_db_override(
            Some(dir.path()),
            None,
            &[],
            None,
            None,
            false,
            UtcOffset::UTC,
        );
        assert_eq!(collection.provider, Provider::Kilo);
        assert_eq!(collection.stats.files_seen, 2);
        assert_eq!(collection.usage_events.len(), 2);
        assert_eq!(collection.tool_events.len(), 2);
        assert_eq!(collection.duration_events.len(), 2);

        let custom = dir.path().join("custom.db");
        write_kilo_v2_db(&custom, "m3", 300);
        let overridden = collect_with_db_override(
            Some(dir.path()),
            Some(custom.into_os_string()),
            &[],
            None,
            None,
            false,
            UtcOffset::UTC,
        );
        assert_eq!(overridden.stats.files_seen, 1);
        assert_eq!(overridden.usage_events.len(), 1);
        assert_eq!(overridden.usage_events[0].usage.input_tokens, 300);
    }

    #[test]
    fn merges_sqlite_and_legacy_tasks_into_one_collection() {
        let dir = TempDir::new().expect("tempdir");
        let db_dir = dir.path().join("db");
        let tasks_dir = dir.path().join("tasks");
        let task = tasks_dir.join("task-1");
        std::fs::create_dir_all(&db_dir).expect("db dir");
        std::fs::create_dir_all(&task).expect("task dir");

        write_kilo_v2_db(&db_dir.join("kilo.db"), "m1", 100);
        std::fs::write(
            task.join("ui_messages.json"),
            r#"[{"ts":1781542400000,"type":"say","say":"api_req_started","text":"{\"tokensIn\":50,\"tokensOut\":10,\"cacheReads\":5,\"cacheWrites\":2,\"model\":\"claude-sonnet-4.5\"}"}]"#,
        )
        .expect("write ui_messages");

        let collection = collect_with_db_override(
            Some(&db_dir),
            None,
            &[tasks_dir],
            None,
            None,
            false,
            UtcOffset::UTC,
        );
        assert_eq!(collection.provider, Provider::Kilo);
        assert_eq!(collection.stats.files_seen, 2);
        assert_eq!(collection.usage_events.len(), 2);
        assert_eq!(collection.stats.usage_events, 2);
    }

    #[test]
    fn empty_override_reads_dir_and_absolute_override_works_without_db_root() {
        let dir = TempDir::new().expect("tempdir");
        write_kilo_v2_db(&dir.path().join("kilo.db"), "m1", 100);
        let empty_override = collect_with_db_override(
            Some(dir.path()),
            Some(OsString::new()),
            &[],
            None,
            None,
            false,
            UtcOffset::UTC,
        );
        assert_eq!(empty_override.stats.files_seen, 1);
        assert_eq!(empty_override.usage_events.len(), 1);

        let custom = dir.path().join("standalone.db");
        write_kilo_v2_db(&custom, "m2", 250);
        let no_root = collect_with_db_override(
            None,
            Some(custom.into_os_string()),
            &[],
            None,
            None,
            false,
            UtcOffset::UTC,
        );
        assert_eq!(no_root.stats.files_seen, 1);
        assert_eq!(no_root.usage_events.len(), 1);
        assert_eq!(no_root.usage_events[0].usage.input_tokens, 250);
    }

    #[test]
    fn legacy_tool_floor_skips_older_message_parts() {
        let dir = TempDir::new().expect("tempdir");
        let db = dir.path().join("kilo.db");
        let conn = Connection::open(&db).expect("open kilo db");
        conn.execute_batch(
            "CREATE TABLE message (id TEXT PRIMARY KEY, session_id TEXT, time_created INTEGER, time_updated INTEGER, data TEXT);
             CREATE TABLE part (id TEXT PRIMARY KEY, message_id TEXT, session_id TEXT, time_created INTEGER, time_updated INTEGER, data TEXT);",
        )
        .expect("create schema");
        conn.execute(
            "INSERT INTO message VALUES ('m_old', 's1', 1781000000000, 1781000000000, ?1)",
            [r#"{"role":"assistant","modelID":"openai/gpt-4.1","tokens":{"input":10,"output":5},"time":{"created":1781000000000}}"#],
        )
        .expect("insert old message");
        conn.execute(
            "INSERT INTO message VALUES ('m_new', 's1', 1782000000000, 1782000000000, ?1)",
            [r#"{"role":"assistant","modelID":"openai/gpt-4.1","tokens":{"input":20,"output":5},"time":{"created":1782000000000}}"#],
        )
        .expect("insert new message");
        conn.execute(
            "INSERT INTO part VALUES ('p_old', 'm_old', 's1', 1781000000500, 1781000000500, ?1)",
            [r#"{"type":"tool","tool":"bash","state":{"time":{"start":1781000000500}}}"#],
        )
        .expect("insert old part");
        conn.execute(
            "INSERT INTO part VALUES ('p_new', 'm_new', 's1', 1782000000500, 1782000000500, ?1)",
            [r#"{"type":"tool","tool":"read","state":{"time":{"start":1782000000500}}}"#],
        )
        .expect("insert new part");
        drop(conn);

        #[allow(clippy::duration_suboptimal_units)]
        let mtime_floor =
            std::time::UNIX_EPOCH + std::time::Duration::from_millis(1_780_500_000_000);
        #[allow(clippy::duration_suboptimal_units)]
        let tool_floor =
            std::time::UNIX_EPOCH + std::time::Duration::from_millis(1_781_500_000_000);
        let collection = collect(
            Some(dir.path()),
            &[],
            Some(mtime_floor),
            Some(tool_floor),
            false,
            UtcOffset::UTC,
        );
        assert_eq!(collection.usage_events.len(), 2);
        assert_eq!(collection.tool_events.len(), 1);
        assert_eq!(collection.tool_events[0].tool_name, "read");
    }
}
