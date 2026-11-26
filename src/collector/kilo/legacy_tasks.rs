use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde_json::Value;
use time::{OffsetDateTime, UtcOffset};

use crate::collector::ident::ident;
use crate::collector::json::parse_bounded;
use crate::collector::read::{MAX_LINE_BYTES, open_regular};
use crate::collector::{
    FileEvents, KeyedToolEvent, KeyedUsageEvent, merge_into, parse_files_cached, project_from_cwd,
};
use crate::model::{Collection, SessionTouch, SourceKind, TokenUsage, ToolEvent, UsageEvent};
use crate::timestamp::{from_unix_millis, parse_rfc3339, to_local};

#[derive(Default)]
struct TaskMeta {
    project: Option<String>,
    model: Option<String>,
}

pub(super) fn collect_into(
    roots: &[PathBuf],
    mtime_floor: Option<SystemTime>,
    use_cache: bool,
    local_offset: UtcOffset,
    collection: &mut Collection,
) {
    if roots.is_empty() {
        return;
    }

    let mut files = Vec::new();
    let mut seen_paths = HashSet::new();
    for root in roots {
        let Ok(entries) = std::fs::read_dir(root) else {
            collection.stats.unreadable_dirs += 1;
            continue;
        };
        for entry in entries {
            let Ok(entry) = entry else {
                collection.stats.unreadable_files += 1;
                continue;
            };
            let task_dir = entry.path();
            if !std::fs::metadata(&task_dir).is_ok_and(|meta| meta.is_dir()) {
                continue;
            }
            let ui_path = task_dir.join("ui_messages.json");
            match std::fs::metadata(&ui_path) {
                Ok(meta) => {
                    if let (Some(floor), Ok(modified)) = (mtime_floor, meta.modified())
                        && modified < floor
                    {
                        continue;
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(_) => {
                    collection.stats.unreadable_files += 1;
                    continue;
                }
            }
            let canonical = std::fs::canonicalize(&ui_path).unwrap_or_else(|_| ui_path.clone());
            if seen_paths.insert(canonical) {
                files.push(ui_path);
            }
        }
    }
    if files.is_empty() {
        return;
    }
    files.sort();

    let mut per_file = parse_files_cached(
        use_cache.then_some("kilo-legacy"),
        &files,
        local_offset,
        |path| parse_ui_messages(path, local_offset),
    );
    apply_sidecar_metadata(&mut per_file);
    merge_into(collection, per_file);
}

fn apply_sidecar_metadata(per_file: &mut [(PathBuf, Option<FileEvents>)]) {
    let mut cache: HashMap<PathBuf, TaskMeta> = HashMap::new();
    for (path, events) in per_file {
        let Some(events) = events else { continue };
        let Some(task_dir) = path.parent() else {
            continue;
        };
        let meta = cache
            .entry(task_dir.to_path_buf())
            .or_insert_with(|| read_task_meta(task_dir));
        for keyed in &mut events.usage_events {
            if keyed.event.project.is_none() {
                keyed.event.project.clone_from(&meta.project);
            }
            if keyed.event.model.is_none() {
                keyed.event.model.clone_from(&meta.model);
            }
        }
    }
}

fn read_task_meta(task_dir: &Path) -> TaskMeta {
    let mut meta = TaskMeta::default();
    for name in ["history_item.json", "task_metadata.json"] {
        let Some(value) = read_bounded_json(&task_dir.join(name)) else {
            continue;
        };
        if meta.project.is_none() {
            meta.project = first_str(&value, &["workspace", "cwd", "projectPath", "directory"])
                .and_then(project_from_cwd);
        }
        if meta.model.is_none() {
            meta.model = first_str(&value, &["model", "modelId", "modelID", "apiModelId"])
                .and_then(ident)
                .map(ToOwned::to_owned);
        }
    }
    meta
}

fn read_bounded_json(path: &Path) -> Option<Value> {
    let file = open_regular(path).ok()?;
    let mut bytes = Vec::new();
    file.take(MAX_LINE_BYTES + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > MAX_LINE_BYTES {
        return None;
    }
    let text = std::str::from_utf8(&bytes).ok()?;
    parse_bounded(text)
}

fn parse_ui_messages(path: &Path, local_offset: UtcOffset) -> Option<FileEvents> {
    let file = open_regular(path).ok()?;
    let mut bytes = Vec::new();
    file.take(MAX_LINE_BYTES + 1).read_to_end(&mut bytes).ok()?;

    let mut events = FileEvents::default();
    if bytes.len() as u64 > MAX_LINE_BYTES {
        events.parse_errors += 1;
        return Some(events);
    }
    let Ok(text) = std::str::from_utf8(&bytes) else {
        events.parse_errors += 1;
        return Some(events);
    };
    let Some(Value::Array(items)) = parse_bounded(text) else {
        events.parse_errors += 1;
        return Some(events);
    };

    let task_id = path
        .parent()
        .and_then(Path::file_name)
        .and_then(|name| name.to_str())
        .and_then(ident);

    for (index, item) in items.into_iter().enumerate() {
        events.lines_seen += 1;
        parse_message_item(&item, index, task_id, local_offset, &mut events);
    }
    events.compress_touches(local_offset);
    Some(events)
}

fn parse_message_item(
    item: &Value,
    index: usize,
    task_id: Option<&str>,
    local_offset: UtcOffset,
    events: &mut FileEvents,
) {
    let timestamp = parse_ts(item, local_offset);
    if let Some(timestamp) = timestamp {
        events.session_touches.push(SessionTouch {
            timestamp,
            session_id: task_id.unwrap_or_default().to_owned(),
        });
    }

    let kind = item.get("type").and_then(Value::as_str);
    let say = item.get("say").and_then(Value::as_str);
    let ask = item.get("ask").and_then(Value::as_str);

    let is_api_req = kind == Some("say") && say == Some("api_req_started");
    let is_tool = (kind == Some("say") && say == Some("tool"))
        || (kind == Some("ask") && ask == Some("tool"));
    let is_command = kind == Some("ask") && ask == Some("command");
    let is_mcp = kind == Some("ask") && ask == Some("use_mcp_server");

    if !(is_api_req || is_tool || is_mcp) {
        if is_command {
            push_tool("command", index, task_id, timestamp, events);
        }
        return;
    }

    let text_json = item
        .get("text")
        .and_then(Value::as_str)
        .and_then(parse_bounded)
        .filter(Value::is_object);
    let payload = text_json.as_ref().unwrap_or(item);

    if is_api_req {
        push_usage(payload, item, index, task_id, timestamp, events);
    } else if is_tool {
        if let Some(tool_name) = payload_str(payload, item, &["tool"]).and_then(ident) {
            push_tool(tool_name, index, task_id, timestamp, events);
        }
    } else if is_mcp {
        let tool_name = payload_str(payload, item, &["toolName", "tool"])
            .and_then(ident)
            .unwrap_or("mcp");
        push_tool(tool_name, index, task_id, timestamp, events);
    }
}

fn push_usage(
    payload: &Value,
    item: &Value,
    index: usize,
    task_id: Option<&str>,
    timestamp: Option<OffsetDateTime>,
    events: &mut FileEvents,
) {
    let tokens_in = payload_u64(payload, item, &["tokensIn"]);
    let tokens_out = payload_u64(payload, item, &["tokensOut"]);
    let cache_writes = payload_u64(payload, item, &["cacheWrites"]);
    let cache_reads = payload_u64(payload, item, &["cacheReads"]);
    let reasoning_tokens = payload_u64(payload, item, &["reasoningTokens"]);
    let openai_protocol = payload_str(payload, item, &["apiProtocol"])
        .is_some_and(|protocol| protocol.eq_ignore_ascii_case("openai"));
    let input_tokens = if openai_protocol {
        tokens_in.saturating_sub(cache_reads)
    } else {
        tokens_in
    };

    let usage = TokenUsage {
        input_tokens,
        output_tokens: tokens_out,
        reasoning_output_tokens: reasoning_tokens,
        cache_creation_input_tokens: cache_writes,
        cache_read_input_tokens: cache_reads,
        ..TokenUsage::default()
    };
    if usage.token_volume() == 0 {
        return;
    }

    let model = payload_str(payload, item, &["model", "modelId", "modelID"])
        .and_then(ident)
        .map(ToOwned::to_owned);
    events.usage_events.push(KeyedUsageEvent {
        key: task_id.map(|id| format!("kilo-legacy:{id}:{index}")),
        event: UsageEvent {
            timestamp,
            session_id: task_id.map(ToOwned::to_owned),
            model,
            source_kind: SourceKind::Main,
            attribution_agent: None,
            attribution_skill: None,
            project: payload_str(payload, item, &["workspace", "cwd", "projectPath"])
                .and_then(project_from_cwd),
            usage,
            granularity: crate::model::UsageGranularity::Call,
            billing: crate::model::Billing::default(),
        },
    });
}

fn push_tool(
    tool_name: &str,
    index: usize,
    task_id: Option<&str>,
    timestamp: Option<OffsetDateTime>,
    events: &mut FileEvents,
) {
    events.tool_events.push(KeyedToolEvent {
        key: task_id.map(|id| format!("kilo-legacy-tool:{id}:{index}")),
        event: ToolEvent {
            timestamp,
            session_id: task_id.map(ToOwned::to_owned),
            tool_name: tool_name.to_owned(),
            subagent_type: None,
            source_kind: SourceKind::Main,
        },
    });
}

fn parse_ts(value: &Value, local_offset: UtcOffset) -> Option<OffsetDateTime> {
    let ts = value.get("ts")?;
    if let Some(ms) = ts.as_i64() {
        return to_local(from_unix_millis(ms)?, local_offset);
    }
    if let Some(raw) = ts.as_str() {
        return to_local(parse_rfc3339(raw)?, local_offset);
    }
    None
}

fn first_str<'a>(value: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .find_map(|key| value.get(*key).and_then(Value::as_str))
        .filter(|s| !s.is_empty())
}

fn payload_str<'a>(primary: &'a Value, fallback: &'a Value, keys: &[&str]) -> Option<&'a str> {
    first_str(primary, keys).or_else(|| first_str(fallback, keys))
}

fn payload_u64(primary: &Value, fallback: &Value, keys: &[&str]) -> u64 {
    keys.iter()
        .find_map(|key| primary.get(*key).and_then(Value::as_u64))
        .or_else(|| {
            keys.iter()
                .find_map(|key| fallback.get(*key).and_then(Value::as_u64))
        })
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tempfile::TempDir;

    use super::*;
    use crate::collector::ident::tests::overlong_ident;
    use crate::collector::json::tests::over_structured_line;
    use crate::collector::read::tests::oversized_json;
    use crate::model::Provider;

    fn collect_roots(roots: &[PathBuf], mtime_floor: Option<SystemTime>) -> Collection {
        let mut collection = Collection::new(Provider::Kilo, PathBuf::new());
        collect_into(roots, mtime_floor, false, UtcOffset::UTC, &mut collection);
        collection.stats.usage_events = collection.usage_events.len();
        collection.stats.tool_events = collection.tool_events.len();
        collection.stats.duration_events = collection.duration_events.len();
        collection
    }

    #[test]
    fn parses_anthropic_and_openai_protocols_tools_and_sidecars() {
        let dir = TempDir::new().expect("tempdir");
        let task = dir.path().join("task-abc");
        std::fs::create_dir_all(&task).expect("create task dir");

        let messages = serde_json::json!([
            {
                "ts": 1_781_542_300_000_i64,
                "type": "say",
                "say": "api_req_started",
                "text": r#"{"tokensIn":100,"tokensOut":25,"cacheWrites":10,"cacheReads":40,"cost":0.99,"apiProtocol":"anthropic"}"#
            },
            {
                "ts": "2026-06-15T12:00:00Z",
                "type": "say",
                "say": "api_req_started",
                "text": r#"{"tokensIn":140,"tokensOut":15,"cacheWrites":0,"cacheReads":100,"apiProtocol":"openai","model":"gpt-5.5"}"#
            },
            {
                "ts": 1_781_542_350_000_i64,
                "type": "say",
                "say": "api_req_started",
                "text": r#"{"tokensIn":0,"tokensOut":0,"cacheWrites":0,"cacheReads":0}"#
            },
            {
                "ts": 1_781_542_360_000_i64,
                "type": "ask",
                "ask": "tool",
                "text": r#"{"tool":"readFile"}"#
            },
            {
                "ts": 1_781_542_370_000_i64,
                "type": "ask",
                "ask": "command",
                "text": "cargo test"
            },
            {
                "ts": 1_781_542_380_000_i64,
                "type": "ask",
                "ask": "use_mcp_server",
                "text": r#"{"toolName":"search_docs"}"#
            }
        ]);
        std::fs::write(task.join("ui_messages.json"), messages.to_string()).expect("write ui");
        std::fs::write(
            task.join("history_item.json"),
            r#"{"workspace":"/somewhere/proj","model":"claude-sonnet-4.5"}"#,
        )
        .expect("write history");

        let collection = collect_roots(&[dir.path().to_path_buf()], None);

        assert_eq!(collection.stats.files_seen, 1);
        assert_eq!(collection.stats.lines_seen, 6);
        assert_eq!(collection.stats.parse_errors, 0);
        assert_eq!(collection.usage_events.len(), 2);

        let first = &collection.usage_events[0];
        assert_eq!(first.usage.input_tokens, 100);
        assert_eq!(first.usage.output_tokens, 25);
        assert_eq!(first.usage.cache_creation_input_tokens, 10);
        assert_eq!(first.usage.cache_read_input_tokens, 40);
        assert_eq!(first.model.as_deref(), Some("claude-sonnet-4.5"));
        assert_eq!(first.project.as_deref(), Some("somewhere/proj"));

        let second = &collection.usage_events[1];
        assert_eq!(second.usage.input_tokens, 40);
        assert_eq!(second.usage.cache_read_input_tokens, 100);
        assert_eq!(second.model.as_deref(), Some("gpt-5.5"));
        assert_eq!(second.project.as_deref(), Some("somewhere/proj"));

        let tools: Vec<&str> = collection
            .tool_events
            .iter()
            .map(|tool| tool.tool_name.as_str())
            .collect();
        assert_eq!(tools, ["readFile", "command", "search_docs"]);
    }

    #[test]
    fn dedupes_duplicate_task_ids_across_roots() {
        let dir = TempDir::new().expect("tempdir");
        let root_a = dir.path().join("a");
        let root_b = dir.path().join("b");
        for root in [&root_a, &root_b] {
            let task = root.join("same-task");
            std::fs::create_dir_all(&task).expect("create task");
            std::fs::write(
                task.join("ui_messages.json"),
                r#"[{"ts":1781542300000,"type":"say","say":"api_req_started","text":"{\"tokensIn\":50,\"tokensOut\":10}"}]"#,
            )
            .expect("write ui");
        }

        let collection = collect_roots(&[root_a, root_b], None);
        assert_eq!(collection.stats.files_seen, 2);
        assert_eq!(collection.usage_events.len(), 1);
    }

    #[test]
    fn handles_malformed_oversized_and_over_structured_files_safely() {
        let dir = TempDir::new().expect("tempdir");
        let bad = dir.path().join("bad-json");
        let big = dir.path().join("oversized");
        let deep = dir.path().join("over-structured");
        let overlong = dir.path().join("overlong-fields");
        for task in [&bad, &big, &deep, &overlong] {
            std::fs::create_dir_all(task).expect("create task");
        }
        std::fs::write(bad.join("ui_messages.json"), "{not json").expect("write bad");
        std::fs::write(
            big.join("ui_messages.json"),
            format!("[{}]", oversized_json("{}")),
        )
        .expect("write big");
        std::fs::write(deep.join("ui_messages.json"), over_structured_line()).expect("write deep");
        let long = overlong_ident();
        let overlong_msg = serde_json::json!([
            {
                "ts": 1_781_542_300_000_i64,
                "type": "say",
                "say": "api_req_started",
                "text": format!(r#"{{"tokensIn":10,"tokensOut":2,"model":"{long}"}}"#)
            },
            {
                "ts": 1_781_542_300_000_i64,
                "type": "ask",
                "ask": "tool",
                "text": format!(r#"{{"tool":"{long}"}}"#)
            }
        ]);
        std::fs::write(overlong.join("ui_messages.json"), overlong_msg.to_string())
            .expect("write overlong");

        let collection = collect_roots(&[dir.path().to_path_buf()], None);
        assert_eq!(collection.stats.files_seen, 4);
        assert_eq!(collection.stats.parse_errors, 3);
        assert_eq!(collection.usage_events.len(), 1);
        assert_eq!(collection.usage_events[0].model, None);
        assert!(collection.tool_events.is_empty());
    }

    #[test]
    fn skips_files_older_than_mtime_floor() {
        let dir = TempDir::new().expect("tempdir");
        let task = dir.path().join("old-task");
        std::fs::create_dir_all(&task).expect("create task");
        std::fs::write(
            task.join("ui_messages.json"),
            r#"[{"ts":1781542300000,"type":"say","say":"api_req_started","text":"{\"tokensIn\":10,\"tokensOut\":2}"}]"#,
        )
        .expect("write ui");

        let future = SystemTime::now() + Duration::from_hours(1);
        let collection = collect_roots(&[dir.path().to_path_buf()], Some(future));
        assert_eq!(collection.stats.files_seen, 0);
        assert!(collection.usage_events.is_empty());
    }

    #[test]
    fn empty_fields_are_ignored_and_fall_back_to_sidecar() {
        let dir = TempDir::new().expect("tempdir");
        let task = dir.path().join("task-empty");
        std::fs::create_dir_all(&task).expect("create task");
        let messages = serde_json::json!([
            {
                "ts": 1_781_542_300_000_i64,
                "type": "say",
                "say": "api_req_started",
                "text": r#"{"tokensIn":25,"tokensOut":5,"workspace":"","model":""}"#
            },
            {
                "ts": 1_781_542_310_000_i64,
                "type": "ask",
                "ask": "tool",
                "text": r#"{"tool":""}"#
            },
            {
                "ts": 1_781_542_320_000_i64,
                "type": "ask",
                "ask": "use_mcp_server",
                "text": r#"{"toolName":""}"#
            }
        ]);
        std::fs::write(task.join("ui_messages.json"), messages.to_string()).expect("write ui");
        std::fs::write(
            task.join("history_item.json"),
            r#"{"workspace":"/somewhere/proj","model":"claude-sonnet-4.5"}"#,
        )
        .expect("write history");

        let collection = collect_roots(&[dir.path().to_path_buf()], None);
        assert_eq!(collection.usage_events.len(), 1);
        assert_eq!(
            collection.usage_events[0].project.as_deref(),
            Some("somewhere/proj")
        );
        assert_eq!(
            collection.usage_events[0].model.as_deref(),
            Some("claude-sonnet-4.5")
        );
        let tools: Vec<&str> = collection
            .tool_events
            .iter()
            .map(|tool| tool.tool_name.as_str())
            .collect();
        assert_eq!(tools, ["mcp"]);
    }
}
